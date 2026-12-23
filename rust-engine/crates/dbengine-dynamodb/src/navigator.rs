//! `dbengine_list_nav_nodes`: the region, its tables and their columns.
//!
//! | request                  | lists                                            |
//! |--------------------------|--------------------------------------------------|
//! | no `database`            | one `database` node: the region                  |
//! | `database`               | the tables (`ListTables`)                        |
//! | `database` + `object`    | the columns: keys, then what a sample holds      |
//!
//! There are no schemas and no views. `payload.filter` is a case-insensitive literal substring of the
//! table names. A page ends with the name of its last table, where the next one starts; `limit` 0 is
//! 500, capped at 5 000. Indexes are part of a table's properties (`describe`).

use crate::http::Area;
use crate::query::list_tables;
use crate::schema::{self, Column};
use crate::Connection;
use engine_driver_kit::api::sql::{SqlColumnNode, SqlObjectRef, TableColumn};
use engine_driver_kit::api::{NavigatorNode, NavigatorPage, NavigatorRequest};
use engine_driver_kit::BackendError;
use serde_json::{json, Value};

pub(crate) const NAVIGATOR_KINDS: [&str; 3] = ["database", "table", "column"];

const DEFAULT_PAGE: u64 = 500;
const MAX_PAGE: u64 = 5000;

fn payload_str<'a>(request: &'a NavigatorRequest, key: &str) -> Option<&'a str> {
    request.payload.as_ref()?.get(key)?.as_str().filter(|value| !value.is_empty())
}

pub(crate) fn list_nav_nodes(connection: &Connection, request: &NavigatorRequest) -> Result<NavigatorPage, BackendError> {
    connection.check_open(Area::Navigator)?;
    let region = connection.client.region();
    let database = request
        .database
        .as_deref()
        .filter(|database| !database.is_empty())
        .or_else(|| payload_str(request, "database"))
        .or_else(|| request.parent.as_deref().and_then(|parent| parent.strip_prefix("database:")));
    let object = payload_str(request, "object");
    let limit = match request.limit {
        0 => DEFAULT_PAGE,
        limit => limit.min(MAX_PAGE),
    } as usize;
    let cursor = request.cursor.as_deref().filter(|cursor| !cursor.is_empty());
    let failed = |error: crate::http::DdbError| error.into_backend(Area::Navigator);
    let empty = NavigatorPage { nodes: Vec::new(), next_cursor: None };
    match (database, object) {
        (None, None) => Ok(NavigatorPage { nodes: vec![database_node(region)], next_cursor: None }),
        (None, Some(_)) => Err(BackendError::with_code("navigator.bad_request", "an object parent needs its database")),
        (Some(_), None) => {
            // Functions, procedures, sequences ...: there are none.
            if payload_str(request, "kind").is_some() {
                return Ok(empty);
            }
            let filter = payload_str(request, "filter").map(str::to_lowercase);
            let mut names = Vec::new();
            let mut after = cursor.map(str::to_owned);
            // One name more than the page tells whether there is a next one.
            loop {
                let (page, next) = list_tables(connection, after.as_deref(), &|| false).map_err(failed)?;
                names.extend(page.into_iter().filter(|name| {
                    filter.as_deref().is_none_or(|filter| name.to_lowercase().contains(filter))
                }));
                after = next;
                if after.is_none() || names.len() > limit {
                    break;
                }
            }
            let next_cursor = (names.len() > limit).then(|| names[limit - 1].clone());
            names.truncate(limit);
            Ok(NavigatorPage { nodes: names.iter().map(|name| table_node(region, name)).collect(), next_cursor })
        }
        (Some(_), Some(object)) => {
            let table = schema::load(&connection.client, object, &|| false).map_err(failed)?;
            let sample = schema::sample(&connection.client, &table.name).unwrap_or_default();
            let columns = schema::columns(&table, &sample);
            let from = match cursor {
                None => 0,
                Some(cursor) => cursor
                    .parse::<usize>()
                    .map_err(|_| BackendError::with_code("navigator.bad_request", "invalid navigator cursor"))?,
            };
            let end = from.saturating_add(limit);
            Ok(NavigatorPage {
                next_cursor: (end < columns.len()).then(|| end.to_string()),
                nodes: columns.iter().skip(from).take(limit).map(|column| column_node(region, object, column)).collect(),
            })
        }
    }
}

fn database_node(region: &str) -> NavigatorNode {
    NavigatorNode {
        id: format!("database:{region}"),
        kind: "database".into(),
        label: region.into(),
        subtitle: None,
        icon: Some("database".into()),
        has_children: true,
        payload: json!({ "database": region }),
        actions: vec!["refresh".into()],
    }
}

fn object_ref(region: &str, table: &str) -> SqlObjectRef {
    SqlObjectRef { database: Some(region.to_owned()), schema: None, object: table.to_owned() }
}

fn table_node(region: &str, table: &str) -> NavigatorNode {
    NavigatorNode {
        id: format!("table:{region}:{table}"),
        kind: "table".into(),
        label: table.into(),
        subtitle: None,
        icon: Some("table".into()),
        has_children: true,
        payload: serde_json::to_value(object_ref(region, table)).unwrap_or(Value::Null),
        actions: vec!["refresh".into(), "describe".into()],
    }
}

fn column_node(region: &str, table: &str, column: &Column) -> NavigatorNode {
    let node = SqlColumnNode {
        object: object_ref(region, table),
        column: column.name.clone(),
        details: TableColumn {
            name: column.name.clone(),
            data_type: column.label.to_owned(),
            nullable: !column.key,
            primary_key: column.key,
            is_generated: Some(false),
            auto_increment: Some(false),
            ..TableColumn::default()
        },
    };
    let subtitle = match &column.role {
        Some(role) => format!("{}, {role}", column.label),
        None => column.label.to_owned(),
    };
    NavigatorNode {
        id: format!("column:{region}:{table}:{}", column.name),
        kind: "column".into(),
        label: column.name.clone(),
        subtitle: Some(subtitle),
        icon: Some("column".into()),
        has_children: false,
        payload: serde_json::to_value(node).unwrap_or(Value::Null),
        actions: Vec::new(),
    }
}
