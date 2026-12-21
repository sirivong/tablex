//! `describe_object`: the Properties/DDL data of one topic, group or broker.
//!
//! Request: a `SqlObjectRef` (`schema` says which of the three; `object` is required).
//! Response: a serialized `engine_driver_api::sql::TableProperties`:
//!
//! * `columns`: those the tab of the object shows (see `navigator::columns_of`).
//! * `keys`: for a topic one primary key, `(partition, offset)`: the identity of a message.
//! * `ddl`: for a topic, the `CREATE TOPIC` command that makes one like it (partitions,
//!   replication factor and the configs that were set on the topic).
//! * Everything else is empty. A request that carries a `kind` is a `SchemaObjectRef`: a cluster
//!   has no such objects (`describe.bad_request`).

use crate::navigator::{columns_of, BROKERS, GROUPS, TOPICS};
use crate::wire::Control;
use crate::KafkaConnection;
use engine_driver_kit::api::sql::{ConstraintKind, SqlObjectRef, TableConstraint, TableProperties};
use engine_driver_kit::kafka::{quote_name, quote_text};
use engine_driver_kit::BackendError;
use serde_json::Value;

fn bad_request(message: impl Into<String>) -> BackendError {
    BackendError::with_code("describe.bad_request", message)
}

pub(crate) fn describe_object(connection: &KafkaConnection, request: &Value) -> Result<Value, BackendError> {
    connection.check_open("describe.not_connected")?;
    if request.get("kind").is_some() {
        return Err(bad_request("a Kafka cluster has no functions, procedures, sequences or other schema objects"));
    }
    let object: SqlObjectRef = serde_json::from_value(request.clone())
        .map_err(|error| bad_request(format!("request is not a SqlObjectRef: {error}")))?;
    if object.object.is_empty() {
        return Err(bad_request("missing object"));
    }
    let schema = object.schema.as_deref().unwrap_or(TOPICS);
    if !matches!(schema, TOPICS | GROUPS | BROKERS) {
        return Err(bad_request(format!("`{schema}` is not a schema of a Kafka cluster")));
    }
    let ddl = if schema == TOPICS { topic_ddl(connection, &object.object) } else { None };
    let properties = TableProperties {
        columns: columns_of(schema),
        keys: Some(if schema == TOPICS {
            vec![TableConstraint {
                name: "message".into(),
                kind: ConstraintKind::PrimaryKey,
                columns: vec!["partition".into(), "offset".into()],
                definition: Some("a message is addressed by its partition and offset".into()),
            }]
        } else {
            Vec::new()
        }),
        foreign_keys: Some(Vec::new()),
        indexes: Some(Vec::new()),
        references: Some(Vec::new()),
        triggers: Some(Vec::new()),
        ddl,
    };
    serde_json::to_value(properties).map_err(|error| BackendError::new(error.to_string()))
}

/// The configs of a topic that were set on it (not the defaults of the broker).
const DYNAMIC_TOPIC_CONFIG: i8 = 1;

fn topic_ddl(connection: &KafkaConnection, name: &str) -> Option<String> {
    let never = || false;
    let control = Control { cancelled: &never, timeout: connection.request_timeout };
    let _gate = connection.lock("describe.busy", "describe.not_connected").ok()?;
    let mut cluster = connection.cluster("describe.not_connected").ok()?;
    let (_, topic) = cluster.topic_meta(name, &control).ok()?;
    let configs = cluster.describe_configs(crate::cluster::RESOURCE_TOPIC, name, &control).ok()?;
    let set: Vec<(String, String)> = configs
        .into_iter()
        .filter(|entry| entry.source == DYNAMIC_TOPIC_CONFIG && !entry.sensitive)
        .filter_map(|entry| Some((entry.name, entry.value?)))
        .collect();
    Some(ddl_of(name, topic.partitions.len(), topic.partitions.first().map_or(0, |partition| partition.replicas.len()), &set))
}

pub(crate) fn ddl_of(name: &str, partitions: usize, replication: usize, configs: &[(String, String)]) -> String {
    let mut text = format!("CREATE TOPIC {} PARTITIONS {} REPLICATION {}", quote_name(name), partitions.max(1), replication.max(1));
    if !configs.is_empty() {
        let pairs: Vec<String> = configs.iter().map(|(key, value)| format!("{} = {}", quote_text(key), quote_text(value))).collect();
        text.push_str(&format!("\n  CONFIG {}", pairs.join(",\n    ")));
    }
    text.push(';');
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ddl_of_a_topic_is_the_command_that_makes_one_like_it() {
        let ddl = ddl_of("orders", 3, 2, &[("retention.ms".into(), "1000".into()), ("cleanup.policy".into(), "compact".into())]);
        assert!(ddl.starts_with("CREATE TOPIC orders PARTITIONS 3 REPLICATION 2\n  CONFIG 'retention.ms' = '1000',"), "{ddl}");
        // The command reads back as what it was made from.
        let engine_driver_kit::kafka::Command::CreateTopic { name, partitions, replication, configs } =
            engine_driver_kit::kafka::parse(&ddl).unwrap()
        else {
            panic!("{ddl}")
        };
        assert_eq!((name.as_str(), partitions, replication, configs.len()), ("orders", Some(3), Some(2), 2));
        assert_eq!(ddl_of("a b", 0, 0, &[]), "CREATE TOPIC \"a b\" PARTITIONS 1 REPLICATION 1;");
    }
}
