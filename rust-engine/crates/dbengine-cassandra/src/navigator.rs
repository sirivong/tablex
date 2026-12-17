//! `dbengine_list_nav_nodes`: keyspaces -> tables, views, types, functions -> columns.
//!
//! The level is chosen from the parent node's `payload` (the host echoes it back in
//! `NavigatorRequest.payload`; `NavigatorRequest.database` mirrors `payload.database`):
//!
//! | request                                | lists                                             |
//! |----------------------------------------|---------------------------------------------------|
//! | no `database`                          | keyspaces (the server's own are marked `system`)  |
//! | `database`                             | tables and materialized views                     |
//! | `database` + `kind`                    | the objects of one `SchemaObjectKind`             |
//! | `database` + `object`                  | the columns of that table or view                 |
//! | `database` + `columns: true`           | the columns of every table and view of the keyspace |
//!
//! `kind: materialized_view` lists the views, `type` the user-defined types, `function` the
//! functions **and the aggregates** (an aggregate node says so in its subtitle and its `identity`);
//! the other kinds have no objects here. Everything comes from `system_schema` (see `schema`), on
//! the session's own connections without waiting for the user's statement. `payload.filter` is a
//! case-insensitive substring of object names. The lists are small and sorted, so they are paged
//! by an offset cursor over them; `limit` 0 is 500, capped at 5 000.
//!
//! Indexes are not nodes of their own: the host's object kinds have none. A table's secondary
//! indexes are in `describe_object` (`indexes`, and the `CREATE INDEX` statements in its DDL).
//!
//! Payloads follow the shared SQL contract: `database` nodes `{"database"}`, table-like nodes a
//! `SqlObjectRef` (no `schema`), `column` nodes a `SqlColumnNode`, types and functions a
//! `SchemaObjectRef`. A column of the primary key is a `primary_key` and not nullable; its
//! subtitle says `partition key`, `clustering key ASC|DESC` or `static (read-only)` next to the type
//! (a static column is one cell for the whole partition: a row edit cannot write it).

use crate::errors::Area;
use crate::schema::{self, CatalogError, Column, Kind, Object};
use crate::CassConnection;
use engine_driver_kit::api::sql::{
    parse_schema_columns_cursor, schema_columns_cursor, SchemaObjectKind, SchemaObjectRef, SqlColumnNode, SqlObjectRef,
    TableColumn,
};
use engine_driver_kit::api::{NavigatorNode, NavigatorPage, NavigatorRequest};
use engine_driver_kit::BackendError;
use serde_json::{json, Value};

pub(crate) const NAVIGATOR_KINDS: [&str; 6] = ["database", "table", "materialized_view", "type", "function", "column"];

const DEFAULT_PAGE: u64 = 500;
const MAX_PAGE: u64 = 5000;

#[derive(Debug, PartialEq, Eq)]
enum Level<'a> {
    Keyspaces,
    Objects {
        keyspace: &'a str,
        filter: Option<&'a str>,
        kind: Option<SchemaObjectKind>,
    },
    Columns {
        keyspace: &'a str,
        object: &'a str,
    },
    /// The columns of every table and view of the keyspace.
    KeyspaceColumns {
        keyspace: &'a str,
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

fn failed(error: CatalogError) -> BackendError {
    error.into_backend(Area::Navigator)
}

fn level(request: &NavigatorRequest) -> Result<Level<'_>, BackendError> {
    let keyspace = request
        .database
        .as_deref()
        .filter(|database| !database.is_empty())
        .or_else(|| payload_str(request, "database"))
        .or_else(|| request.parent.as_deref().and_then(|parent| parent.strip_prefix("database:")));
    let object = payload_str(request, "object");
    Ok(match (keyspace, object) {
        (None, None) => Level::Keyspaces,
        (Some(keyspace), None) if request.payload.as_ref().and_then(|payload| payload.get("columns")) == Some(&Value::Bool(true)) => {
            Level::KeyspaceColumns { keyspace }
        }
        (Some(keyspace), None) => Level::Objects {
            keyspace,
            filter: payload_str(request, "filter"),
            kind: match payload_str(request, "kind") {
                None => None,
                Some(name) => Some(
                    SchemaObjectKind::parse(name).ok_or_else(|| bad_request(format!("unknown object kind `{name}`")))?,
                ),
            },
        },
        (Some(keyspace), Some(object)) => Level::Columns { keyspace, object },
        (None, Some(_)) => return Err(bad_request("an object parent needs its keyspace")),
    })
}

fn window_limit(limit: u64) -> u64 {
    match limit {
        0 => DEFAULT_PAGE,
        limit => limit.min(MAX_PAGE),
    }
}

/// `(offset, limit)` of the requested page.
fn window(request: &NavigatorRequest) -> Result<(u64, u64), BackendError> {
    let offset = match request.cursor.as_deref().filter(|cursor| !cursor.is_empty()) {
        None => 0,
        Some(cursor) => cursor
            .parse::<u64>()
            .map_err(|_| bad_request("invalid navigator cursor"))?,
    };
    Ok((offset, window_limit(request.limit)))
}

fn page_of<T>(items: Vec<T>, offset: u64, limit: u64) -> (Vec<T>, Option<String>) {
    let total = items.len() as u64;
    let page: Vec<T> = items
        .into_iter()
        .skip(usize::try_from(offset).unwrap_or(usize::MAX))
        .take(usize::try_from(limit).unwrap_or(usize::MAX))
        .collect();
    let end = offset + page.len() as u64;
    let next = (end < total).then(|| end.to_string());
    (page, next)
}

fn matches(name: &str, filter: Option<&str>) -> bool {
    filter.is_none_or(|filter| name.to_lowercase().contains(&filter.to_lowercase()))
}

pub(crate) fn list_nav_nodes(connection: &CassConnection, request: &NavigatorRequest) -> Result<NavigatorPage, BackendError> {
    connection.check_open(Area::Navigator)?;
    let level = level(request)?;
    let session = &connection.session;
    let area = Area::Navigator;
    match level {
        Level::KeyspaceColumns { keyspace } => {
            let after = match request.cursor.as_deref().filter(|cursor| !cursor.is_empty()) {
                None => None,
                Some(cursor) => Some(
                    parse_schema_columns_cursor(cursor).ok_or_else(|| bad_request("invalid navigator cursor"))?,
                ),
            };
            let limit = window_limit(request.limit);
            let all = connection
                .bounded(area, schema::all_columns(session, keyspace))?
                .map_err(failed)?;
            // `(table, ordinal)` of each column: its place among its table's columns, from 1.
            let mut numbered: Vec<(String, i64, Column)> = Vec::with_capacity(all.len());
            for (table, column) in all {
                let ordinal = match numbered.last() {
                    Some((last, ordinal, _)) if *last == table => ordinal + 1,
                    _ => 1,
                };
                numbered.push((table, ordinal, column));
            }
            let mut rest = numbered.into_iter().filter(|(table, ordinal, _)| match after {
                None => true,
                Some((after_table, after_ordinal)) => (table.as_str(), *ordinal) > (after_table, after_ordinal),
            });
            let mut page: Vec<(String, i64, Column)> = rest.by_ref().take(usize::try_from(limit).unwrap_or(usize::MAX)).collect();
            let next_cursor = rest
                .next()
                .and_then(|_| page.last().map(|(table, ordinal, _)| schema_columns_cursor(table, *ordinal)));
            Ok(NavigatorPage {
                nodes: page
                    .drain(..)
                    .map(|(table, _, column)| column_node(keyspace, &table, &column))
                    .collect(),
                next_cursor,
            })
        }
        Level::Keyspaces => {
            let (offset, limit) = window(request)?;
            let names = connection.bounded(area, schema::keyspaces(session))?.map_err(failed)?;
            let (page, next_cursor) = page_of(names, offset, limit);
            Ok(NavigatorPage {
                nodes: page.iter().map(|name| database_node(name)).collect(),
                next_cursor,
            })
        }
        Level::Objects { keyspace, filter, kind } => {
            let (offset, limit) = window(request)?;
            let nodes: Vec<NavigatorNode> = match kind {
                None | Some(SchemaObjectKind::MaterializedView) => {
                    let views_only = kind.is_some();
                    connection
                        .bounded(area, schema::objects(session, keyspace))?
                        .map_err(failed)?
                        .into_iter()
                        .filter(|(name, object)| matches(name, filter) && (!views_only || *object == Object::View))
                        .map(|(name, object)| {
                            object_node(
                                keyspace,
                                match object {
                                    Object::Table => "table",
                                    Object::View => "materialized_view",
                                },
                                &name,
                            )
                        })
                        .collect()
                }
                Some(SchemaObjectKind::Type) => {
                    let rows = connection
                        .bounded(area, schema::routines(session, keyspace, "types"))?
                        .map_err(failed)?;
                    let mut names: Vec<String> = rows
                        .rows
                        .iter()
                        .filter_map(|row| rows.text(row, "type_name"))
                        .filter(|name| matches(name, filter))
                        .collect();
                    names.sort();
                    names
                        .iter()
                        .map(|name| routine_node(keyspace, SchemaObjectKind::Type, name, None, None))
                        .collect()
                }
                Some(SchemaObjectKind::Function) => {
                    let functions = connection
                        .bounded(area, schema::routines(session, keyspace, "functions"))?
                        .map_err(failed)?;
                    let aggregates = connection
                        .bounded(area, schema::routines(session, keyspace, "aggregates"))?
                        .map_err(failed)?;
                    let mut routines: Vec<(String, String, bool)> = Vec::new();
                    for (rows, name_column, aggregate) in [(&functions, "function_name", false), (&aggregates, "aggregate_name", true)] {
                        for row in &rows.rows {
                            if let Some(name) = rows.text(row, name_column).filter(|name| matches(name, filter)) {
                                routines.push((name, rows.texts(row, "argument_types").join(", "), aggregate));
                            }
                        }
                    }
                    routines.sort();
                    routines
                        .iter()
                        .map(|(name, arguments, aggregate)| {
                            routine_node(
                                keyspace,
                                SchemaObjectKind::Function,
                                name,
                                Some(arguments),
                                aggregate.then_some("aggregate"),
                            )
                        })
                        .collect()
                }
                // Procedures, sequences, triggers, events, packages: Cassandra has none.
                Some(_) => Vec::new(),
            };
            let (page, next_cursor) = page_of(nodes, offset, limit);
            Ok(NavigatorPage {
                nodes: page,
                next_cursor,
            })
        }
        Level::Columns { keyspace, object } => {
            let (offset, limit) = window(request)?;
            let columns = connection
                .bounded(area, schema::columns(session, keyspace, object))?
                .map_err(failed)?;
            let (page, next_cursor) = page_of(columns, offset, limit);
            Ok(NavigatorPage {
                nodes: page.iter().map(|column| column_node(keyspace, object, column)).collect(),
                next_cursor,
            })
        }
    }
}

/// The details of one column for the contract's column payloads.
pub(crate) fn details_of(column: &Column) -> TableColumn {
    TableColumn {
        name: column.name.clone(),
        data_type: column.cql_type.clone(),
        nullable: !column.kind.is_key(),
        primary_key: column.kind.is_key(),
        is_generated: None,
        default_expression: None,
        auto_increment: None,
        comment: (column.kind == Kind::Static)
            .then(|| "static: one value for the whole partition, read-only in a row edit".to_owned()),
        attributes: None,
    }
}

fn database_node(name: &str) -> NavigatorNode {
    let system = schema::is_system(name);
    NavigatorNode {
        id: format!("database:{name}"),
        kind: "database".into(),
        label: name.into(),
        subtitle: system.then(|| "system".to_owned()),
        icon: Some("database".into()),
        has_children: true,
        payload: if system {
            json!({ "database": name, "system": true })
        } else {
            json!({ "database": name })
        },
        actions: vec!["refresh".into()],
    }
}

pub(crate) fn object_ref(keyspace: &str, object: &str) -> SqlObjectRef {
    SqlObjectRef {
        database: Some(keyspace.to_owned()),
        schema: None,
        object: object.to_owned(),
    }
}

fn payload_of(value: &impl serde::Serialize) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

fn object_node(keyspace: &str, kind: &'static str, name: &str) -> NavigatorNode {
    NavigatorNode {
        id: format!("{kind}:{keyspace}:{name}"),
        kind: kind.into(),
        label: name.into(),
        subtitle: None,
        icon: Some(kind.into()),
        has_children: true,
        payload: payload_of(&object_ref(keyspace, name)),
        actions: vec!["open_query".into(), "describe".into(), "refresh".into()],
    }
}

/// A user-defined type, function or aggregate. `identity` is `aggregate` for an aggregate.
fn routine_node(
    keyspace: &str,
    kind: SchemaObjectKind,
    name: &str,
    arguments: Option<&String>,
    identity: Option<&str>,
) -> NavigatorNode {
    let reference = SchemaObjectRef {
        database: Some(keyspace.to_owned()),
        schema: None,
        kind,
        name: name.to_owned(),
        arguments: arguments.cloned(),
        table: None,
        identity: identity.map(str::to_owned),
    };
    NavigatorNode {
        id: format!("{}:{keyspace}:{name}({})", kind.as_str(), arguments.map_or("", String::as_str)),
        kind: kind.as_str().into(),
        label: name.into(),
        subtitle: match (arguments, identity) {
            (Some(arguments), Some(identity)) => Some(format!("{identity}({arguments})")),
            (Some(arguments), None) => Some(format!("({arguments})")),
            _ => None,
        },
        icon: Some(kind.as_str().into()),
        has_children: false,
        payload: payload_of(&reference),
        actions: vec!["describe".into(), "refresh".into()],
    }
}

fn column_node(keyspace: &str, object: &str, column: &Column) -> NavigatorNode {
    let details = details_of(column);
    let payload = SqlColumnNode {
        object: object_ref(keyspace, object),
        column: column.name.clone(),
        details: details.clone(),
    };
    NavigatorNode {
        id: format!("column:{keyspace}:{object}:{}", column.name),
        kind: "column".into(),
        icon: Some("column".into()),
        label: column.name.clone(),
        subtitle: Some(match column.role() {
            Some(role) => format!("{}, {role}", column.cql_type),
            None => column.cql_type.clone(),
        }),
        has_children: false,
        payload: payload_of(&payload),
        actions: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Ty;

    fn request(parent: Option<&str>, database: Option<&str>, payload: Option<Value>) -> NavigatorRequest {
        NavigatorRequest {
            parent: parent.map(str::to_owned),
            database: database.map(str::to_owned),
            payload,
            cursor: None,
            limit: 0,
        }
    }

    fn column(name: &str, cql_type: &str, kind: Kind, ascending: bool) -> Column {
        Column {
            name: name.into(),
            cql_type: cql_type.into(),
            ty: Ty::parse(cql_type),
            kind,
            ascending,
        }
    }

    #[test]
    fn the_level_follows_the_payload() {
        assert_eq!(level(&request(None, None, None)).unwrap(), Level::Keyspaces);
        assert_eq!(
            level(&request(Some("database:shop"), None, None)).unwrap(),
            Level::Objects { keyspace: "shop", filter: None, kind: None }
        );
        assert_eq!(
            level(&request(None, None, Some(json!({"database": "shop", "filter": "ord"})))).unwrap(),
            Level::Objects { keyspace: "shop", filter: Some("ord"), kind: None }
        );
        assert_eq!(
            level(&request(None, Some("shop"), Some(json!({"kind": "function"})))).unwrap(),
            Level::Objects { keyspace: "shop", filter: None, kind: Some(SchemaObjectKind::Function) }
        );
        assert_eq!(
            level(&request(None, None, Some(json!({"database": "shop", "object": "t"})))).unwrap(),
            Level::Columns { keyspace: "shop", object: "t" }
        );
        assert_eq!(
            level(&request(None, Some("shop"), Some(json!({"columns": true})))).unwrap(),
            Level::KeyspaceColumns { keyspace: "shop" }
        );
        assert!(level(&request(None, None, Some(json!({"object": "t"})))).is_err());
        assert!(level(&request(None, Some("shop"), Some(json!({"kind": "cluster"})))).is_err());
    }

    #[test]
    fn windows_default_and_cap() {
        let mut request = request(None, None, None);
        assert_eq!(window(&request).unwrap(), (0, 500));
        request.limit = 90_000;
        request.cursor = Some("40".into());
        assert_eq!(window(&request).unwrap(), (40, 5000));
        request.cursor = Some("x".into());
        assert!(window(&request).is_err());
        let (page, next) = page_of(vec![1, 2, 3, 4, 5], 1, 2);
        assert_eq!((page, next.as_deref()), (vec![2, 3], Some("3")));
        let (page, next) = page_of(vec![1, 2, 3], 2, 2);
        assert_eq!((page, next), (vec![3], None));
    }

    #[test]
    fn the_filter_is_a_case_insensitive_substring() {
        assert!(matches("Orders_2024", Some("ders_")));
        assert!(matches("orders", None));
        assert!(!matches("orders", Some("x")));
        // `_` and `%` are plain characters.
        assert!(!matches("orders", Some("o_ders")));
    }

    #[test]
    fn system_keyspaces_are_marked() {
        let node = database_node("system_schema");
        assert_eq!(node.subtitle.as_deref(), Some("system"));
        assert_eq!(node.payload, json!({"database": "system_schema", "system": true}));
        let node = database_node("shop");
        assert!(node.subtitle.is_none());
        assert_eq!(node.payload, json!({"database": "shop"}));
        assert_eq!(node.id, "database:shop");
    }

    #[test]
    fn nodes_carry_the_contract_payloads() {
        let node = object_node("shop", "materialized_view", "by_city");
        assert_eq!(node.payload, json!({"database": "shop", "object": "by_city"}));
        assert_eq!(node.id, "materialized_view:shop:by_city");
        assert!(node.actions.contains(&"describe".to_owned()));
        let node = routine_node("shop", SchemaObjectKind::Function, "total", Some(&"int, text".to_owned()), Some("aggregate"));
        assert_eq!(node.kind, "function");
        assert_eq!(node.subtitle.as_deref(), Some("aggregate(int, text)"));
        assert_eq!(node.payload["identity"], "aggregate");
        assert_eq!(node.payload["arguments"], "int, text");
        assert_eq!(node.payload["kind"], "function");
        let node = routine_node("shop", SchemaObjectKind::Type, "address", None, None);
        assert_eq!(node.payload, json!({"database": "shop", "kind": "type", "name": "address"}));
        assert!(!node.has_children);
    }

    #[test]
    fn a_column_node_says_its_place_in_the_key() {
        let partition = column_node("shop", "orders", &column("tenant", "int", Kind::Partition, true));
        assert_eq!(partition.subtitle.as_deref(), Some("int, partition key"));
        assert_eq!(partition.payload["primary_key"], true);
        assert_eq!(partition.payload["nullable"], false);
        assert_eq!(partition.payload["database"], "shop");
        assert_eq!(partition.payload["object"], "orders");
        assert_eq!(partition.payload["column"], "tenant");
        assert!(partition.payload.get("schema").is_none());
        let clustering = column_node("shop", "orders", &column("id", "timeuuid", Kind::Clustering, false));
        assert_eq!(clustering.subtitle.as_deref(), Some("timeuuid, clustering key DESC"));
        let regular = column_node("shop", "orders", &column("note", "frozen<list<text>>", Kind::Regular, true));
        assert_eq!(regular.subtitle.as_deref(), Some("frozen<list<text>>"));
        assert_eq!(regular.payload["primary_key"], false);
        assert_eq!(regular.payload["nullable"], true);
        assert_eq!(regular.payload["data_type"], "frozen<list<text>>");
        assert!(regular.payload.get("comment").is_none());
        // A static column says it is read-only, in the node and in the details `describe_object` gives.
        let total = column("total", "decimal", Kind::Static, true);
        assert_eq!(column_node("shop", "orders", &total).subtitle.as_deref(), Some("decimal, static (read-only)"));
        assert!(details_of(&total).comment.is_some_and(|comment| comment.contains("read-only")));
        assert!(details_of(&column("note", "text", Kind::Regular, true)).comment.is_none());
    }
}
