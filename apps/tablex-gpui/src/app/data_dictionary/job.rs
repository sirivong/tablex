//! The read behind the dialog's Export: every chosen object described on a session of its own (never a tab's), turned into a
//! [`DictObject`] as soon as it is read (so the raw descriptions never pile up), then the file written. Off the UI thread; Cancel is a flag
//! looked at between two objects and two pages.
//!
//! * SQL: the driver's schema-wide listing a page at a time where it has one (PostgreSQL, MySQL, MariaDB, ClickHouse) and the chosen
//!   objects are a fair part of the schema, `describe_object` one by one otherwise; the row estimates and table comments come from the
//!   server's catalog in one statement (`table_stats`). An object that fails to describe is kept, with its error, and the run goes on.
//! * MongoDB: `$sample` per collection (`mongo_sample`), and the indexes the server lists.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use engine_driver_host::SharedDriverSession;

use super::super::data_transfer::Namespace;
use super::super::schema_compare::read::{ReadFail, ReaderSource, SchemaReader, BULK_MIN};
use super::super::table_stats::{parse_stats, StatsSource, TableStats};
use crate::connections::ConnectionKind;
use crate::data_dictionary::{collection_from, object_from, CatalogNote, DictIndex, DictObject, Dictionary, Format, Include, Labels, ObjectKind};
use crate::mongo_admin::MongoIndexInfo;
use crate::mongo_sample::{self, Sample, Sampler};

/// What the file says besides the objects.
pub(super) struct Header {
    pub(super) connection: String,
    pub(super) scope: String,
    pub(super) generated: String,
    pub(super) tool: String,
    pub(super) labels: Labels,
    /// "80% of the documents", "Sampled, 100 documents": what a sampled collection says of itself.
    pub(super) present: fn(u8) -> String,
    pub(super) sampled: fn(usize) -> String,
}

pub(super) struct SqlWork {
    pub(super) reader: ReaderSource,
    pub(super) namespace: Namespace,
    pub(super) kind: ConnectionKind,
    /// The chosen objects, in the order of the file.
    pub(super) names: Vec<(String, ObjectKind)>,
    /// How many objects the namespace has (the pages of the bulk listing are worth it when the chosen ones are a fair part of them).
    pub(super) listed: usize,
    /// The catalog read of the row estimates and comments, when the dialect has one.
    pub(super) stats: Option<(StatsSource, String)>,
}

/// What a MongoDB read asks of a session.
pub(in crate::app) trait MongoSource: Send {
    /// The collections of the database, as the navigator lists them when it expands the database.
    fn collections(&mut self) -> Result<Vec<String>, String>;
    /// The `options.validator` of the collection as JSON, when it has one (and the driver can run a command to ask).
    fn validator(&mut self, collection: &str) -> Result<Option<String>, String>;
    fn sample(&mut self, collection: &str, size: u32, cancel: &AtomicBool) -> Result<Sample, String>;
    fn indexes(&mut self, collection: &str) -> Result<Vec<MongoIndexInfo>, String>;
    /// The server's reply to one read-only command on the database, `None` when the driver cannot run commands (the quick preview of a
    /// collection reads `listCollections` and `collStats` through it).
    fn command(&mut self, _command: serde_json::Value) -> Result<Option<serde_json::Value>, String> {
        Ok(None)
    }
}

pub(super) struct MongoWork {
    pub(super) source: Box<dyn MongoSource>,
    pub(super) collections: Vec<String>,
    pub(super) size: u32,
}

pub(super) enum Work {
    Sql(Box<SqlWork>),
    Mongo(MongoWork),
}

pub(super) struct Settings {
    pub(super) include: Include,
    pub(super) format: Format,
    pub(super) path: PathBuf,
    pub(super) header: Header,
}

/// A finished export.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Done {
    pub(super) path: PathBuf,
    pub(super) objects: usize,
    /// Objects listed with their error instead of their columns.
    pub(super) failed: usize,
}

/// Reads, renders and writes. `progress` hears `(done, total)` objects.
pub(super) fn run(work: Work, settings: Settings, cancel: &AtomicBool, progress: &mut dyn FnMut(usize, usize)) -> Result<Done, ReadFail> {
    let objects = match work {
        Work::Sql(work) => read_sql(*work, settings.include, cancel, progress)?,
        Work::Mongo(work) => read_mongo(work, settings.include, &settings.header, cancel, progress)?,
    };
    let (objects_count, failed) = (objects.len(), objects.iter().filter(|object| object.error.is_some()).count());
    let header = settings.header;
    let dictionary = Dictionary { connection: header.connection, scope: header.scope, generated: header.generated, tool: header.tool, objects, labels: header.labels };
    let text = settings.format.render(&dictionary);
    if cancel.load(Ordering::Acquire) {
        return Err(ReadFail::Cancelled);
    }
    std::fs::write(&settings.path, text.as_bytes()).map_err(|error| ReadFail::Failed(t!("data_dictionary.write_failed", path = settings.path.display().to_string(), error = error.to_string()).into_owned()))?;
    Ok(Done { path: settings.path, objects: objects_count, failed })
}

fn check(cancel: &AtomicBool) -> Result<(), ReadFail> {
    if cancel.load(Ordering::Acquire) {
        Err(ReadFail::Cancelled)
    } else {
        Ok(())
    }
}

fn read_sql(work: SqlWork, include: Include, cancel: &AtomicBool, progress: &mut dyn FnMut(usize, usize)) -> Result<Vec<DictObject>, ReadFail> {
    check(cancel)?;
    // The catalog's estimates and comments: a failure costs the file those and nothing else.
    let notes: HashMap<String, Arc<TableStats>> = work
        .stats
        .and_then(|(source, sql)| source.open().ok().and_then(|mut session| session.rows(&sql).ok()))
        .map(|rows| parse_stats(work.kind, &rows))
        .unwrap_or_default();
    let mut reader = work.reader.open(&work.namespace, work.kind)?;
    let mut objects = read_objects(&mut *reader, &work.names, work.listed, &notes, include, cancel, progress)?;
    // DynamoDB declares no other column, and finding more would read (and bill) items.
    if work.kind == ConnectionKind::Dynamodb {
        let note = t!("data_dictionary.keys_only").into_owned();
        for object in objects.iter_mut().filter(|object| object.error.is_none()) {
            object.note = Some(note.clone());
        }
    }
    Ok(objects)
}

pub(super) fn read_objects(
    reader: &mut dyn SchemaReader,
    names: &[(String, ObjectKind)],
    listed: usize,
    notes: &HashMap<String, Arc<TableStats>>,
    include: Include,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<Vec<DictObject>, ReadFail> {
    let total = names.len();
    let note_of = |name: &str| notes.get(name).map(|stats| CatalogNote { rows: stats.rows, comment: stats.comment.clone() });
    let kinds: HashMap<&str, ObjectKind> = names.iter().map(|(name, kind)| (name.as_str(), *kind)).collect();
    let mut built: HashMap<String, DictObject> = HashMap::with_capacity(total);
    progress(0, total);
    if total >= BULK_MIN && total.saturating_mul(4) >= listed {
        // An error here is not the read's: what was not fetched is described one by one below, and fails there if the server does.
        let _ = reader.describe_all(&mut |page| {
            if cancel.load(Ordering::Acquire) {
                return false;
            }
            for (name, properties) in page {
                if let Some(&kind) = kinds.get(name.as_str()) {
                    built.entry(name).or_insert_with_key(|name| object_from(name, kind, &properties, note_of(name).as_ref(), include));
                }
            }
            progress(built.len(), total);
            true
        });
        check(cancel)?;
    }
    for (name, kind) in names {
        check(cancel)?;
        if built.contains_key(name) {
            continue;
        }
        let object = match reader.describe(name) {
            Ok(Some(properties)) => object_from(name, *kind, &properties, note_of(name).as_ref(), include),
            Ok(None) => failed(name, *kind, t!("data_dictionary.gone").into_owned()),
            Err(error) => failed(name, *kind, error),
        };
        built.insert(name.clone(), object);
        progress(built.len(), total);
    }
    Ok(names.iter().filter_map(|(name, _)| built.remove(name)).collect())
}

fn failed(name: &str, kind: ObjectKind, error: String) -> DictObject {
    let mut object = DictObject::new(name, kind);
    object.error = Some(error);
    object
}

fn read_mongo(work: MongoWork, include: Include, header: &Header, cancel: &AtomicBool, progress: &mut dyn FnMut(usize, usize)) -> Result<Vec<DictObject>, ReadFail> {
    let MongoWork { mut source, collections, size } = work;
    let total = collections.len();
    progress(0, total);
    let mut objects = Vec::with_capacity(total);
    for name in &collections {
        check(cancel)?;
        let object = match source.sample(name, size, cancel) {
            Ok(sample) => {
                check(cancel)?;
                let indexes = if include.indexes {
                    // The indexes are a nicety: a collection whose listing failed still has its fields.
                    source.indexes(name).map(|infos| infos.iter().map(index_of).collect()).unwrap_or_default()
                } else {
                    Vec::new()
                };
                // A validator is a nicety too.
                let validator = if include.definitions { source.validator(name).ok().flatten() } else { None };
                collection_from(name, &sample, indexes, validator, &header.present, (header.sampled)(sample.documents))
            }
            Err(_) if cancel.load(Ordering::Acquire) => return Err(ReadFail::Cancelled),
            Err(error) => failed(name, ObjectKind::Collection, error),
        };
        objects.push(object);
        progress(objects.len(), total);
    }
    Ok(objects)
}

/// An index of the server as the file lists it: `field` for an ascending one, `field (-1)`, `field (text)` for the others.
fn index_of(info: &MongoIndexInfo) -> DictIndex {
    DictIndex {
        name: info.name.clone(),
        columns: info.keys.iter().map(|(field, kind)| if kind == "1" { field.clone() } else { format!("{field} ({kind})") }).collect(),
        unique: info.unique,
        method: None,
    }
}

// ---- the real MongoDB session ----------------------------------------------------------------------------

/// The user's MongoDB session, through the lock-free runner every read of a tab uses (a server that does not answer must not queue the
/// session's own page bookkeeping behind this read).
pub(in crate::app) struct SessionMongo {
    pub(super) session: Arc<SharedDriverSession>,
    pub(super) database: String,
    /// The navigator's own request for the collections of the database (what the tree asks when it expands it).
    pub(super) list_request: Option<engine_driver_api::NavigatorRequest>,
    /// Ask for the sample with one `aggregate` command (one `$sample` of the whole size) where the driver can run commands.
    pub(super) use_command: bool,
}

impl SessionMongo {
    pub(in crate::app) fn new(session: Arc<SharedDriverSession>, database: String, list_request: Option<engine_driver_api::NavigatorRequest>) -> Self {
        Self { session, database, list_request, use_command: true }
    }

    /// The server's reply to one read-only command, `None` when the driver cannot run commands.
    fn command(&self, command: serde_json::Value) -> Result<Option<serde_json::Value>, String> {
        let runner = self.session.query_runner().map_err(|error| error.to_string())?;
        let request = serde_json::json!({ "operation_id": runner.operation_id().0, "database": self.database, "command": command, "read_only": true });
        let text = match runner.mongo_command(&request.to_string()) {
            Ok(text) => text,
            Err(engine_driver_host::LoaderError::UnsupportedFeature { .. }) => return Ok(None),
            Err(error) => return Err(crate::sessions::redact_secrets(&error.to_string())),
        };
        let envelope: serde_json::Value = serde_json::from_str(&text).map_err(|error| format!("bad driver reply: {error}"))?;
        if envelope["ok"].as_bool() == Some(true) {
            return Ok(Some(envelope["value"]["reply"].clone()));
        }
        Err(crate::sessions::redact_secrets(envelope["error"]["message"].as_str().unwrap_or("the driver refused the command")))
    }

    /// The sample as one `$sample` of `size` documents.
    fn sample_by_command(&self, collection: &str, size: u32, sampler: &mut Sampler) -> Result<bool, String> {
        let command = serde_json::json!({ "aggregate": collection, "pipeline": [{ "$sample": { "size": size } }], "cursor": { "batchSize": size } });
        let Some(reply) = self.command(command)? else { return Ok(false) };
        for document in reply["cursor"]["firstBatch"].as_array().into_iter().flatten() {
            if let Ok(bson::Bson::Document(document)) = bson::Bson::try_from(document.clone()) {
                sampler.add_unique(&document);
            }
        }
        Ok(true)
    }

    /// The sample a page at a time (the driver pages an aggregation at 200 and draws the `$sample` again for each page: a document
    /// can come twice, so each is counted once by its `_id`).
    fn sample_by_pages(&self, collection: &str, size: u32, cancel: &AtomicBool, sampler: &mut Sampler) -> Result<(), String> {
        let mut offset = 0u64;
        while offset < u64::from(size) {
            if cancel.load(Ordering::Acquire) {
                return Err("cancelled".into());
            }
            let runner = self.session.query_runner().map_err(|error| error.to_string())?;
            let request = mongo_sample::sample_request(runner.operation_id(), &self.database, collection, size, offset);
            let limit = request.limit;
            let json = serde_json::to_string(&request).map_err(|error| error.to_string())?;
            let page = runner.open_query(&json).map_err(|error| crate::sessions::redact_secrets(&error.to_string()))?;
            let read = (0..page.row_count).try_for_each(|row| {
                let fields = self.session.inspect_row(page.page_id, row).map_err(|error| error.to_string())?;
                sampler.add_unique(&mongo_sample::document_of(fields.fields.iter().map(|field| (field.name.as_str(), &field.value))));
                Ok::<_, String>(())
            });
            runner.release_page(page.page_id);
            read?;
            if page.row_count < limit {
                break;
            }
            offset += limit;
        }
        Ok(())
    }
}

impl MongoSource for SessionMongo {
    fn collections(&mut self) -> Result<Vec<String>, String> {
        let request = self.list_request.clone().ok_or("The collections of this database cannot be listed.")?;
        let nodes = crate::navigator::sql_driver::collect_pages(request, false, |request| {
            let json = serde_json::to_string(request).map_err(|error| error.to_string())?;
            self.session.list_nav_nodes(&json).map_err(|error| crate::sessions::redact_secrets(&error.to_string()))
        })
        .map_err(|error| error.to_string())?;
        let mut names: Vec<String> = nodes
            .iter()
            .filter(|node| node.kind == "collection")
            .map(|node| node.payload.get("collection").and_then(serde_json::Value::as_str).unwrap_or(&node.label).to_owned())
            .collect();
        names.sort_by_key(|name| (name.to_lowercase(), name.clone()));
        Ok(names)
    }

    fn validator(&mut self, collection: &str) -> Result<Option<String>, String> {
        let Some(reply) = self.command(serde_json::json!({ "listCollections": 1, "filter": { "name": collection } }))? else { return Ok(None) };
        let validator = &reply["cursor"]["firstBatch"][0]["options"]["validator"];
        if validator.is_null() {
            return Ok(None);
        }
        // The relaxed form: numbers as numbers, the way a person writes a validator.
        let bson = bson::Bson::try_from(validator.clone()).map_err(|error| error.to_string())?;
        serde_json::to_string_pretty(&bson.into_relaxed_extjson()).map(Some).map_err(|error| error.to_string())
    }

    fn sample(&mut self, collection: &str, size: u32, cancel: &AtomicBool) -> Result<Sample, String> {
        let size = mongo_sample::clamp_size(size);
        let mut sampler = Sampler::new();
        if cancel.load(Ordering::Acquire) {
            return Err("cancelled".into());
        }
        if !(self.use_command && self.sample_by_command(collection, size, &mut sampler)?) {
            self.sample_by_pages(collection, size, cancel, &mut sampler)?;
        }
        Ok(sampler.finish())
    }

    fn command(&mut self, command: serde_json::Value) -> Result<Option<serde_json::Value>, String> {
        SessionMongo::command(self, command)
    }

    fn indexes(&mut self, collection: &str) -> Result<Vec<MongoIndexInfo>, String> {
        let runner = self.session.query_runner().map_err(|error| error.to_string())?;
        let request = crate::mongo_admin::list_indexes_request(&self.database, collection, runner.operation_id());
        let json = serde_json::to_string(&request).map_err(|error| error.to_string())?;
        let page = runner.open_query(&json).map_err(|error| crate::sessions::redact_secrets(&error.to_string()))?;
        let rows = (0..page.row_count).map(|row| self.session.inspect_row(page.page_id, row).map_err(|error| error.to_string())).collect::<Result<Vec<_>, _>>();
        runner.release_page(page.page_id);
        Ok(rows?.iter().filter_map(|row| MongoIndexInfo::from_fields(&row.fields)).collect())
    }
}

/// The names `names` that `wanted` holds, in order (the dialog's checked rows).
pub(super) fn chosen<T: Clone>(items: &[T], checked: &[bool]) -> Vec<T> {
    items.iter().zip(checked).filter(|(_, on)| **on).map(|(item, _)| item.clone()).collect()
}
