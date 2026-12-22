//! `dbengine_list_nav_nodes`: the cluster, its three schemas and their tables.
//!
//! The level is chosen from the request's `payload` (the host echoes the parent node's payload):
//!
//! | request                           | lists                                              |
//! |-----------------------------------|----------------------------------------------------|
//! | no `database`                     | one `database` node: the cluster                   |
//! | `database`                        | the schemas `topics`, `groups` and `brokers`       |
//! | `database` + `schema`             | the topics, the consumer groups or the brokers     |
//! | `database` + `schema` + `object`  | the columns of what the tab of that object shows   |
//!
//! Internal topics (`__consumer_offsets`, `__transaction_state`) are left out unless the
//! connection says `show_internal=true`, the request `payload.system == true`, or the filter starts
//! with `__`. `payload.filter` is a case-insensitive literal substring of the names. Pages are cut
//! from the sorted list by an offset cursor; `limit` 0 is 500, capped at 5 000. Other schema
//! objects (`payload.kind`): none.

use crate::exec::topic_listing;
use crate::wire::Control;
use crate::KafkaConnection;
use engine_driver_kit::api::sql::{SqlColumnNode, SqlObjectRef, TableColumn};
use engine_driver_kit::api::{NavigatorNode, NavigatorPage, NavigatorRequest};
use engine_driver_kit::BackendError;
use serde_json::{json, Value};

pub(crate) const NAVIGATOR_KINDS: [&str; 4] = ["database", "schema", "table", "column"];

pub(crate) const TOPICS: &str = "topics";
pub(crate) const GROUPS: &str = "groups";
pub(crate) const BROKERS: &str = "brokers";

const DEFAULT_PAGE: u64 = 500;
const MAX_PAGE: u64 = 5000;

fn payload_str<'a>(request: &'a NavigatorRequest, key: &str) -> Option<&'a str> {
    request.payload.as_ref()?.get(key)?.as_str().filter(|value| !value.is_empty())
}

fn bad_request(message: impl Into<String>) -> BackendError {
    BackendError::with_code("navigator.bad_request", message)
}

fn window(request: &NavigatorRequest) -> Result<(usize, usize), BackendError> {
    let offset = match request.cursor.as_deref().filter(|cursor| !cursor.is_empty()) {
        None => 0,
        Some(cursor) => cursor.parse::<usize>().map_err(|_| bad_request("invalid navigator cursor"))?,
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
    (page, (end < total).then(|| end.to_string()))
}

pub(crate) fn list_nav_nodes(connection: &KafkaConnection, request: &NavigatorRequest) -> Result<NavigatorPage, BackendError> {
    connection.check_open("navigator.not_connected")?;
    let database = request
        .database
        .as_deref()
        .filter(|database| !database.is_empty())
        .or_else(|| payload_str(request, "database"))
        .or_else(|| request.parent.as_deref().and_then(|parent| parent.strip_prefix("database:")));
    let schema = payload_str(request, "schema").or_else(|| {
        request
            .parent
            .as_deref()
            .and_then(|parent| parent.strip_prefix("schema:"))
            .and_then(|rest| rest.rsplit(':').next())
    });
    let object = payload_str(request, "object");
    let (offset, limit) = window(request)?;
    let never = || false;
    let control = Control { cancelled: &never, timeout: connection.request_timeout };
    let empty = || NavigatorPage { nodes: Vec::new(), next_cursor: None };
    let Some(database) = database else {
        if object.is_some() {
            return Err(bad_request("an object parent needs its database"));
        }
        // The one database is the cluster, called `cluster`: its id (a base64 text nobody can read) is the node's subtitle.
        let _gate = connection.lock("navigator.busy", "navigator.not_connected")?;
        let mut cluster = connection.cluster("navigator.not_connected")?;
        let id = cluster_id(&mut cluster, &control)?;
        return Ok(NavigatorPage { nodes: vec![database_node(CLUSTER, id)], next_cursor: None });
    };
    let Some(schema) = schema else {
        let nodes = [(TOPICS, "topics"), (GROUPS, "consumer groups"), (BROKERS, "brokers")]
            .map(|(name, what)| schema_node(database, name, what))
            .to_vec();
        return Ok(NavigatorPage { nodes, next_cursor: None });
    };
    if !matches!(schema, TOPICS | GROUPS | BROKERS) {
        return Err(bad_request(format!("`{schema}` is not a schema of a Kafka cluster")));
    }
    if let Some(object) = object {
        let (page, next_cursor) = page_of(columns_of(schema), offset, limit);
        return Ok(NavigatorPage {
            nodes: page.into_iter().map(|column| column_node(database, schema, object, column)).collect(),
            next_cursor,
        });
    }
    // Functions, procedures, sequences ...: a cluster has none of them.
    if payload_str(request, "kind").is_some() {
        return Ok(empty());
    }
    let filter = payload_str(request, "filter").map(str::to_lowercase);
    // The same gate as a query: behind a running one the listing waits at most [`crate::GATE_WAIT`] and then says the connection is busy,
    // instead of waiting on the lock of the cluster for as long as the query runs.
    let _gate = connection.lock("navigator.busy", "navigator.not_connected")?;
    let mut cluster = connection.cluster("navigator.not_connected")?;
    let mut entries: Vec<(String, Option<String>)> = match schema {
        TOPICS => {
            let system = connection.show_internal
                || request.payload.as_ref().and_then(|payload| payload.get("system")).and_then(Value::as_bool) == Some(true)
                || filter.as_deref().is_some_and(|filter| filter.starts_with("__"));
            let metadata = cluster.metadata(None, &control)?;
            topic_listing(&metadata, system)
                .into_iter()
                .map(|topic| (topic.name.clone(), Some(format!("{} partitions", topic.partitions.len()))))
                .collect()
        }
        GROUPS => {
            let metadata = cluster.metadata(Some(&[]), &control)?;
            // The tree has no place for a warning: what the brokers that answer hold is listed (`SHOW GROUPS` says when one is missing).
            cluster
                .list_groups(&metadata, &control)?
                .0
                .into_iter()
                .map(|(id, _, state)| (id, Some(state).filter(|state| !state.is_empty())))
                .collect()
        }
        _ => {
            let metadata = cluster.describe_cluster(&control)?;
            let mut brokers = metadata.brokers.clone();
            brokers.sort_by_key(|broker| broker.id);
            brokers
                .into_iter()
                .map(|broker| (broker.id.to_string(), Some(format!("{}:{}", broker.host, broker.port))))
                .collect()
        }
    };
    if let Some(filter) = &filter {
        entries.retain(|(name, _)| name.to_lowercase().contains(filter.as_str()));
    }
    let (page, next_cursor) = page_of(entries, offset, limit);
    Ok(NavigatorPage {
        nodes: page.into_iter().map(|(name, subtitle)| table_node(database, schema, &name, subtitle)).collect(),
        next_cursor,
    })
}

/// The name of the cluster's one database.
pub(crate) const CLUSTER: &str = "cluster";

/// The id of the cluster (the first bootstrap server's name when the brokers give none).
fn cluster_id(cluster: &mut crate::cluster::Cluster, control: &Control<'_>) -> Result<String, BackendError> {
    let metadata = cluster.describe_cluster(control)?;
    Ok(metadata
        .cluster_id
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| cluster.config().brokers.first().map_or_else(|| "kafka".to_owned(), |(host, port)| format!("{host}:{port}"))))
}

fn database_node(name: &str, cluster_id: String) -> NavigatorNode {
    NavigatorNode {
        id: format!("database:{name}"),
        kind: "database".into(),
        label: name.into(),
        subtitle: Some(cluster_id),
        icon: Some("database".into()),
        has_children: true,
        payload: json!({ "database": name }),
        actions: vec!["refresh".into()],
    }
}

fn schema_node(database: &str, name: &str, what: &str) -> NavigatorNode {
    NavigatorNode {
        id: format!("schema:{database}:{name}"),
        kind: "schema".into(),
        label: name.into(),
        subtitle: Some(what.into()),
        icon: Some("schema".into()),
        has_children: true,
        payload: json!({ "database": database, "schema": name }),
        actions: vec!["refresh".into()],
    }
}

fn object_ref(database: &str, schema: &str, object: &str) -> SqlObjectRef {
    SqlObjectRef { database: Some(database.to_owned()), schema: Some(schema.to_owned()), object: object.to_owned() }
}

fn table_node(database: &str, schema: &str, name: &str, subtitle: Option<String>) -> NavigatorNode {
    NavigatorNode {
        id: format!("table:{database}:{schema}:{name}"),
        kind: "table".into(),
        label: name.into(),
        subtitle,
        icon: Some("table".into()),
        has_children: true,
        payload: serde_json::to_value(object_ref(database, schema, name)).unwrap_or(Value::Null),
        actions: vec!["refresh".into(), "describe".into()],
    }
}

fn column(name: &str, data_type: &str, primary_key: bool) -> TableColumn {
    TableColumn {
        name: name.into(),
        data_type: data_type.into(),
        nullable: !primary_key,
        primary_key,
        ..Default::default()
    }
}

/// The columns of the table a tab of the schema shows: the messages of a topic, the lag of a
/// group, the configuration of a broker.
pub(crate) fn columns_of(schema: &str) -> Vec<TableColumn> {
    match schema {
        TOPICS => vec![
            column("partition", "int", true),
            column("offset", "bigint", true),
            column("timestamp", "timestamp", false),
            column("key", "text", false),
            column("value", "text", false),
            column("headers", "text", false),
        ],
        GROUPS => vec![
            column("topic", "text", true),
            column("partition", "int", true),
            column("committed", "bigint", false),
            column("end", "bigint", false),
            column("lag", "bigint", false),
            column("consumer", "text", false),
        ],
        _ => vec![
            column("name", "text", true),
            column("value", "text", false),
            column("source", "text", false),
            column("read_only", "boolean", false),
            column("sensitive", "boolean", false),
        ],
    }
}

fn column_node(database: &str, schema: &str, object: &str, details: TableColumn) -> NavigatorNode {
    let name = details.name.clone();
    let node = SqlColumnNode { object: object_ref(database, schema, object), column: name.clone(), details: details.clone() };
    NavigatorNode {
        id: format!("column:{database}:{schema}:{object}:{name}"),
        kind: "column".into(),
        label: name,
        subtitle: Some(details.data_type),
        icon: Some("column".into()),
        has_children: false,
        payload: serde_json::to_value(node).unwrap_or(Value::Null),
        actions: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_database_is_called_cluster_and_keeps_the_id_as_its_subtitle() {
        let node = database_node(CLUSTER, "MkU3OEVBNTcwNTJENDM2Qg".into());
        assert_eq!((node.label.as_str(), node.id.as_str()), ("cluster", "database:cluster"));
        assert_eq!(node.subtitle.as_deref(), Some("MkU3OEVBNTcwNTJENDM2Qg"));
        assert_eq!(node.payload, json!({"database": "cluster"}));
    }

    #[test]
    fn nodes_follow_the_sql_contract() {
        let schema = schema_node("c1", GROUPS, "consumer groups");
        assert_eq!((schema.kind.as_str(), schema.payload.clone()), ("schema", json!({"database": "c1", "schema": "groups"})));
        let table = table_node("c1", TOPICS, "orders", Some("3 partitions".into()));
        assert_eq!((table.kind.as_str(), table.label.as_str()), ("table", "orders"));
        assert_eq!(table.payload, json!({"database": "c1", "schema": "topics", "object": "orders"}));
        assert!(table.has_children && table.actions.contains(&"describe".to_owned()));
        let column = column_node("c1", TOPICS, "orders", columns_of(TOPICS).remove(1));
        let parsed: SqlColumnNode = serde_json::from_value(column.payload).unwrap();
        assert_eq!((parsed.object.object.as_str(), parsed.column.as_str(), parsed.details.primary_key), ("orders", "offset", true));
    }

    #[test]
    fn a_topic_has_the_columns_of_the_message_browser() {
        let names: Vec<_> = columns_of(TOPICS).into_iter().map(|column| column.name).collect();
        assert_eq!(names, ["partition", "offset", "timestamp", "key", "value", "headers"]);
        assert_eq!(columns_of(GROUPS).len(), 6);
        assert_eq!(columns_of(BROKERS)[0].name, "name");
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
