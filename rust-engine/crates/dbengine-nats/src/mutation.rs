//! `dbengine_mutate`: every change the driver makes. The kind names the change, `object` the
//! stream, bucket or store it is about, `payload` the rest. The token of each kind is
//! `mutation.<kind>`.
//!
//! | kind                    | `object`  | `payload`                                                      |
//! |-------------------------|-----------|----------------------------------------------------------------|
//! | `publish`               | -         | `subject`, `data`/`data_base64`, `headers`, `reply`, `jetstream` (wait for the stream's ack) |
//! | `stream_create`         | stream    | `config`: the server's stream configuration                    |
//! | `stream_update`         | stream    | `config`                                                       |
//! | `stream_delete`         | stream    |                                                                |
//! | `stream_purge`          | stream    | `subject` (only that filter), `keep`, `seq`                    |
//! | `stream_delete_message` | stream    | `seq`                                                          |
//! | `consumer_create`       | stream    | `config`: the server's consumer configuration                  |
//! | `consumer_delete`       | stream    | `name`                                                         |
//! | `kv_put`                | bucket    | `key`, `data`/`data_base64`, `revision` (only if the key still has it) |
//! | `kv_delete`, `kv_purge` | bucket    | `key`                                                          |
//! | `kv_create_bucket`      | bucket    | `config`: `description`, `history`, `max_age_secs`, `max_bytes`, `max_value_size`, `storage`, `replicas` |
//! | `kv_delete_bucket`      | bucket    |                                                                |
//! | `object_put`            | store     | `name`, `source` (a file), `description`                       |
//! | `object_delete`         | store     | `name`                                                         |
//! | `object_create_store`   | store     | `config`: `description`, `max_age_secs`, `max_bytes`, `storage`, `replicas`, `compression` |
//! | `object_delete_store`   | store     |                                                                |
//!
//! The result is the rows affected: messages purged, one for anything else.

use crate::core::publish_subject;
use crate::payload::{bytes_of, header_map};
use crate::{js, text_of, NatsConn};
use async_nats::jetstream::{self, kv, object_store, stream::StorageType};
use engine_driver_kit::api::MutationRequest;
use engine_driver_kit::BackendError;
use serde_json::{json, Value};
use std::time::Duration;

pub(crate) const KINDS: [&str; 17] = [
    "publish",
    "stream_create",
    "stream_update",
    "stream_delete",
    "stream_purge",
    "stream_delete_message",
    "consumer_create",
    "consumer_delete",
    "kv_put",
    "kv_delete",
    "kv_purge",
    "kv_create_bucket",
    "kv_delete_bucket",
    "object_put",
    "object_delete",
    "object_create_store",
    "object_delete_store",
];

fn bad(message: impl Into<String>) -> BackendError {
    BackendError::with_code("mutation.bad_request", message)
}

fn object<'a>(request: &'a MutationRequest, what: &str) -> Result<&'a str, BackendError> {
    request.object.as_deref().map(str::trim).filter(|name| !name.is_empty()).ok_or_else(|| bad(format!("`object` names the {what}")))
}

/// A bucket or a store name: letters, digits, `-` and `_`.
fn bucket_name<'a>(name: &'a str, what: &str) -> Result<&'a str, BackendError> {
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err(bad(format!("`{name}` is not a valid {what} name (letters, digits, - and _)")));
    }
    Ok(name)
}

/// A key of a bucket: letters, digits and `- _ / = .`, never starting or ending with a dot.
fn kv_key(key: &str) -> Result<&str, BackendError> {
    let valid = !key.is_empty()
        && !key.starts_with('.')
        && !key.ends_with('.')
        && !key.contains("..")
        && key.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '/' | '=' | '.'));
    if valid {
        Ok(key)
    } else {
        Err(bad(format!("`{key}` is not a valid key (letters, digits and - _ / = . ; no leading, trailing or doubled dot)")))
    }
}

fn config_of(request: &MutationRequest) -> Result<&serde_json::Map<String, Value>, BackendError> {
    request.payload.get("config").and_then(Value::as_object).ok_or_else(|| bad("`config` is missing"))
}

fn storage(config: &serde_json::Map<String, Value>) -> Result<StorageType, BackendError> {
    match config.get("storage").and_then(Value::as_str).unwrap_or("file") {
        "file" => Ok(StorageType::File),
        "memory" => Ok(StorageType::Memory),
        other => Err(bad(format!("`storage` is file or memory, got `{other}`"))),
    }
}

fn whole(config: &serde_json::Map<String, Value>, key: &str, default: i64) -> Result<i64, BackendError> {
    match config.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => value.as_i64().ok_or_else(|| bad(format!("`{key}` must be a whole number"))),
    }
}

fn replicas(config: &serde_json::Map<String, Value>) -> Result<usize, BackendError> {
    let count = whole(config, "replicas", 1)?;
    if !(1..=5).contains(&count) {
        return Err(bad("`replicas` is 1 to 5"));
    }
    Ok(count as usize)
}

fn seconds(config: &serde_json::Map<String, Value>) -> Result<Duration, BackendError> {
    let seconds = whole(config, "max_age_secs", 0)?;
    u64::try_from(seconds).map(Duration::from_secs).map_err(|_| bad("`max_age_secs` cannot be negative"))
}

pub(crate) async fn run(connection: &NatsConn, request: &MutationRequest) -> Result<u64, BackendError> {
    apply(connection, request).await.map_err(as_mutation)
}

async fn apply(connection: &NatsConn, request: &MutationRequest) -> Result<u64, BackendError> {
    if !KINDS.contains(&request.kind.as_str()) {
        return Err(BackendError::with_code("mutation.unsupported", format!("NATS does not know the change `{}`", request.kind)));
    }
    let payload = &request.payload;
    match request.kind.as_str() {
        "publish" => publish(connection, payload).await,
        "stream_create" | "stream_update" => {
            let name = js::token(object(request, "stream")?, "stream")?;
            let mut config = Value::Object(config_of(request)?.clone());
            config["name"] = json!(name);
            let verb = if request.kind == "stream_create" { "CREATE" } else { "UPDATE" };
            js::api(connection, &format!("STREAM.{verb}.{name}"), Some(&config)).await.map_err(as_mutation)?;
            Ok(1)
        }
        "stream_delete" => {
            let name = js::token(object(request, "stream")?, "stream")?;
            js::api(connection, &format!("STREAM.DELETE.{name}"), None).await.map_err(as_mutation)?;
            Ok(1)
        }
        "stream_purge" => {
            let name = js::token(object(request, "stream")?, "stream")?;
            let mut body = serde_json::Map::new();
            if let Some(subject) = text_of(payload, "subject") {
                body.insert("filter".into(), json!(subject));
            }
            for key in ["seq", "keep"] {
                if let Some(value) = payload.get(key).and_then(Value::as_u64) {
                    body.insert(key.into(), json!(value));
                }
            }
            let reply = js::api(connection, &format!("STREAM.PURGE.{name}"), Some(&Value::Object(body))).await.map_err(as_mutation)?;
            Ok(reply.get("purged").and_then(Value::as_u64).unwrap_or(0))
        }
        "stream_delete_message" => {
            let name = js::token(object(request, "stream")?, "stream")?;
            let seq = payload.get("seq").and_then(Value::as_u64).filter(|seq| *seq > 0).ok_or_else(|| bad("`seq` must be a sequence number of 1 or more"))?;
            let reply = js::api(connection, &format!("STREAM.MSG.DELETE.{name}"), Some(&json!({ "seq": seq }))).await.map_err(as_mutation)?;
            Ok(u64::from(reply.get("success").and_then(Value::as_bool).unwrap_or(false)))
        }
        "consumer_create" => {
            let stream = js::token(object(request, "stream")?, "stream")?;
            let config = config_of(request)?;
            let subject = match (config.get("durable_name").and_then(Value::as_str), config.get("name").and_then(Value::as_str)) {
                (Some(durable), _) => format!("CONSUMER.DURABLE.CREATE.{stream}.{}", js::token(durable, "consumer")?),
                (None, Some(name)) => format!("CONSUMER.CREATE.{stream}.{}", js::token(name, "consumer")?),
                (None, None) => format!("CONSUMER.CREATE.{stream}"),
            };
            let body = json!({ "stream_name": stream, "config": config, "action": "create" });
            js::api(connection, &subject, Some(&body)).await.map_err(as_mutation)?;
            Ok(1)
        }
        "consumer_delete" => {
            let stream = js::token(object(request, "stream")?, "stream")?;
            let name = js::token(text_of(payload, "name").ok_or_else(|| bad("`name` names the consumer"))?, "consumer")?;
            js::api(connection, &format!("CONSUMER.DELETE.{stream}.{name}"), None).await.map_err(as_mutation)?;
            Ok(1)
        }
        "kv_put" | "kv_delete" | "kv_purge" => {
            let bucket = bucket_name(object(request, "bucket")?, "bucket")?;
            let key = kv_key(text_of(payload, "key").ok_or_else(|| bad("`key` names the key"))?)?;
            let store = jetstream::new(connection.client.clone()).get_key_value(bucket).await.map_err(|error| bad(format!("cannot open the bucket `{bucket}`: {error}")))?;
            match request.kind.as_str() {
                "kv_put" => {
                    let value = bytes_of(payload).map_err(bad)?;
                    match payload.get("revision").and_then(Value::as_u64) {
                        Some(revision) => store.update(key, value.into(), revision).await.map(|_| ()).map_err(|error| bad(format!("the key `{key}` changed since it was read (or cannot be written): {error}")))?,
                        None => store.put(key, value.into()).await.map(|_| ()).map_err(|error| bad(format!("cannot write `{key}`: {error}")))?,
                    }
                }
                "kv_delete" => store.delete(key).await.map_err(|error| bad(format!("cannot delete `{key}`: {error}")))?,
                _ => store.purge(key).await.map_err(|error| bad(format!("cannot purge `{key}`: {error}")))?,
            }
            Ok(1)
        }
        "kv_create_bucket" => {
            let bucket = bucket_name(object(request, "bucket")?, "bucket")?;
            let config = config_of(request).cloned().unwrap_or_default();
            let history = whole(&config, "history", 1)?;
            if !(1..=64).contains(&history) {
                return Err(bad("`history` is 1 to 64"));
            }
            let settings = kv::Config {
                bucket: bucket.to_owned(),
                description: config.get("description").and_then(Value::as_str).unwrap_or_default().to_owned(),
                history,
                max_age: seconds(&config)?,
                max_bytes: whole(&config, "max_bytes", -1)?,
                max_value_size: i32::try_from(whole(&config, "max_value_size", -1)?).map_err(|_| bad("`max_value_size` is too large"))?,
                storage: storage(&config)?,
                num_replicas: replicas(&config)?,
                ..Default::default()
            };
            jetstream::new(connection.client.clone()).create_key_value(settings).await.map_err(|error| bad(format!("cannot create the bucket `{bucket}`: {error}")))?;
            Ok(1)
        }
        "kv_delete_bucket" => {
            let bucket = bucket_name(object(request, "bucket")?, "bucket")?;
            jetstream::new(connection.client.clone()).delete_key_value(bucket).await.map_err(|error| bad(format!("cannot delete the bucket `{bucket}`: {error}")))?;
            Ok(1)
        }
        "object_put" => {
            let store = crate::objects::open_store(connection, bucket_name(object(request, "store")?, "store")?).await.map_err(as_mutation)?;
            let name = text_of(payload, "name").ok_or_else(|| bad("`name` names the object"))?;
            let source = text_of(payload, "source").ok_or_else(|| bad("`source` names the file to upload"))?;
            let mut file = tokio::fs::File::open(source).await.map_err(|error| bad(format!("cannot read {source}: {error}")))?;
            let metadata = object_store::ObjectMetadata {
                name: name.to_owned(),
                description: text_of(payload, "description").map(str::to_owned),
                ..Default::default()
            };
            store.put(metadata, &mut file).await.map_err(|error| bad(format!("cannot upload `{name}`: {error}")))?;
            Ok(1)
        }
        "object_delete" => {
            let store = crate::objects::open_store(connection, bucket_name(object(request, "store")?, "store")?).await.map_err(as_mutation)?;
            let name = text_of(payload, "name").ok_or_else(|| bad("`name` names the object"))?;
            store.delete(name).await.map_err(|error| bad(format!("cannot delete `{name}`: {error}")))?;
            Ok(1)
        }
        "object_create_store" => {
            let name = bucket_name(object(request, "store")?, "store")?;
            let config = config_of(request).cloned().unwrap_or_default();
            let settings = object_store::Config {
                bucket: name.to_owned(),
                description: config.get("description").and_then(Value::as_str).filter(|text| !text.is_empty()).map(str::to_owned),
                max_age: seconds(&config)?,
                max_bytes: whole(&config, "max_bytes", -1)?,
                storage: storage(&config)?,
                num_replicas: replicas(&config)?,
                compression: config.get("compression").and_then(Value::as_bool).unwrap_or(false),
                ..Default::default()
            };
            jetstream::new(connection.client.clone()).create_object_store(settings).await.map_err(|error| bad(format!("cannot create the object store `{name}`: {error}")))?;
            Ok(1)
        }
        "object_delete_store" => {
            let name = bucket_name(object(request, "store")?, "store")?;
            jetstream::new(connection.client.clone()).delete_object_store(name).await.map_err(|error| bad(format!("cannot delete the object store `{name}`: {error}")))?;
            Ok(1)
        }
        _ => unreachable!("every kind of KINDS is handled above"),
    }
}

/// A failure of the API in the words of a mutation.
fn as_mutation(error: BackendError) -> BackendError {
    let code = match error.code.as_deref() {
        Some(code) if code.starts_with("mutation.") => return error,
        Some("query.not_found") => "mutation.not_found",
        Some("query.bad_request") => "mutation.bad_request",
        Some("query.permission_denied") => "mutation.permission_denied",
        Some("operation.timeout") => return error,
        _ => "mutation.failed",
    };
    BackendError::with_code(code, error.message)
}

async fn publish(connection: &NatsConn, payload: &Value) -> Result<u64, BackendError> {
    let subject = publish_subject(text_of(payload, "subject").ok_or_else(|| bad("`subject` is missing"))?).map_err(|error| bad(error.message))?;
    let data = bytes_of(payload).map_err(bad)?;
    let headers = header_map(payload.get("headers")).map_err(bad)?;
    // A reply subject is a place the answer goes to: `$JS.ACK.…` would acknowledge somebody's message.
    let reply = text_of(payload, "reply").map(|reply| publish_subject(reply).map_err(|error| bad(error.message))).transpose()?;
    if payload.get("jetstream").and_then(Value::as_bool) == Some(true) {
        if reply.is_some() {
            return Err(bad("a JetStream publish takes no reply subject"));
        }
        let context = jetstream::new(connection.client.clone());
        let ack = match headers {
            Some(headers) => context.publish_with_headers(subject.to_owned(), headers, data.into()).await,
            None => context.publish(subject.to_owned(), data.into()).await,
        }
        .map_err(|error| bad(format!("cannot publish to `{subject}`: {error}")))?;
        ack.await.map_err(|error| bad(format!("no stream stored `{subject}`: {error}")))?;
        return Ok(1);
    }
    let client = &connection.client;
    let sent = match (headers, reply) {
        (Some(headers), Some(reply)) => client.publish_with_reply_and_headers(subject.to_owned(), reply.to_owned(), headers, data.into()).await,
        (Some(headers), None) => client.publish_with_headers(subject.to_owned(), headers, data.into()).await,
        (None, Some(reply)) => client.publish_with_reply(subject.to_owned(), reply.to_owned(), data.into()).await,
        (None, None) => client.publish(subject.to_owned(), data.into()).await,
    };
    sent.map_err(|error| bad(format!("cannot publish to `{subject}`: {error}")))?;
    client.flush().await.map_err(|error| bad(format!("cannot publish to `{subject}`: {error}")))?;
    Ok(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_and_key_names_are_checked() {
        assert!(bucket_name("cfg-1_x", "bucket").is_ok());
        for bad in ["", "a.b", "a b", "a/b", "é"] {
            assert!(bucket_name(bad, "bucket").is_err(), "{bad:?}");
        }
        assert!(kv_key("app.name/x=1").is_ok());
        for bad in ["", ".a", "a.", "a..b", "a b", "a*", "a>"] {
            assert!(kv_key(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn config_numbers_are_checked() {
        let config = |value: Value| value.as_object().unwrap().clone();
        assert_eq!(replicas(&config(json!({}))).unwrap(), 1);
        assert!(replicas(&config(json!({"replicas": 6}))).is_err());
        assert!(replicas(&config(json!({"replicas": "x"}))).is_err());
        assert_eq!(seconds(&config(json!({"max_age_secs": 90}))).unwrap(), Duration::from_secs(90));
        assert!(seconds(&config(json!({"max_age_secs": -1}))).is_err());
        assert!(storage(&config(json!({"storage": "tape"}))).is_err());
        assert_eq!(whole(&config(json!({"history": 5})), "history", 1).unwrap(), 5);
    }

    #[test]
    fn every_kind_is_distinct() {
        let mut kinds = KINDS.to_vec();
        kinds.sort_unstable();
        kinds.dedup();
        assert_eq!(kinds.len(), KINDS.len());
    }
}
