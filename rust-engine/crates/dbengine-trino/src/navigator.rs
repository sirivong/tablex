//! `dbengine_list_nav_nodes`: catalogs -> schemas -> objects -> columns.
//!
//! The level is chosen from the parent node's `payload` (the host echoes it back in
//! `NavigatorRequest.payload`; `NavigatorRequest.database` mirrors `payload.database`):
//!
//! | request                                  | lists                                  |
//! |------------------------------------------|----------------------------------------|
//! | no `database`                            | catalogs (`SHOW CATALOGS`, `system` too) |
//! | `database`                               | schemas of the catalog                 |
//! | `database` + `schema`                    | tables, views and materialized views   |
//! | `database` + `schema` + `kind`           | the objects of one `SchemaObjectKind`  |
//! | `database` + `schema` + `object`         | columns of that object                 |
//! | `database` + `schema` + `columns: true`  | the columns of every table and view of the schema |
//!
//! Everything comes from the catalog's own `information_schema` (and
//! `system.metadata.materialized_views`), on the catalog pool and in no session: a listing never
//! waits behind a running user statement and never sees a user's `USE`. `columns: true`
//! (capability `metadata.schema_columns`) is one `information_schema.columns` statement per page,
//! keyset-paged by `engine_driver_api::sql::schema_columns_cursor` (table name, then
//! `ordinal_position`), with the details the per-table request gives.
//!
//! A table's kind is `view` for `information_schema.tables.table_type = 'VIEW'`,
//! `materialized_view` for a name `system.metadata.materialized_views` lists, else `table`.
//! `kind: materialized_view` lists only those; every other kind (functions, procedures ...) is an
//! empty page. `payload.filter` is a case-insensitive literal substring of object names
//! (`strpos`, so `_` and `%` are not wildcards). Catalogs and schemas are paged by offset over
//! their small sorted list; objects by `OFFSET`/`LIMIT` in the statement; `limit` 0 is 500, capped
//! at 5 000.
//!
//! Payloads follow the shared SQL contract: `database` nodes `{"database"}`, `schema` nodes
//! `{"database","schema"}`, table-like nodes a `SqlObjectRef`, `column` nodes a `SqlColumnNode`.
//! Trino reports no keys, so no column is a `primary_key`.

use crate::http::{Area, HttpError};
use crate::sql::{push_ident, string_literal};
use crate::TrConnection;
use engine_driver_kit::api::sql::{
    parse_schema_columns_cursor, schema_columns_cursor, SchemaObjectKind, SqlColumnNode,
    SqlObjectRef, TableColumn,
};
use engine_driver_kit::api::{NavigatorNode, NavigatorPage, NavigatorRequest};
use engine_driver_kit::BackendError;
use serde_json::{json, Value};
use std::collections::HashSet;

pub(crate) const NAVIGATOR_KINDS: [&str; 6] = [
    "database",
    "schema",
    "table",
    "view",
    "materialized_view",
    "column",
];

const DEFAULT_PAGE: u64 = 500;
const MAX_PAGE: u64 = 5000;

#[derive(Debug, PartialEq, Eq)]
enum Level<'a> {
    Catalogs,
    Schemas {
        catalog: &'a str,
    },
    Objects {
        catalog: &'a str,
        schema: &'a str,
        filter: Option<&'a str>,
        kind: Option<SchemaObjectKind>,
    },
    Columns {
        catalog: &'a str,
        schema: &'a str,
        object: &'a str,
    },
    /// The columns of every table and view of the schema.
    SchemaColumns {
        catalog: &'a str,
        schema: &'a str,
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

fn failed(error: HttpError) -> BackendError {
    error.into_backend(Area::Navigator, false)
}

fn level(request: &NavigatorRequest) -> Result<Level<'_>, BackendError> {
    let catalog = request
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
    let schema = payload_str(request, "schema");
    let object = payload_str(request, "object");
    Ok(match (catalog, schema, object) {
        (None, None, None) => Level::Catalogs,
        (Some(catalog), None, _) => Level::Schemas { catalog },
        (Some(catalog), Some(schema), None)
            if request.payload.as_ref().and_then(|payload| payload.get("columns")) == Some(&Value::Bool(true)) =>
        {
            Level::SchemaColumns { catalog, schema }
        }
        (Some(catalog), Some(schema), None) => Level::Objects {
            catalog,
            schema,
            filter: payload_str(request, "filter"),
            kind: match payload_str(request, "kind") {
                None => None,
                Some(name) => Some(
                    SchemaObjectKind::parse(name)
                        .ok_or_else(|| bad_request(format!("unknown object kind `{name}`")))?,
                ),
            },
        },
        (Some(catalog), Some(schema), Some(object)) => Level::Columns {
            catalog,
            schema,
            object,
        },
        _ => return Err(bad_request("a schema or object parent needs its catalog")),
    })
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

fn window_limit(limit: u64) -> u64 {
    match limit {
        0 => DEFAULT_PAGE,
        limit => limit.min(MAX_PAGE),
    }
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

fn text(row: &[Value], index: usize) -> String {
    row.get(index)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn quoted(name: &str) -> String {
    let mut out = String::new();
    push_ident(&mut out, name);
    out
}

pub(crate) fn list_nav_nodes(
    connection: &TrConnection,
    request: &NavigatorRequest,
) -> Result<NavigatorPage, BackendError> {
    connection.check_open(Area::Navigator)?;
    let level = level(request)?;
    // The schema-columns cursor is a keyset, not an offset: that level reads its own.
    if let Level::SchemaColumns { catalog, schema } = level {
        let limit = window_limit(request.limit);
        return schema_columns_page(connection, request, catalog, schema, limit);
    }
    let (offset, limit) = window(request)?;
    let client = &connection.client;
    match level {
        Level::Catalogs => {
            let mut names: Vec<String> = client
                .rows("SHOW CATALOGS", None, None)
                .map_err(failed)?
                .iter()
                .map(|row| text(row, 0))
                .collect();
            names.sort();
            let (page, next_cursor) = page_of(names, offset, limit);
            Ok(NavigatorPage {
                nodes: page.iter().map(|name| database_node(name)).collect(),
                next_cursor,
            })
        }
        Level::Schemas { catalog } => {
            let sql = format!(
                "SELECT schema_name FROM {}.information_schema.schemata ORDER BY schema_name",
                quoted(catalog)
            );
            let names: Vec<String> = client
                .rows(&sql, Some(catalog), None)
                .map_err(failed)?
                .iter()
                .map(|row| text(row, 0))
                .collect();
            let (page, next_cursor) = page_of(names, offset, limit);
            Ok(NavigatorPage {
                nodes: page.iter().map(|schema| schema_node(catalog, schema)).collect(),
                next_cursor,
            })
        }
        Level::Objects {
            catalog,
            schema,
            filter,
            kind,
        } => objects(connection, catalog, schema, filter, kind, offset, limit),
        Level::Columns {
            catalog,
            schema,
            object,
        } => {
            let sql = format!(
                "SELECT column_name, data_type, is_nullable, column_default, comment \
                 FROM {}.information_schema.columns \
                 WHERE table_schema = {} AND table_name = {} ORDER BY ordinal_position",
                quoted(catalog),
                string_literal(schema),
                string_literal(object)
            );
            let columns: Vec<TableColumn> = client
                .rows(&sql, Some(catalog), None)
                .map_err(failed)?
                .iter()
                .map(|row| column_of(row))
                .collect();
            let (page, next_cursor) = page_of(columns, offset, limit);
            Ok(NavigatorPage {
                nodes: page
                    .into_iter()
                    .map(|column| column_node(catalog, schema, object, column))
                    .collect(),
                next_cursor,
            })
        }
        Level::SchemaColumns { .. } => Err(bad_request("schema columns are answered before the page window")),
    }
}

/// The details of one row of `information_schema.columns`: name, type, nullability, default, comment.
pub(crate) fn column_of(row: &[Value]) -> TableColumn {
    let optional = |index: usize| {
        row.get(index)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    TableColumn {
        name: text(row, 0),
        data_type: text(row, 1),
        nullable: !text(row, 2).eq_ignore_ascii_case("NO"),
        primary_key: false,
        is_generated: None,
        default_expression: optional(3),
        auto_increment: None,
        comment: optional(4),
        attributes: None,
    }
}

/// One page of the schema's columns; one extra row tells whether another page exists.
fn schema_columns_page(
    connection: &TrConnection,
    request: &NavigatorRequest,
    catalog: &str,
    schema: &str,
    limit: u64,
) -> Result<NavigatorPage, BackendError> {
    let after = match request.cursor.as_deref().filter(|cursor| !cursor.is_empty()) {
        None => None,
        Some(cursor) => Some(
            parse_schema_columns_cursor(cursor).ok_or_else(|| bad_request("invalid navigator cursor"))?,
        ),
    };
    let sql = schema_columns_sql(catalog, schema, after, limit);
    let mut rows = connection
        .client
        .rows(&sql, Some(catalog), None)
        .map_err(failed)?;
    let next_cursor = (rows.len() as u64 > limit).then(|| {
        rows.truncate(limit as usize);
        rows.last()
            .map(|row| schema_columns_cursor(&text(row, 5), ordinal(row.get(6))))
    });
    Ok(NavigatorPage {
        nodes: rows
            .iter()
            .map(|row| column_node(catalog, schema, &text(row, 5), column_of(row)))
            .collect(),
        next_cursor: next_cursor.flatten(),
    })
}

fn ordinal(value: Option<&Value>) -> i64 {
    match value {
        Some(Value::Number(number)) => number.as_i64().unwrap_or_default(),
        Some(Value::String(text)) => text.parse().unwrap_or_default(),
        _ => 0,
    }
}

/// The statement for one page of the schema's columns: `limit + 1` rows after the column `after`
/// names (a table and an ordinal position). Cells: the five of the per-table query, then the
/// table and the ordinal position.
fn schema_columns_sql(catalog: &str, schema: &str, after: Option<(&str, i64)>, limit: u64) -> String {
    let mut sql = format!(
        "SELECT column_name, data_type, is_nullable, column_default, comment, table_name, ordinal_position \
         FROM {}.information_schema.columns WHERE table_schema = {}",
        quoted(catalog),
        string_literal(schema)
    );
    if let Some((table, position)) = after {
        let table = string_literal(table);
        sql.push_str(&format!(
            " AND (table_name > {table} OR (table_name = {table} AND ordinal_position > {position}))"
        ));
    }
    sql.push_str(&format!(
        " ORDER BY table_name, ordinal_position LIMIT {}",
        limit.saturating_add(1)
    ));
    sql
}

/// The statement listing the objects of a schema for one page, with the lookahead row.
fn objects_sql(
    catalog: &str,
    schema: &str,
    filter: Option<&str>,
    materialized: bool,
    offset: u64,
    limit: u64,
) -> String {
    let filter = |column: &str| {
        filter
            .map(|filter| format!(" AND strpos(lower({column}), lower({})) > 0", string_literal(filter)))
            .unwrap_or_default()
    };
    let mut sql = if materialized {
        format!(
            "SELECT name, 'MATERIALIZED VIEW' FROM system.metadata.materialized_views \
             WHERE catalog_name = {} AND schema_name = {}{} ORDER BY name",
            string_literal(catalog),
            string_literal(schema),
            filter("name")
        )
    } else {
        format!(
            "SELECT table_name, table_type FROM {}.information_schema.tables \
             WHERE table_schema = {}{} ORDER BY table_name",
            quoted(catalog),
            string_literal(schema),
            filter("table_name")
        )
    };
    if offset > 0 {
        sql.push_str(&format!(" OFFSET {offset} ROWS"));
    }
    sql.push_str(&format!(" LIMIT {}", limit.saturating_add(1)));
    sql
}

fn objects(
    connection: &TrConnection,
    catalog: &str,
    schema: &str,
    filter: Option<&str>,
    kind: Option<SchemaObjectKind>,
    offset: u64,
    limit: u64,
) -> Result<NavigatorPage, BackendError> {
    let client = &connection.client;
    let materialized = match kind {
        None => false,
        Some(SchemaObjectKind::MaterializedView) => true,
        // Functions, procedures, sequences, triggers ...: this server has no listing for them.
        Some(_) => {
            return Ok(NavigatorPage {
                nodes: Vec::new(),
                next_cursor: None,
            })
        }
    };
    let sql = objects_sql(catalog, schema, filter, materialized, offset, limit);
    let mut rows = client
        .rows(&sql, Some(catalog), None)
        .map_err(failed)?;
    let next_cursor = (rows.len() as u64 > limit).then(|| (offset + limit).to_string());
    rows.truncate(limit as usize);
    // A materialized view is also a table to `information_schema`: the page's names are checked
    // against the materialized views of the schema (a connector without them has none).
    let views: HashSet<String> = if materialized || rows.is_empty() {
        HashSet::new()
    } else {
        let sql = format!(
            "SELECT name FROM system.metadata.materialized_views WHERE catalog_name = {} AND schema_name = {}",
            string_literal(catalog),
            string_literal(schema)
        );
        client
            .rows(&sql, Some(catalog), None)
            .map(|rows| rows.iter().map(|row| text(row, 0)).collect())
            .unwrap_or_default()
    };
    let nodes = rows
        .iter()
        .map(|row| {
            let name = text(row, 0);
            let kind = if materialized || views.contains(&name) {
                "materialized_view"
            } else if text(row, 1).eq_ignore_ascii_case("VIEW") {
                "view"
            } else {
                "table"
            };
            object_node(catalog, schema, kind, &name)
        })
        .collect();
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

fn schema_node(catalog: &str, schema: &str) -> NavigatorNode {
    NavigatorNode {
        id: format!("schema:{catalog}:{schema}"),
        kind: "schema".into(),
        label: schema.into(),
        subtitle: None,
        icon: Some("schema".into()),
        has_children: true,
        payload: json!({ "database": catalog, "schema": schema }),
        actions: vec!["refresh".into()],
    }
}

pub(crate) fn object_ref(catalog: &str, schema: &str, object: &str) -> SqlObjectRef {
    SqlObjectRef {
        database: Some(catalog.to_owned()),
        schema: Some(schema.to_owned()),
        object: object.to_owned(),
    }
}

fn payload_of(value: &impl serde::Serialize) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

fn object_node(catalog: &str, schema: &str, kind: &'static str, name: &str) -> NavigatorNode {
    NavigatorNode {
        id: format!("{kind}:{catalog}:{schema}:{name}"),
        kind: kind.into(),
        label: name.into(),
        subtitle: None,
        icon: Some(kind.into()),
        has_children: true,
        payload: payload_of(&object_ref(catalog, schema, name)),
        actions: vec!["open_query".into(), "describe".into(), "refresh".into()],
    }
}

fn column_node(catalog: &str, schema: &str, object: &str, details: TableColumn) -> NavigatorNode {
    let payload = SqlColumnNode {
        object: object_ref(catalog, schema, object),
        column: details.name.clone(),
        details: details.clone(),
    };
    NavigatorNode {
        id: format!("column:{catalog}:{schema}:{object}:{}", details.name),
        kind: "column".into(),
        icon: Some("column".into()),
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
            parent: parent.map(str::to_owned),
            database: database.map(str::to_owned),
            payload,
            cursor: None,
            limit: 0,
        }
    }

    #[test]
    fn the_level_follows_the_payload() {
        assert_eq!(level(&request(None, None, None)).unwrap(), Level::Catalogs);
        assert_eq!(
            level(&request(Some("database:hive"), None, None)).unwrap(),
            Level::Schemas { catalog: "hive" }
        );
        assert_eq!(
            level(&request(None, Some("hive"), Some(json!({"database": "hive"})))).unwrap(),
            Level::Schemas { catalog: "hive" }
        );
        assert_eq!(
            level(&request(None, None, Some(json!({"database": "hive", "schema": "web", "filter": "ord"})))).unwrap(),
            Level::Objects { catalog: "hive", schema: "web", filter: Some("ord"), kind: None }
        );
        assert_eq!(
            level(&request(None, None, Some(json!({"database": "hive", "schema": "web", "kind": "materialized_view"})))).unwrap(),
            Level::Objects { catalog: "hive", schema: "web", filter: None, kind: Some(SchemaObjectKind::MaterializedView) }
        );
        assert_eq!(
            level(&request(None, None, Some(json!({"database": "hive", "schema": "web", "object": "t"})))).unwrap(),
            Level::Columns { catalog: "hive", schema: "web", object: "t" }
        );
        assert_eq!(
            level(&request(None, Some("hive"), Some(json!({"schema": "web", "columns": true})))).unwrap(),
            Level::SchemaColumns { catalog: "hive", schema: "web" }
        );
        assert!(level(&request(None, None, Some(json!({"schema": "web"})))).is_err());
        assert!(level(&request(None, Some("hive"), Some(json!({"schema": "web", "kind": "cluster"})))).is_err());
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
    fn statements_name_the_catalog_and_quote_every_name() {
        let sql = objects_sql("my\"cat", "it's", Some("a'b"), false, 20, 10);
        assert_eq!(
            sql,
            "SELECT table_name, table_type FROM \"my\"\"cat\".information_schema.tables \
             WHERE table_schema = 'it''s' AND strpos(lower(table_name), lower('a''b')) > 0 \
             ORDER BY table_name OFFSET 20 ROWS LIMIT 11"
        );
        let sql = objects_sql("c", "s", None, true, 0, 5);
        assert_eq!(
            sql,
            "SELECT name, 'MATERIALIZED VIEW' FROM system.metadata.materialized_views \
             WHERE catalog_name = 'c' AND schema_name = 's' ORDER BY name LIMIT 6"
        );
        let sql = schema_columns_sql("c", "s", Some(("o'rders", 3)), 100);
        assert!(sql.contains("table_name > 'o''rders' OR (table_name = 'o''rders' AND ordinal_position > 3)"), "{sql}");
        assert!(sql.ends_with("ORDER BY table_name, ordinal_position LIMIT 101"), "{sql}");
    }

    #[test]
    fn a_column_row_becomes_its_details() {
        let column = column_of(&[json!("price"), json!("decimal(10,2)"), json!("NO"), json!("0.00"), json!("unit price")]);
        assert_eq!(column.name, "price");
        assert_eq!(column.data_type, "decimal(10,2)");
        assert!(!column.nullable && !column.primary_key);
        assert_eq!(column.default_expression.as_deref(), Some("0.00"));
        assert_eq!(column.comment.as_deref(), Some("unit price"));
        let bare = column_of(&[json!("a"), json!("integer"), json!("YES"), Value::Null, Value::Null]);
        assert!(bare.nullable && bare.default_expression.is_none() && bare.comment.is_none());
    }

    #[test]
    fn nodes_carry_the_contract_payloads() {
        let node = object_node("hive", "web", "view", "v");
        assert_eq!(node.payload, json!({"database": "hive", "schema": "web", "object": "v"}));
        assert_eq!(node.id, "view:hive:web:v");
        let node = schema_node("hive", "web");
        assert_eq!(node.payload, json!({"database": "hive", "schema": "web"}));
        let node = column_node("hive", "web", "t", column_of(&[json!("a"), json!("integer"), json!("YES"), Value::Null, Value::Null]));
        assert_eq!(node.payload["object"], "t");
        assert_eq!(node.payload["schema"], "web");
        assert_eq!(node.payload["column"], "a");
        assert_eq!(node.subtitle.as_deref(), Some("integer"));
    }
}
