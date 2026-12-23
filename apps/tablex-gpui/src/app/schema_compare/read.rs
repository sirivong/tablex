//! Reading a schema for a compare: the names of its tables and views, then each one described, off the UI thread.
//!
//! **Dedicated sessions.** Each side is read on a session of its own (`secondary_session_spec`: the connection's credentials, TLS and
//! SSH tunnel), never the user's: a driver keeps one metadata connection per session, and a read of thousands of tables must not
//! queue behind (or in front of) what the user runs. The session goes when the read ends, fails or is cancelled.
//!
//! The objects are listed with the navigator's own request (a page at a time) and described with the driver's `describe_object`, one
//! call each, unless the driver has `metadata.schema_properties`: then a few requests give the columns, keys, indexes and foreign keys
//! of a page of tables at once (see [`SchemaReader::describe_all`]), and only what that left out (a view's source on some drivers, an
//! object that came in no page) is described one by one. Cancel is a flag looked at between two calls (and two pages), and the session
//! is dropped on the way out. The source is read whole; of the target only the tables the source also has are described (the rest are
//! names, which is all a drop needs).

use std::sync::atomic::{AtomicBool, Ordering};

use engine_driver_api::sql::{SqlObjectKind, SqlObjectProperties, TableProperties};
use engine_driver_host::DriverSession;

use super::super::data_transfer::Namespace;
use super::super::structure_edit::apply::SessionSpec;
use crate::connections::ConnectionKind;
use crate::data_dictionary::ObjectKind;
use crate::navigator::{schema_columns, sql_driver, LoadRequest, ObjectGroup};
use crate::sql_ddl::compare::{CompareOptions, SchemaSnapshot, SnapObject};
use crate::sql_ddl::NameRules;

/// What the compare asks of a side: its tables and views, and a description of each.
pub(in crate::app) trait SchemaReader: Send {
    /// `(name, is_view)` of the tables and views of the namespace.
    fn list(&mut self) -> Result<Vec<(String, bool)>, String>;
    /// Every table, view and materialized view of the namespace (what a data dictionary documents). A reader that has no
    /// materialized views says what `list` says.
    fn list_all(&mut self) -> Result<Vec<(String, crate::data_dictionary::ObjectKind)>, String> {
        use crate::data_dictionary::ObjectKind;
        Ok(self.list()?.into_iter().map(|(name, view)| (name, if view { ObjectKind::View } else { ObjectKind::Table })).collect())
    }
    /// `None`: the object is gone (dropped since the list was read).
    fn describe(&mut self, name: &str) -> Result<Option<TableProperties>, String>;
    /// The properties of the tables and views of the namespace in as few requests as the reader can, a page at a time: `page` gets
    /// each page (an object may be missing from it, or come without what a view needs: it is then described on its own) and says
    /// whether to go on. The default reads nothing. An error stops the pages; what came before is kept and the rest is described
    /// one by one, so the read fails only where a plain describe would.
    fn describe_all(&mut self, _page: &mut dyn FnMut(Vec<(String, TableProperties)>) -> bool) -> Result<(), String> {
        Ok(())
    }
}

/// Fewest objects to describe for the pages of `describe_all` to be worth asking: a few objects cost less one by one.
pub(in crate::app) const BULK_MIN: usize = 8;
/// Objects a page of `describe_all` holds: each comes with its whole description, so a page stays small.
const BULK_PAGE: u64 = 50;

#[cfg(test)]
pub(in crate::app) type InjectedReader = dyn Fn(&Namespace) -> Box<dyn SchemaReader> + Send + Sync;

/// How to open the session of one side.
pub(in crate::app) enum ReaderSource {
    Driver(Box<SessionSpec>),
    #[cfg(test)]
    Injected(std::sync::Arc<InjectedReader>),
}

impl ReaderSource {
    pub(in crate::app) fn open(self, namespace: &Namespace, kind: ConnectionKind) -> Result<Box<dyn SchemaReader>, String> {
        match self {
            Self::Driver(spec) => Ok(Box::new(DriverReader::open(*spec, namespace.clone(), kind)?)),
            #[cfg(test)]
            Self::Injected(make) => Ok(make(namespace)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum Side {
    Source,
    Target,
}

/// How far a read is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) struct Progress {
    pub(in crate::app) side: Side,
    pub(in crate::app) done: usize,
    pub(in crate::app) total: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub(in crate::app) enum ReadFail {
    Cancelled,
    Failed(String),
}

impl From<String> for ReadFail {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

/// One side of a read: where it is and what it is.
pub(in crate::app) struct SideRead {
    pub(in crate::app) source: ReaderSource,
    pub(in crate::app) namespace: Namespace,
    pub(in crate::app) kind: ConnectionKind,
}

/// Reads both sides on sessions opened here, and drops them when it returns. `progress` hears "N of M tables" of the side being read.
pub(in crate::app) fn read_sides(
    source: SideRead,
    target: SideRead,
    rules: NameRules,
    options: &CompareOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(Progress),
) -> Result<(SchemaSnapshot, SchemaSnapshot), ReadFail> {
    let mut source_reader = source.source.open(&source.namespace, source.kind)?;
    let source_snapshot = read_side(&mut *source_reader, source.kind, &source.namespace, None, rules, options, cancel, &mut |done, total| progress(Progress { side: Side::Source, done, total }))?;
    drop(source_reader);
    let wanted: Vec<&str> = source_snapshot.objects.keys().map(String::as_str).collect();
    let mut target_reader = target.source.open(&target.namespace, target.kind)?;
    let target_snapshot =
        read_side(&mut *target_reader, target.kind, &target.namespace, Some((&wanted, rules)), rules, options, cancel, &mut |done, total| progress(Progress { side: Side::Target, done, total }))?;
    Ok((source_snapshot, target_snapshot))
}

/// Reads one side: every object when `only` is `None`, else the ones whose name `only` holds are described and the others kept as names.
#[allow(clippy::too_many_arguments)]
pub(in crate::app) fn read_side(
    reader: &mut dyn SchemaReader,
    kind: ConnectionKind,
    namespace: &Namespace,
    only: Option<(&[&str], NameRules)>,
    _rules: NameRules,
    options: &CompareOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<SchemaSnapshot, ReadFail> {
    let check = || if cancel.load(Ordering::Acquire) { Err(ReadFail::Cancelled) } else { Ok(()) };
    check()?;
    let mut listed = reader.list()?;
    listed.retain(|(_, view)| if *view { options.views } else { options.tables });
    let held: Option<std::collections::HashSet<String>> = only.map(|(names, rules)| names.iter().map(|name| fold(rules, name)).collect());
    let describes = |name: &str| match (&held, only) {
        (Some(held), Some((_, rules))) => held.contains(&fold(rules, name)),
        _ => true,
    };
    let total = listed.iter().filter(|(name, _)| describes(name)).count();
    progress(0, total);
    let mut objects = std::collections::BTreeMap::new();
    let mut done = 0;
    // A page at a time, when it is worth it (the target of a small source in a large schema is not). `fetched` keeps only the objects
    // that are wanted, so it never outgrows the snapshot.
    let mut fetched: std::collections::HashMap<String, TableProperties> = std::collections::HashMap::new();
    if total >= BULK_MIN && total.saturating_mul(4) >= listed.len() {
        let wanted: std::collections::HashSet<&str> = listed.iter().filter(|(name, _)| describes(name)).map(|(name, _)| name.as_str()).collect();
        // An error here is not the read's: the objects not fetched are described one by one below, and fail there if the server does.
        let _ = reader.describe_all(&mut |page| {
            if check().is_err() {
                return false;
            }
            for (name, properties) in page {
                if wanted.contains(name.as_str()) && fetched.insert(name, properties).is_none() {
                    done += 1;
                }
            }
            progress(done, total);
            true
        });
        check()?;
    }
    for (name, view) in listed {
        check()?;
        if !describes(&name) {
            objects.insert(name, SnapObject { view, properties: None });
            continue;
        }
        let properties = match fetched.remove(&name) {
            Some(properties) => Some(properties),
            None => {
                let properties = reader.describe(&name).map_err(|error| ReadFail::Failed(format!("{name}: {error}")))?;
                done += 1;
                progress(done, total);
                properties
            }
        };
        // Gone since it was listed: not part of the snapshot.
        if let Some(properties) = properties {
            objects.insert(name, SnapObject { view, properties: Some(properties) });
        }
    }
    Ok(SchemaSnapshot { kind, qualifier: crate::sql_ddl::compare::qualifier_of(kind, &namespace.database, &namespace.schema), objects })
}

fn fold(rules: NameRules, name: &str) -> String {
    if rules.ignore_case {
        name.to_ascii_lowercase()
    } else {
        name.to_owned()
    }
}

// ---- the driver ----------------------------------------------------------------------------------------

struct DriverReader {
    session: DriverSession,
    namespace: Namespace,
    supports_schemas: bool,
    /// The driver has `metadata.schema_properties`.
    bulk: bool,
    /// A description may read items of the table: not on DynamoDB, which bills each one.
    read_items: bool,
    /// This session's own SSH tunnel; declared last, it goes after the session has disconnected through it.
    _tunnel: Option<engine_connect::connect::LiveTunnel>,
}

impl DriverReader {
    fn open(spec: SessionSpec, namespace: Namespace, kind: ConnectionKind) -> Result<Self, String> {
        let (session, tunnel) = spec.open()?;
        let supports_schemas = supports_schemas(&session, kind);
        let bulk = session.capabilities().has(engine_driver_api::Capability::MetadataSchemaProperties);
        Ok(Self { session, namespace, supports_schemas, bulk, read_items: kind != ConnectionKind::Dynamodb, _tunnel: tunnel })
    }
}

/// Whether the session's namespaces are schemas: the connect reply's dialect, else the driver's static one, else what the kind
/// says (the same order the navigator uses).
pub(in crate::app) fn supports_schemas(session: &DriverSession, kind: ConnectionKind) -> bool {
    session
        .connection_dialect()
        .or(session.capabilities().sql_dialect.as_ref())
        .map_or(kind == ConnectionKind::Postgres, |dialect| dialect.supports_schemas)
}

fn node_name(node: &engine_driver_api::NavigatorNode) -> &str {
    node.payload.get("object").and_then(serde_json::Value::as_str).filter(|name| !name.is_empty()).unwrap_or(&node.label)
}

/// The names of the tables and views of `namespace`, a page of the navigator at a time.
pub(in crate::app) fn list_objects(session: &mut DriverSession, namespace: &Namespace, supports_schemas: bool) -> Result<Vec<(String, bool)>, String> {
    Ok(list_all_objects(session, namespace, supports_schemas)?
        .into_iter()
        .filter_map(|(name, kind)| match kind {
            ObjectKind::Table => Some((name, false)),
            ObjectKind::View => Some((name, true)),
            _ => None,
        })
        .collect())
}

/// [`list_objects`] with the materialized views the same listing carries (the plain listing of PostgreSQL has them).
pub(in crate::app) fn list_all_objects(session: &mut DriverSession, namespace: &Namespace, supports_schemas: bool) -> Result<Vec<(String, ObjectKind)>, String> {
    let load = LoadRequest::Objects { connection: namespace.connection.clone(), database: namespace.database.clone(), schema: namespace.schema.clone(), group: ObjectGroup::Tables };
    let request = sql_driver::catalog_request(&load, supports_schemas, None).ok_or("This driver does not list its tables.")?;
    let nodes = sql_driver::collect_pages(request, false, |request| {
        let json = serde_json::to_string(request).map_err(|error| error.to_string())?;
        session.list_nav_nodes(&json).map_err(|error| crate::sessions::redact_secrets(&error.to_string()))
    })
    .map_err(|error| error.to_string())?;
    Ok(nodes
        .iter()
        .filter_map(|node| {
            let kind = match node.kind.as_str() {
                "table" => ObjectKind::Table,
                "view" => ObjectKind::View,
                "materialized_view" => ObjectKind::MaterializedView,
                _ => return None,
            };
            Some((node_name(node).to_owned(), kind))
        })
        .collect())
}

/// What the driver says of one table or view; `None`: it is gone.
pub(in crate::app) fn describe_one(session: &DriverSession, namespace: &Namespace, supports_schemas: bool, name: &str) -> Result<Option<TableProperties>, String> {
    describe_reading(session, namespace, supports_schemas, name, true)
}

/// [`describe_one`]; with `read_items` off no item of a DynamoDB table is read (see `spawn_describe_reading`).
fn describe_reading(session: &DriverSession, namespace: &Namespace, supports_schemas: bool, name: &str, read_items: bool) -> Result<Option<TableProperties>, String> {
    let mut request = serde_json::json!({ "object": name });
    if !read_items {
        request["sample"] = false.into();
    }
    if !namespace.database.is_empty() {
        request["database"] = namespace.database.clone().into();
    }
    if supports_schemas && !namespace.schema.is_empty() {
        request["schema"] = namespace.schema.clone().into();
    }
    match session.describe_object(&request) {
        Ok(described) => serde_json::from_value(described).map(Some).map_err(|error| error.to_string()),
        Err(engine_driver_host::LoaderError::DriverRejected { code, .. }) if code == engine_driver_api::sql::codes::DESCRIBE_NOT_FOUND => Ok(None),
        Err(error) => Err(crate::sessions::redact_secrets(&error.to_string())),
    }
}

/// Whether the session's namespaces are schemas (see below).
#[cfg(test)]
pub(in crate::app) fn session_supports_schemas(session: &DriverSession, kind: ConnectionKind) -> bool {
    supports_schemas(session, kind)
}

impl SchemaReader for DriverReader {
    fn list(&mut self) -> Result<Vec<(String, bool)>, String> {
        list_objects(&mut self.session, &self.namespace, self.supports_schemas)
    }

    fn list_all(&mut self) -> Result<Vec<(String, ObjectKind)>, String> {
        list_all_objects(&mut self.session, &self.namespace, self.supports_schemas)
    }

    fn describe(&mut self, name: &str) -> Result<Option<TableProperties>, String> {
        describe_reading(&self.session, &self.namespace, self.supports_schemas, name, self.read_items)
    }

    fn describe_all(&mut self, page: &mut dyn FnMut(Vec<(String, TableProperties)>) -> bool) -> Result<(), String> {
        if self.bulk {
            describe_pages(&mut self.session, &self.namespace, self.supports_schemas, page)?;
        }
        Ok(())
    }
}

/// The objects of a page of `properties` nodes. A node that is not one, and a view without its source (the compare shows that
/// text, and some drivers have it only per view), is left out: it is described on its own.
fn objects_of(nodes: Vec<engine_driver_api::NavigatorNode>) -> Vec<(String, TableProperties)> {
    nodes
        .into_iter()
        .filter(|node| node.kind == "properties")
        .filter_map(|node| serde_json::from_value::<SqlObjectProperties>(node.payload).ok())
        .filter(|object| object.object_kind == SqlObjectKind::Table || object.properties.ddl.is_some())
        .map(|object| (object.object.object, object.properties))
        .collect()
}

/// The pages of the driver's schema-wide properties listing, each handed to `page` (see [`SchemaReader::describe_all`]).
pub(in crate::app) fn describe_pages(
    session: &mut DriverSession,
    namespace: &Namespace,
    supports_schemas: bool,
    page: &mut dyn FnMut(Vec<(String, TableProperties)>) -> bool,
) -> Result<(), String> {
    let mut request = schema_columns::properties_request(&namespace.database, &namespace.schema, supports_schemas, BULK_PAGE);
    let mut last_cursor: Option<String> = None;
    loop {
        let json = serde_json::to_string(&request).map_err(|error| error.to_string())?;
        let reply = session.list_nav_nodes(&json).map_err(|error| crate::sessions::redact_secrets(&error.to_string()))?;
        let objects = objects_of(reply.nodes);
        if !page(objects) {
            return Ok(());
        }
        match reply.next_cursor {
            Some(cursor) if last_cursor.as_deref() != Some(&cursor) => {
                request.cursor = Some(cursor.clone());
                last_cursor = Some(cursor);
            }
            Some(_) => return Err("the driver repeated a page cursor".to_owned()),
            None => return Ok(()),
        }
    }
}

impl Drop for DriverReader {
    fn drop(&mut self) {
        let _ = self.session.disconnect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine_driver_api::NavigatorNode;

    fn node(kind: &str, name: &str, object_kind: SqlObjectKind, ddl: Option<&str>) -> NavigatorNode {
        let payload = SqlObjectProperties {
            object: engine_driver_api::sql::SqlObjectRef { database: Some("app".into()), schema: Some("public".into()), object: name.into() },
            object_kind,
            properties: TableProperties { ddl: ddl.map(str::to_owned), ..TableProperties::default() },
        };
        NavigatorNode {
            id: format!("properties:{name}"),
            kind: kind.into(),
            label: name.into(),
            subtitle: None,
            icon: None,
            has_children: false,
            payload: serde_json::to_value(payload).unwrap(),
            actions: Vec::new(),
        }
    }

    #[test]
    fn a_page_of_properties_keeps_tables_and_views_with_their_source_and_nothing_else() {
        let names = |nodes| objects_of(nodes).into_iter().map(|(name, _)| name).collect::<Vec<_>>();
        let page = vec![
            node("properties", "t", SqlObjectKind::Table, None),
            node("properties", "v_source", SqlObjectKind::View, Some("CREATE VIEW v_source AS SELECT 1")),
            // The driver has the source of this one only per view: it is described on its own.
            node("properties", "v_bare", SqlObjectKind::View, None),
            node("column", "not_a_properties_node", SqlObjectKind::Table, None),
        ];
        assert_eq!(names(page), ["t", "v_source"]);
        let mut broken = node("properties", "x", SqlObjectKind::Table, None);
        broken.payload = serde_json::json!({ "object": 3 });
        assert!(names(vec![broken]).is_empty(), "a payload that is not one is left to describe");
    }
}
