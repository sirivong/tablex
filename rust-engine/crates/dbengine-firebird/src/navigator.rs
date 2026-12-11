//! `dbengine_list_nav_nodes`: database -> objects -> columns.
//!
//! A Firebird connection is to one database, and before Firebird 6 a database has no schemas: the
//! `database` level is that database, and its objects hang directly under it. The level is chosen from
//! the parent node's `payload` (the host echoes it back in `NavigatorRequest.payload`;
//! `NavigatorRequest.database` mirrors `payload.database`):
//!
//! | request                              | lists                                  |
//! |--------------------------------------|----------------------------------------|
//! | no `database`                        | the database                           |
//! | `database`                           | the tables and views (no system ones)  |
//! | `database` + `kind`                  | the objects of one kind                |
//! | `database` + `object`                | columns of that object                 |
//! | `database` + `columns: true`         | the columns of every table and view    |
//!
//! `kind` is one of `function` (stored functions, Firebird 3+, and UDFs; not a package's),
//! `procedure`, `trigger` (of tables, views and the database), `sequence` (generators; the
//! generators of identity columns are the column's), `package` (Firebird 3+), `domain`, `exception`
//! and `system_table` (the `RDB$`, `MON$` and `SEC$` tables, in their own group). `materialized_view`,
//! `type` and `event` have no listing here and answer an empty page. An unknown kind is
//! `navigator.bad_request`. Indexes, constraints and a table's triggers are part of the table's
//! description (`describe_object`), not nodes of their own.
//!
//! Firebird 6 adds schemas (`RDB$SCHEMA_NAME` in the catalog, a `schema` level): not built here.
//!
//! `payload.filter` is a case-insensitive literal substring of object names (`CONTAINING`). Paging:
//! `limit` (0 = 500, at most 5000) and an opaque `cursor` (the next offset); objects are paged in SQL
//! (`OFFSET`/`FETCH`), the other levels slice their small result.
//!
//! Node kinds (also advertised as `navigator_kinds`): `database`, `table`, `view`, `system_table`,
//! `function`, `procedure`, `trigger`, `sequence`, `package`, `domain`, `exception`, `column`.
//! Payloads follow the shared SQL contract (`SqlObjectRef` for tables and views,
//! `SchemaObjectRef` for the objects of a `SchemaObjectKind`).

use crate::catalog;
use crate::conn::{lit, rows, text, Area, FbConnection};
use engine_driver_kit::api::sql::{
    parse_schema_columns_cursor, schema_columns_cursor, SchemaObjectKind, SchemaObjectRef, SqlColumnNode, SqlObjectRef,
};
use engine_driver_kit::api::{NavigatorNode, NavigatorPage, NavigatorRequest};
use engine_driver_kit::BackendError;
use rsfbclient::SimpleConnection;
use serde_json::{json, Value};

pub(crate) const NAVIGATOR_KINDS: [&str; 12] = [
    "database",
    "table",
    "view",
    "system_table",
    "function",
    "procedure",
    "trigger",
    "sequence",
    "package",
    "domain",
    "exception",
    "column",
];

const DEFAULT_PAGE: u64 = 500;
const MAX_PAGE: u64 = 5000;

/// What an `objects` request lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Tables and views.
    Relations,
    SystemTable,
    Function,
    Procedure,
    Trigger,
    Sequence,
    Package,
    Domain,
    Exception,
    /// A kind this database has no listing for.
    Empty,
}

impl Kind {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "system_table" => Self::SystemTable,
            "domain" => Self::Domain,
            "exception" => Self::Exception,
            other => match SchemaObjectKind::parse(other)? {
                SchemaObjectKind::Function => Self::Function,
                SchemaObjectKind::Procedure => Self::Procedure,
                SchemaObjectKind::Trigger => Self::Trigger,
                SchemaObjectKind::Sequence => Self::Sequence,
                SchemaObjectKind::Package => Self::Package,
                SchemaObjectKind::MaterializedView | SchemaObjectKind::Type | SchemaObjectKind::Event => Self::Empty,
            },
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Level<'a> {
    Databases,
    Objects {
        database: &'a str,
        filter: Option<&'a str>,
        kind: Option<Kind>,
    },
    Columns {
        database: &'a str,
        object: &'a str,
    },
    /// The columns of every table and view.
    SchemaColumns {
        database: &'a str,
    },
}

fn payload_str<'a>(request: &'a NavigatorRequest, key: &str) -> Option<&'a str> {
    request
        .payload
        .as_ref()?
        .get(key)?
        .as_str()
        .filter(|value| !value.is_empty())
}

fn bad_request(message: impl Into<String>) -> BackendError {
    BackendError::with_code("navigator.bad_request", message)
}

fn level(request: &NavigatorRequest) -> Result<Level<'_>, BackendError> {
    let database = request
        .database
        .as_deref()
        .filter(|database| !database.is_empty())
        .or_else(|| payload_str(request, "database"))
        .or_else(|| {
            request
                .parent
                .as_deref()
                .and_then(|parent| parent.strip_prefix("database:"))
        });
    let object = payload_str(request, "object");
    Ok(match (database, object) {
        (None, None) => Level::Databases,
        (Some(database), None)
            if request.payload.as_ref().and_then(|payload| payload.get("columns")) == Some(&Value::Bool(true)) =>
        {
            Level::SchemaColumns { database }
        }
        (Some(database), None) => Level::Objects {
            database,
            filter: payload_str(request, "filter"),
            kind: match payload_str(request, "kind") {
                None => None,
                Some(name) => Some(Kind::parse(name).ok_or_else(|| bad_request(format!("unknown object kind `{name}`")))?),
            },
        },
        (Some(database), Some(object)) => Level::Columns { database, object },
        (None, Some(_)) => return Err(bad_request("an object parent needs its database")),
    })
}

/// `(offset, limit)` of the requested page.
fn window(request: &NavigatorRequest) -> Result<(usize, usize), BackendError> {
    let offset = match request.cursor.as_deref().filter(|cursor| !cursor.is_empty()) {
        None => 0,
        Some(cursor) => cursor
            .parse::<usize>()
            .map_err(|_| bad_request("invalid navigator cursor"))?,
    };
    let limit = match request.limit {
        0 => DEFAULT_PAGE,
        limit => limit.min(MAX_PAGE),
    };
    Ok((offset, limit as usize))
}

fn page_of<T>(items: Vec<T>, offset: usize, limit: usize) -> (Vec<T>, Option<String>) {
    let total = items.len();
    let page: Vec<T> = items.into_iter().skip(offset).take(limit).collect();
    let next = (offset + page.len() < total).then(|| (offset + page.len()).to_string());
    (page, next)
}

/// The name a database goes by in the navigator: the last part of its alias or path.
pub(crate) fn database_label(database: &str) -> String {
    let name = database.rsplit(['/', '\\']).find(|part| !part.is_empty()).unwrap_or(database);
    name.to_owned()
}

pub(crate) fn list_nav_nodes(connection: &FbConnection, request: &NavigatorRequest) -> Result<NavigatorPage, BackendError> {
    let level = level(request)?;
    if let Level::SchemaColumns { database } = level {
        return schema_columns_page(connection, request, database);
    }
    let (offset, limit) = window(request)?;
    // On the metadata attachment: never behind a running user query.
    connection.with_meta(Area::Navigator, |conn| match level {
        Level::SchemaColumns { .. } => Err(bad_request("schema columns are answered before the page window")),
        Level::Databases => Ok(NavigatorPage {
            nodes: vec![database_node(&database_label(&connection.config().database))],
            next_cursor: None,
        }),
        Level::Objects { database, filter, kind } => objects(conn, database, filter, kind, offset, limit),
        Level::Columns { database, object } => {
            // The name as the catalog spells it, so a payload echoed back finds its object.
            let (name, columns) = match catalog::resolve(conn, Area::Navigator, object)? {
                Some(found) => (found.name.clone(), catalog::columns(conn, Area::Navigator, &found.name)?),
                None => (object.to_owned(), Vec::new()),
            };
            let (page, next_cursor) = page_of(columns, offset, limit);
            Ok(NavigatorPage {
                nodes: page.into_iter().map(|column| column_node(database, &name, &column)).collect(),
                next_cursor,
            })
        }
    })
}

/// One page of the database's columns; one extra row tells whether another page exists.
fn schema_columns_page(
    connection: &FbConnection,
    request: &NavigatorRequest,
    database: &str,
) -> Result<NavigatorPage, BackendError> {
    let limit = match request.limit {
        0 => DEFAULT_PAGE,
        limit => limit.min(MAX_PAGE),
    } as usize;
    let after = match request.cursor.as_deref().filter(|cursor| !cursor.is_empty()) {
        None => None,
        Some(cursor) => Some(parse_schema_columns_cursor(cursor).ok_or_else(|| bad_request("invalid navigator cursor"))?),
    };
    let mut found = connection.with_meta(Area::Navigator, |conn| {
        catalog::schema_columns(conn, Area::Navigator, after, limit + 1)
    })?;
    let next_cursor = (found.len() > limit).then(|| {
        found.truncate(limit);
        let (table, position, _) = &found[limit - 1];
        schema_columns_cursor(table, *position)
    });
    Ok(NavigatorPage {
        nodes: found
            .iter()
            .map(|(table, _, column)| column_node(database, table, column))
            .collect(),
        next_cursor,
    })
}

/// How an object-level request selects: the statement lists `(name, extra)` of the database.
fn objects(
    conn: &mut SimpleConnection,
    database: &str,
    filter: Option<&str>,
    kind: Option<Kind>,
    offset: usize,
    limit: usize,
) -> Result<NavigatorPage, BackendError> {
    let kind = kind.unwrap_or(Kind::Relations);
    // `(from .. where, name, extra)`; the system flag of a user object is 0 or NULL.
    let (from, name, extra) = match kind {
        Kind::Relations => (
            "RDB$RELATIONS o WHERE COALESCE(o.RDB$SYSTEM_FLAG, 0) = 0 AND o.RDB$RELATION_TYPE <> 3",
            "o.RDB$RELATION_NAME",
            "o.RDB$RELATION_TYPE",
        ),
        Kind::SystemTable => (
            "RDB$RELATIONS o WHERE COALESCE(o.RDB$SYSTEM_FLAG, 0) <> 0 OR o.RDB$RELATION_TYPE = 3",
            "o.RDB$RELATION_NAME",
            "o.RDB$RELATION_TYPE",
        ),
        Kind::Function => (
            "RDB$FUNCTIONS o WHERE COALESCE(o.RDB$SYSTEM_FLAG, 0) = 0 AND o.RDB$PACKAGE_NAME IS NULL",
            "o.RDB$FUNCTION_NAME",
            "''",
        ),
        Kind::Procedure => (
            "RDB$PROCEDURES o WHERE COALESCE(o.RDB$SYSTEM_FLAG, 0) = 0 AND o.RDB$PACKAGE_NAME IS NULL",
            "o.RDB$PROCEDURE_NAME",
            "''",
        ),
        Kind::Trigger => (
            "RDB$TRIGGERS o WHERE COALESCE(o.RDB$SYSTEM_FLAG, 0) = 0",
            "o.RDB$TRIGGER_NAME",
            "COALESCE(o.RDB$RELATION_NAME, '')",
        ),
        Kind::Sequence => (
            "RDB$GENERATORS o WHERE COALESCE(o.RDB$SYSTEM_FLAG, 0) = 0",
            "o.RDB$GENERATOR_NAME",
            "''",
        ),
        Kind::Package => (
            "RDB$PACKAGES o WHERE COALESCE(o.RDB$SYSTEM_FLAG, 0) = 0",
            "o.RDB$PACKAGE_NAME",
            "''",
        ),
        Kind::Domain => (
            "RDB$FIELDS o WHERE COALESCE(o.RDB$SYSTEM_FLAG, 0) = 0 AND o.RDB$FIELD_NAME NOT STARTING WITH 'RDB$' \
             AND o.RDB$FIELD_NAME NOT STARTING WITH 'MON$' AND o.RDB$FIELD_NAME NOT STARTING WITH 'SEC$'",
            "o.RDB$FIELD_NAME",
            "''",
        ),
        Kind::Exception => (
            "RDB$EXCEPTIONS o WHERE COALESCE(o.RDB$SYSTEM_FLAG, 0) = 0",
            "o.RDB$EXCEPTION_NAME",
            "''",
        ),
        // Kinds this server has no listing for answer an empty page.
        Kind::Empty => {
            return Ok(NavigatorPage {
                nodes: Vec::new(),
                next_cursor: None,
            })
        }
    };
    let mut sql = format!("SELECT {name}, {extra} FROM {from}");
    if let Some(filter) = filter {
        sql.push_str(&format!(" AND {name} CONTAINING {}", lit(filter)));
    }
    // One extra row tells whether another page exists.
    sql.push_str(&format!(" ORDER BY {name} OFFSET {offset} ROWS FETCH FIRST {} ROWS ONLY", limit + 1));
    let found = rows(conn, Area::Navigator, &sql)?;
    let mut nodes: Vec<NavigatorNode> = found
        .iter()
        .map(|row| {
            let (object, extra) = (text(row, 0), text(row, 1));
            match kind {
                Kind::Relations | Kind::SystemTable => {
                    let node_kind = match (kind, extra.trim()) {
                        (Kind::SystemTable, _) => "system_table",
                        (_, "1") => "view",
                        _ => "table",
                    };
                    object_node(database, node_kind, &object)
                }
                Kind::Function => schema_object_node(database, SchemaObjectKind::Function, &object, None),
                Kind::Procedure => schema_object_node(database, SchemaObjectKind::Procedure, &object, None),
                Kind::Trigger => schema_object_node(database, SchemaObjectKind::Trigger, &object, Some(extra.as_str()).filter(|table| !table.is_empty())),
                Kind::Sequence => schema_object_node(database, SchemaObjectKind::Sequence, &object, None),
                Kind::Package => schema_object_node(database, SchemaObjectKind::Package, &object, None),
                Kind::Domain => plain_node(database, "domain", &object),
                Kind::Exception => plain_node(database, "exception", &object),
                Kind::Empty => unreachable!("answered above"),
            }
        })
        .collect();
    let next_cursor = (nodes.len() > limit).then(|| (offset + limit).to_string());
    nodes.truncate(limit);
    Ok(NavigatorPage { nodes, next_cursor })
}

fn database_node(name: &str) -> NavigatorNode {
    NavigatorNode {
        id: format!("database:{name}"),
        kind: "database".into(),
        label: name.into(),
        subtitle: None,
        icon: Some("database".into()),
        has_children: true,
        payload: json!({ "database": name }),
        actions: vec!["refresh".into()],
    }
}

fn object_ref(database: &str, object: &str) -> SqlObjectRef {
    SqlObjectRef {
        database: Some(database.to_owned()),
        schema: None,
        object: object.to_owned(),
    }
}

fn payload_of(value: &impl serde::Serialize) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

fn object_node(database: &str, kind: &'static str, name: &str) -> NavigatorNode {
    NavigatorNode {
        id: format!("{kind}:{database}:{name}"),
        kind: kind.into(),
        label: name.into(),
        subtitle: None,
        icon: Some(if kind == "system_table" { "table" } else { kind }.into()),
        has_children: true,
        payload: payload_of(&object_ref(database, name)),
        actions: vec!["open_query".into(), "describe".into(), "refresh".into()],
    }
}

fn schema_object_node(database: &str, kind: SchemaObjectKind, name: &str, table: Option<&str>) -> NavigatorNode {
    let reference = SchemaObjectRef {
        database: Some(database.to_owned()),
        schema: None,
        kind,
        name: name.to_owned(),
        arguments: None,
        table: table.map(str::to_owned),
        identity: None,
    };
    NavigatorNode {
        id: format!("{}:{database}:{name}", kind.as_str()),
        kind: kind.as_str().into(),
        label: name.into(),
        subtitle: table.map(str::to_owned),
        icon: Some(kind.as_str().into()),
        has_children: false,
        payload: payload_of(&reference),
        actions: vec!["describe".into(), "refresh".into()],
    }
}

/// A node of a kind that is not a `SchemaObjectKind` (a domain, an exception): its payload names the
/// `kind` as a string, and `describe_object` reads it back.
fn plain_node(database: &str, kind: &'static str, name: &str) -> NavigatorNode {
    NavigatorNode {
        id: format!("{kind}:{database}:{name}"),
        kind: kind.into(),
        label: name.into(),
        subtitle: None,
        icon: Some(kind.into()),
        has_children: false,
        payload: json!({ "database": database, "kind": kind, "name": name }),
        actions: vec!["describe".into(), "refresh".into()],
    }
}

fn column_node(database: &str, object: &str, column: &catalog::ColumnInfo) -> NavigatorNode {
    let details = column.detail();
    let payload = SqlColumnNode {
        object: object_ref(database, object),
        column: details.name.clone(),
        details: details.clone(),
    };
    NavigatorNode {
        id: format!("column:{database}:{object}:{}", details.name),
        kind: "column".into(),
        icon: Some(if details.primary_key { "key" } else { "column" }.into()),
        label: details.name,
        subtitle: Some(details.data_type),
        has_children: false,
        payload: payload_of(&payload),
        actions: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(parent: Option<&str>, database: Option<&str>, payload: Option<Value>) -> NavigatorRequest {
        NavigatorRequest {
            parent: parent.map(String::from),
            database: database.map(String::from),
            payload,
            cursor: None,
            limit: 0,
        }
    }

    #[test]
    fn level_follows_the_parent_payload() {
        assert_eq!(level(&request(None, None, None)).unwrap(), Level::Databases);
        assert_eq!(
            level(&request(Some("database:employee"), None, None)).unwrap(),
            Level::Objects { database: "employee", filter: None, kind: None }
        );
        let kind = request(None, Some("employee"), Some(json!({"database": "employee", "filter": "emp", "kind": "exception"})));
        assert_eq!(
            level(&kind).unwrap(),
            Level::Objects { database: "employee", filter: Some("emp"), kind: Some(Kind::Exception) }
        );
        for (name, expected) in [
            ("function", Kind::Function),
            ("procedure", Kind::Procedure),
            ("trigger", Kind::Trigger),
            ("sequence", Kind::Sequence),
            ("package", Kind::Package),
            ("domain", Kind::Domain),
            ("system_table", Kind::SystemTable),
            ("type", Kind::Empty),
            ("materialized_view", Kind::Empty),
        ] {
            assert_eq!(Kind::parse(name), Some(expected), "{name}");
        }
        let table = request(None, None, Some(json!({"database": "employee", "object": "T"})));
        assert_eq!(level(&table).unwrap(), Level::Columns { database: "employee", object: "T" });
        let all = request(None, Some("employee"), Some(json!({"database": "employee", "columns": true})));
        assert_eq!(level(&all).unwrap(), Level::SchemaColumns { database: "employee" });
        let one = request(None, Some("employee"), Some(json!({"object": "T", "columns": true})));
        assert!(matches!(level(&one).unwrap(), Level::Columns { .. }));
        let unknown = request(None, Some("employee"), Some(json!({"kind": "cluster"})));
        assert_eq!(level(&unknown).unwrap_err().code.as_deref(), Some("navigator.bad_request"));
        assert!(level(&request(None, None, Some(json!({"object": "T"})))).is_err());
    }

    #[test]
    fn a_database_is_named_by_the_end_of_its_path() {
        assert_eq!(database_label("employee"), "employee");
        assert_eq!(database_label("/var/lib/firebird/data/app.fdb"), "app.fdb");
        assert_eq!(database_label(r"C:\Data\app.fdb"), "app.fdb");
    }

    #[test]
    fn paging_slices_and_the_window_validates_its_cursor() {
        let (page, next) = page_of(vec![1, 2, 3, 4, 5], 0, 2);
        assert_eq!((page, next.as_deref()), (vec![1, 2], Some("2")));
        let (page, next) = page_of(vec![1, 2, 3, 4, 5], 4, 2);
        assert_eq!((page, next), (vec![5], None));
        let mut request = request(None, None, None);
        assert_eq!(window(&request).unwrap(), (0, 500));
        request.limit = 1_000_000;
        request.cursor = Some("40".into());
        assert_eq!(window(&request).unwrap(), (40, 5000));
        request.cursor = Some("bogus".into());
        assert!(window(&request).is_err());
    }

    #[test]
    fn nodes_carry_reusable_payloads() {
        let node = object_node("employee", "view", "V");
        assert_eq!(node.id, "view:employee:V");
        let reference: SqlObjectRef = serde_json::from_value(node.payload).unwrap();
        assert_eq!(reference, object_ref("employee", "V"));
        let sequence = schema_object_node("employee", SchemaObjectKind::Sequence, "SEQ", None);
        assert_eq!(sequence.kind, "sequence");
        let reference: SchemaObjectRef = serde_json::from_value(sequence.payload).unwrap();
        assert_eq!((reference.kind, reference.schema), (SchemaObjectKind::Sequence, None));
        let trigger = schema_object_node("employee", SchemaObjectKind::Trigger, "TRG", Some("T"));
        let reference: SchemaObjectRef = serde_json::from_value(trigger.payload).unwrap();
        assert_eq!(reference.table.as_deref(), Some("T"));
        let domain = plain_node("employee", "domain", "D");
        assert_eq!(domain.payload["kind"], "domain");
        let column = catalog::ColumnInfo {
            name: "ID".into(),
            data_type: "INTEGER".into(),
            base_type: "INTEGER".into(),
            ddl_type: "INTEGER".into(),
            nullable: false,
            primary_key: true,
            identity: true,
            identity_always: false,
            generated: false,
            computed: None,
            default: None,
            comment: None,
            array: false,
            collation: None,
            identity_start: None,
            identity_step: None,
            domain: false,
            own_default: None,
            own_not_null: false,
        };
        let column = column_node("employee", "T", &column);
        let payload: SqlColumnNode = serde_json::from_value(column.payload.clone()).unwrap();
        assert!(payload.details.primary_key && payload.details.auto_increment == Some(true));
        let echoed = request(Some(&column.id), None, Some(column.payload));
        assert_eq!(level(&echoed).unwrap(), Level::Columns { database: "employee", object: "T" });
    }
}
