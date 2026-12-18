//! `dbengine_list_nav_nodes`: the cluster, its tables and their columns.
//!
//! The level is chosen from the parent node's `payload` (the host echoes it back in
//! `NavigatorRequest.payload`; `NavigatorRequest.database` mirrors `payload.database`):
//!
//! | request                      | lists                                               |
//! |------------------------------|-----------------------------------------------------|
//! | no `database`                | one `database` node: the cluster                    |
//! | `database`                   | indices, data streams (tables) and aliases (views)  |
//! | `database` + `object`        | the columns of that object (see `mapping`)          |
//!
//! A cluster has no schemas: `supports_schemas` is false and `database` is the cluster's name
//! (`GET /` `cluster_name`; every name is accepted when a query or a request says one). The
//! tables come from one `GET _resolve/index/*` on the catalog pool, which never waits behind a
//! running user query. Closed indices are left out (they cannot be read), and so are the
//! backing indices of a data stream (the stream is listed instead). Names that start with `.`
//! (`.kibana`, `.security-7`: system and hidden indices) are left out too unless
//! `payload.system == true`, the connection's `system_indices=true`, or the filter starts with
//! `.`. `payload.filter` is a case-insensitive literal substring of the names. Pages are cut from
//! the sorted list by an offset cursor; `limit` 0 is 500, capped at 5 000.
//!
//! Payloads follow the shared SQL contract: `database` nodes `{"database"}`, table-like nodes a
//! `SqlObjectRef`, `column` nodes a `SqlColumnNode`. There are no other kinds of schema object:
//! a `kind` request is an empty page.

use crate::http::{Area, HttpError};
use crate::mapping::{self, Field};
use crate::EsConnection;
use engine_driver_kit::api::sql::{SqlColumnNode, SqlObjectRef};
use engine_driver_kit::api::{NavigatorNode, NavigatorPage, NavigatorRequest};
use engine_driver_kit::BackendError;
use serde_json::{json, Value};

pub(crate) const NAVIGATOR_KINDS: [&str; 4] = ["database", "table", "view", "column"];

const DEFAULT_PAGE: u64 = 500;
const MAX_PAGE: u64 = 5000;

fn payload_str<'a>(request: &'a NavigatorRequest, key: &str) -> Option<&'a str> {
    request
        .payload
        .as_ref()?
        .get(key)?
        .as_str()
        .filter(|value| !value.is_empty())
}

fn payload_flag(request: &NavigatorRequest, key: &str) -> bool {
    request
        .payload
        .as_ref()
        .and_then(|payload| payload.get(key))
        .and_then(Value::as_bool)
        == Some(true)
}

fn bad_request(message: impl Into<String>) -> BackendError {
    BackendError::with_code("navigator.bad_request", message)
}

fn failed(error: HttpError) -> BackendError {
    error.into_backend(Area::Navigator, false)
}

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
    let end = offset + page.len();
    ((page), (end < total).then(|| end.to_string()))
}

pub(crate) fn list_nav_nodes(
    connection: &EsConnection,
    request: &NavigatorRequest,
) -> Result<NavigatorPage, BackendError> {
    connection.check_open(Area::Navigator)?;
    let client = &connection.client;
    let cluster = client.info.cluster_name.as_str();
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
    let (offset, limit) = window(request)?;
    match (database, object) {
        (None, None) => Ok(NavigatorPage {
            nodes: vec![database_node(cluster)],
            next_cursor: None,
        }),
        (None, Some(_)) => Err(bad_request("an object parent needs its database")),
        (Some(_), None) => {
            // Functions, procedures, sequences ...: this server has none of them.
            if payload_str(request, "kind").is_some() {
                return Ok(NavigatorPage {
                    nodes: Vec::new(),
                    next_cursor: None,
                });
            }
            let filter = payload_str(request, "filter");
            let system = client.system_indices
                || payload_flag(request, "system")
                || filter.is_some_and(|filter| filter.starts_with('.'));
            let mut entries = objects(connection, system).map_err(failed)?;
            if let Some(filter) = filter {
                let filter = filter.to_lowercase();
                entries.retain(|entry| entry.name.to_lowercase().contains(&filter));
            }
            let (page, next_cursor) = page_of(entries, offset, limit);
            Ok(NavigatorPage {
                nodes: page.iter().map(|entry| object_node(cluster, entry)).collect(),
                next_cursor,
            })
        }
        (Some(_), Some(object)) => {
            let fields = mapping::load(client, object)
                .map_err(failed)?
                .ok_or_else(|| bad_request(format!("`{object}` does not exist")))?;
            let (page, next_cursor) = page_of(fields, offset, limit);
            Ok(NavigatorPage {
                nodes: page.iter().map(|field| column_node(cluster, object, field)).collect(),
                next_cursor,
            })
        }
    }
}

/// What a listed object is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ObjectKind {
    Index,
    DataStream,
    Alias,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub name: String,
    pub kind: ObjectKind,
}

/// The tables and aliases of the cluster, sorted by name (see the module docs).
fn objects(connection: &EsConnection, system: bool) -> Result<Vec<Entry>, HttpError> {
    let expand = if system { "open,hidden" } else { "open" };
    let reply = connection.client.meta(
        "GET",
        &format!("/_resolve/index/*?expand_wildcards={expand}"),
        None,
    )?;
    Ok(entries_of(&reply, system))
}

pub(crate) fn entries_of(reply: &Value, system: bool) -> Vec<Entry> {
    let mut entries = Vec::new();
    let names = |key: &str| -> Vec<&Value> {
        reply
            .get(key)
            .and_then(Value::as_array)
            .map(|list| list.iter().collect())
            .unwrap_or_default()
    };
    let shown = |name: &str| system || !name.starts_with('.');
    for index in names("indices") {
        let Some(name) = index.get("name").and_then(Value::as_str) else {
            continue;
        };
        let open = index
            .get("attributes")
            .and_then(Value::as_array)
            .is_some_and(|attributes| attributes.iter().any(|a| a.as_str() == Some("open")));
        // A backing index is reached through its data stream.
        if open && index.get("data_stream").is_none() && shown(name) {
            entries.push(Entry { name: name.to_owned(), kind: ObjectKind::Index });
        }
    }
    for (key, kind) in [("data_streams", ObjectKind::DataStream), ("aliases", ObjectKind::Alias)] {
        for item in names(key) {
            if let Some(name) = item.get("name").and_then(Value::as_str).filter(|name| shown(name)) {
                entries.push(Entry { name: name.to_owned(), kind });
            }
        }
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    entries.dedup_by(|a, b| a.name == b.name);
    entries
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

fn object_ref(cluster: &str, object: &str) -> SqlObjectRef {
    SqlObjectRef {
        database: Some(cluster.to_owned()),
        schema: None,
        object: object.to_owned(),
    }
}

fn object_node(cluster: &str, entry: &Entry) -> NavigatorNode {
    let (kind, subtitle) = match entry.kind {
        ObjectKind::Index => ("table", None),
        ObjectKind::DataStream => ("table", Some("data stream")),
        ObjectKind::Alias => ("view", Some("alias")),
    };
    NavigatorNode {
        id: format!("{kind}:{cluster}:{}", entry.name),
        kind: kind.into(),
        label: entry.name.clone(),
        subtitle: subtitle.map(str::to_owned),
        icon: Some(kind.into()),
        has_children: true,
        payload: serde_json::to_value(object_ref(cluster, &entry.name)).unwrap_or(Value::Null),
        actions: vec!["refresh".into(), "describe".into()],
    }
}

fn column_node(cluster: &str, object: &str, field: &Field) -> NavigatorNode {
    let node = SqlColumnNode {
        object: object_ref(cluster, object),
        column: field.name.clone(),
        details: field.column(),
    };
    NavigatorNode {
        id: format!("column:{cluster}:{object}:{}", field.name),
        kind: "column".into(),
        label: field.name.clone(),
        subtitle: Some(field.ty.clone()),
        icon: Some("column".into()),
        has_children: false,
        payload: serde_json::to_value(node).unwrap_or(Value::Null),
        actions: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(entries: &[Entry]) -> Vec<(&str, ObjectKind)> {
        entries.iter().map(|entry| (entry.name.as_str(), entry.kind)).collect()
    }

    #[test]
    fn tables_are_indices_data_streams_and_aliases_without_the_hidden_ones() {
        let reply = json!({
            "indices": [
                {"name": ".ds-logs-000001", "attributes": ["hidden", "open"], "data_stream": "logs"},
                {"name": ".security-7", "attributes": ["hidden", "open", "system"]},
                {"name": "shut", "attributes": ["closed"]},
                {"name": "orders", "aliases": ["recent"], "attributes": ["open"]},
                {"name": "a", "attributes": ["open"]}
            ],
            "aliases": [{"name": "recent", "indices": ["orders"]}, {"name": ".security", "indices": [".security-7"]}],
            "data_streams": [{"name": "logs", "backing_indices": [".ds-logs-000001"]}]
        });
        assert_eq!(
            names(&entries_of(&reply, false)),
            [
                ("a", ObjectKind::Index),
                ("logs", ObjectKind::DataStream),
                ("orders", ObjectKind::Index),
                ("recent", ObjectKind::Alias)
            ]
        );
        let all = entries_of(&reply, true);
        assert!(all.iter().any(|entry| entry.name == ".security-7") && all.iter().any(|entry| entry.name == ".security"));
        // A backing index and a closed index are never listed.
        assert!(!all.iter().any(|entry| entry.name == ".ds-logs-000001" || entry.name == "shut"));
        assert!(entries_of(&json!({}), false).is_empty());
    }

    #[test]
    fn nodes_follow_the_sql_contract() {
        let table = object_node("c1", &Entry { name: "orders".into(), kind: ObjectKind::Index });
        assert_eq!((table.kind.as_str(), table.label.as_str()), ("table", "orders"));
        assert_eq!(table.payload, json!({"database": "c1", "object": "orders"}));
        assert!(table.actions.contains(&"describe".to_owned()) && table.has_children);
        let alias = object_node("c1", &Entry { name: "recent".into(), kind: ObjectKind::Alias });
        assert_eq!((alias.kind.as_str(), alias.subtitle.as_deref()), ("view", Some("alias")));
        let stream = object_node("c1", &Entry { name: "logs".into(), kind: ObjectKind::DataStream });
        assert_eq!((stream.kind.as_str(), stream.subtitle.as_deref()), ("table", Some("data stream")));
        let field = Field { name: "name.keyword".into(), ty: "keyword".into(), multi: true };
        let column = column_node("c1", "orders", &field);
        let parsed: SqlColumnNode = serde_json::from_value(column.payload).unwrap();
        assert_eq!((parsed.object.object.as_str(), parsed.column.as_str(), parsed.details.is_generated), ("orders", "name.keyword", Some(true)));
    }

    #[test]
    fn pages_come_from_an_offset_cursor() {
        let (page, next) = page_of((0..10).collect(), 0, 4);
        assert_eq!((page.len(), next.as_deref()), (4, Some("4")));
        let (page, next) = page_of((0..10).collect(), 8, 4);
        assert_eq!((page, next), (vec![8, 9], None));
        let request = |cursor: Option<&str>, limit: u64| NavigatorRequest {
            parent: None,
            database: None,
            payload: None,
            cursor: cursor.map(str::to_owned),
            limit,
        };
        assert_eq!(window(&request(None, 0)).unwrap(), (0, 500));
        assert_eq!(window(&request(Some("7"), 99_999)).unwrap(), (7, 5000));
        assert!(window(&request(Some("x"), 1)).is_err());
    }
}
