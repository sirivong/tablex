//! `get_ddl`: the statement that creates one object. The text is the driver's own (the one the
//! app's DDL tab and Properties show): a table's or view's through the table description, a
//! routine's, trigger's, sequence's and the like through the object source, an index's from the
//! table's index list. MongoDB has no DDL: the collection's options, validator and indexes are
//! read with `listCollections` and `listIndexes` and written as JSON.

use super::*;
use crate::tools::{DdlKind, GetDdlRequest, GetDdlResult};
use bson::Bson;
use serde_json::json;

/// Indexes one collection shows.
const MAX_COLLECTION_INDEXES: usize = 200;

/// `name` as an identifier of the engine of `kind`.
fn quote(kind: ConnectionKind, name: &str) -> String {
    match kind {
        ConnectionKind::MySql | ConnectionKind::MariaDb | ConnectionKind::ClickHouse => {
            format!("`{}`", name.replace('`', "``"))
        }
        ConnectionKind::Mssql => format!("[{}]", name.replace(']', "]]")),
        _ => format!("\"{}\"", name.replace('"', "\"\"")),
    }
}

/// A `CREATE INDEX` composed from what the table description says, for an engine that does not print one.
fn compose_index(kind: ConnectionKind, qualifier: Option<&str>, table: &str, index: &crate::table::IndexDescription) -> String {
    let table = match qualifier {
        Some(qualifier) => format!("{}.{}", quote(kind, qualifier), quote(kind, table)),
        None => quote(kind, table),
    };
    let columns = index.columns.iter().map(|column| quote(kind, column)).collect::<Vec<_>>().join(", ");
    format!(
        "CREATE {}INDEX {} ON {table} ({columns})",
        if index.unique { "UNIQUE " } else { "" },
        quote(kind, &index.name)
    )
}

impl ToolLayer {
    pub(super) fn get_ddl(&self, request: GetDdlRequest, cancel: &CancelToken, trace: &mut Trace) -> Result<GetDdlResult, AgentError> {
        Self::check_not_cancelled(cancel)?;
        let (info, _) = self.authorize(ToolName::GetDdl, &request.connection_id)?;
        let slot = self.open_slot(&info, trace)?;
        if slot.info.language == Language::Redis {
            return Err(AgentError::Unsupported(
                "get_ddl is not applicable to Redis: keys have a type and a value, not a definition (use execute_redis_command with TYPE and OBJECT ENCODING)".into(),
            ));
        }
        if request.name.trim().is_empty() {
            return Err(AgentError::invalid("`name` is the object's name; list_tables and list_routines name them"));
        }
        let wanted = request.kind;
        trace.statement = Some(format!("{} {}", wanted.map_or("default", |kind| ddl_word(kind)), clean_name(&request.name, MAX_NAME_CHARS)));
        if slot.info.language == Language::Mongo {
            return self.get_ddl_mongo(request, &info, &slot, cancel, trace);
        }
        Self::require_sql(&slot, ToolName::GetDdl)?;
        let kind = wanted.unwrap_or(DdlKind::Table);
        if slot.info.kind == ConnectionKind::Dynamodb && !matches!(kind, DdlKind::Table | DdlKind::Index) {
            return Err(AgentError::Unsupported(
                "DynamoDB has tables and their indexes only: get_ddl takes kind `table` (the CreateTable request as JSON) or `index`".into(),
            ));
        }
        if kind == DdlKind::Collection {
            return Err(AgentError::invalid("`collection` is for MongoDB connections; use table, view, index, function, ..."));
        }
        let (database, schema) = self.resolve_namespace(&slot, request.database.clone(), request.schema.clone())?;
        let schema = schema.filter(|_| slot.info.supports_schemas);
        let name = clean_name(&request.name, MAX_NAME_CHARS);
        let mut note = None;
        let ddl = match kind {
            DdlKind::Table | DdlKind::View | DdlKind::MaterializedView => {
                // A definition is what is declared: no item is read for it, at any access.
                let mut description = slot.session.describe_declared(&TableRef { database, schema, name: request.name.clone() })?;
                description.sanitize_with(&slot.masks);
                match description.ddl.take().filter(|ddl| !ddl.trim().is_empty()) {
                    Some(ddl) => ddl,
                    None => {
                        return Err(AgentError::Unsupported(format!(
                            "{} gives no DDL for `{name}`; describe_table lists its columns, keys and indexes",
                            slot.info.kind.display_name()
                        )))
                    }
                }
            }
            DdlKind::Index => {
                let Some(table) = request.table.as_deref().filter(|table| !table.is_empty()) else {
                    return Err(AgentError::invalid("an index needs `table`, the table it is on"));
                };
                let qualifier = match slot.info.kind {
                    ConnectionKind::MySql | ConnectionKind::MariaDb | ConnectionKind::ClickHouse => database.clone(),
                    _ => schema.clone(),
                };
                let description = slot.session.describe_declared(&TableRef { database, schema, name: table.to_owned() })?;
                let Some(index) = description
                    .indexes
                    .iter()
                    .find(|index| index.name == request.name)
                    .or_else(|| description.indexes.iter().find(|index| index.name.eq_ignore_ascii_case(&request.name)))
                else {
                    return Err(AgentError::driver(
                        "describe.not_found",
                        format!("table `{}` has no index named `{name}`", clean_name(table, MAX_NAME_CHARS)),
                        false,
                    ));
                };
                match index.definition.as_deref().filter(|text| !text.trim().is_empty()) {
                    Some(definition) => slot.masks.redact(definition),
                    None => {
                        note = Some(format!(
                            "{} does not print an index: this is composed from the index's columns (no method, filter, include or sort order)",
                            slot.info.kind.display_name()
                        ));
                        compose_index(slot.info.kind, qualifier.as_deref(), table, index)
                    }
                }
            }
            DdlKind::Collection => unreachable!("refused above"),
            other => {
                let reference = SchemaObjectRef {
                    database,
                    schema,
                    kind: other.object_kind().expect("a schema object kind"),
                    name: request.name.clone(),
                    arguments: request.arguments.clone(),
                    table: request.table.clone(),
                    identity: None,
                };
                slot.masks.redact(&slot.session.routine_source(&reference)?)
            }
        };
        let ddl = clean_multiline(&ddl);
        // DynamoDB's is comment lines over the JSON of its CreateTable request: the lines are the note, the JSON the text.
        if slot.info.kind == ConnectionKind::Dynamodb && kind == DdlKind::Table {
            let (about, request): (Vec<&str>, Vec<&str>) = ddl.lines().partition(|line| line.starts_with("-- "));
            let about = about.iter().map(|line| &line[3..]).collect::<Vec<_>>().join("\n");
            return Ok(finish(self, kind, name, request.join("\n"), "json", Some(about)));
        }
        // A DynamoDB index is described in words.
        let format = if slot.info.kind == ConnectionKind::Dynamodb { "text" } else { "sql" };
        Ok(finish(self, kind, name, ddl, format, note))
    }

    fn get_ddl_mongo(
        &self,
        request: GetDdlRequest,
        info: &ConnectionInfo,
        slot: &OpenSession,
        cancel: &CancelToken,
        trace: &mut Trace,
    ) -> Result<GetDdlResult, AgentError> {
        if !matches!(request.kind, None | Some(DdlKind::Collection)) {
            return Err(AgentError::invalid("on MongoDB `kind` is `collection` (or left out): a collection or a view"));
        }
        let (database, _) = self.resolve_namespace(slot, request.database, request.schema)?;
        let database = database.unwrap_or_default();
        Self::check_database(Some(&database))?;
        Self::check_collection(&request.name)?;
        let command = json!({"listCollections": 1, "filter": {"name": request.name}, "cursor": {"batchSize": 2}});
        let call = MongoCall {
            tool: ToolName::GetDdl,
            connection_id: &info.id,
            database: &database,
            collection: &request.name,
            command: &command,
            dangerous: None,
            schema: false,
        };
        let (listed, indexes) = self.run_mongo_slot(&call, false, info, slot, cancel, trace, |target| {
            let listed = mongo::run(target, &command)?;
            let is_view = first_document(&listed, "firstBatch").is_some_and(|found| found.get_str("type") == Ok("view"));
            let indexes = if is_view {
                None
            } else {
                // A role that may see the collection may list its indexes; a refusal is not an error here.
                mongo::run(target, &json!({"listIndexes": request.name, "cursor": {"batchSize": MAX_COLLECTION_INDEXES + 1}})).ok()
            };
            Ok((listed, indexes))
        })?;
        let name = clean_name(&request.name, MAX_NAME_CHARS);
        let Some(found) = first_document(&listed, "firstBatch") else {
            return Err(AgentError::driver(
                "describe.not_found",
                format!("database `{}` has no collection or view named `{name}`", clean_name(&database, MAX_NAME_CHARS)),
                false,
            ));
        };
        let options = found.get_document("options").cloned().unwrap_or_default();
        let validator = options.get("validator").cloned();
        let mut out = serde_json::Map::new();
        out.insert("name".into(), json!(found.get_str("name").unwrap_or(&request.name)));
        out.insert("type".into(), json!(found.get_str("type").unwrap_or("collection")));
        out.insert("options".into(), Bson::Document(options).into_relaxed_extjson());
        if let Some(validator) = validator {
            out.insert("validator".into(), validator.into_relaxed_extjson());
        }
        let mut shown = Vec::new();
        let mut cut = false;
        for document in indexes.iter().flat_map(|reply| batch_documents(reply, "firstBatch")) {
            if shown.len() == MAX_COLLECTION_INDEXES {
                cut = true;
                break;
            }
            let mut document = document.clone();
            document.remove("v");
            shown.push(Bson::Document(document).into_relaxed_extjson());
        }
        out.insert("indexes".into(), serde_json::Value::Array(shown));
        let text = serde_json::to_string_pretty(&serde_json::Value::Object(out)).map_err(|error| AgentError::Internal(error.to_string()))?;
        let note = cut.then(|| format!("only the first {MAX_COLLECTION_INDEXES} indexes are shown"));
        Ok(finish(self, DdlKind::Collection, name, clean_multiline(&slot.masks.redact(&text)), "json", note))
    }
}

fn ddl_word(kind: DdlKind) -> &'static str {
    match kind {
        DdlKind::Table => "table",
        DdlKind::View => "view",
        DdlKind::MaterializedView => "materialized_view",
        DdlKind::Function => "function",
        DdlKind::Procedure => "procedure",
        DdlKind::Trigger => "trigger",
        DdlKind::Event => "event",
        DdlKind::Sequence => "sequence",
        DdlKind::Type => "type",
        DdlKind::Package => "package",
        DdlKind::Index => "index",
        DdlKind::Collection => "collection",
    }
}

/// The documents of `reply.cursor.<key>`.
fn batch_documents<'a>(reply: &'a bson::Document, key: &str) -> impl Iterator<Item = &'a bson::Document> {
    reply
        .get_document("cursor")
        .ok()
        .and_then(|cursor| cursor.get_array(key).ok())
        .into_iter()
        .flatten()
        .filter_map(Bson::as_document)
}

fn first_document<'a>(reply: &'a bson::Document, key: &str) -> Option<&'a bson::Document> {
    batch_documents(reply, key).next()
}

/// Cuts the text to the byte limit and builds the result.
fn finish(layer: &ToolLayer, kind: DdlKind, name: String, ddl: String, format: &str, note: Option<String>) -> GetDdlResult {
    let cut = truncate_text(&ddl, layer.limits.max_ddl_bytes);
    GetDdlResult { kind, name, truncated: cut.is_some(), ddl: cut.unwrap_or(ddl), format: format.to_owned(), note }
}
