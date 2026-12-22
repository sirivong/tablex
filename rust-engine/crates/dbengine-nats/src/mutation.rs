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
//! A payload holds only the parameters of its kind, each with a value of its own type: anything else
//! is refused, never skipped, so a misspelt or half-given parameter cannot widen a change (a purge
//! with `keep` as text would be a purge of everything). `seq`, `keep` and `revision` are whole
//! numbers from 1; `seq` and `keep` do not go together, and `kv_put` needs `data` or `data_base64`
//! (an empty text is an empty value). A configuration cannot make the server send messages to its own
//! APIs (`deliver_subject`, `republish.dest`, whose first token is a fixed one).
//!
//! The result is the rows affected: messages purged, one for anything else, none for a JetStream
//! publish the stream already had (`Nats-Msg-Id`). An upload that was stored but could not purge the
//! chunks of the version it replaces is `mutation.partial`, and says so. A change that got no answer is `operation.timeout`,
//! never retryable: it may have been applied.

use crate::core::publish_subject;
use crate::payload::{bytes_of, header_map};
use crate::permissions::denied;
use crate::subscribe::subscription_subject;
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

/// The parameters a change reads from its payload.
fn parameters(kind: &str) -> &'static [&'static str] {
    match kind {
        "publish" => &["subject", "data", "data_base64", "headers", "reply", "jetstream"],
        "stream_create" | "stream_update" | "consumer_create" | "kv_create_bucket" | "object_create_store" => &["config"],
        "stream_purge" => &["subject", "seq", "keep"],
        "stream_delete_message" => &["seq"],
        "consumer_delete" | "object_delete" => &["name"],
        "kv_put" => &["key", "data", "data_base64", "revision"],
        "kv_delete" | "kv_purge" => &["key"],
        "object_put" => &["name", "source", "description"],
        _ => &[],
    }
}

/// Every parameter given is one of the change's and holds a value of its type (see the table at the top).
fn checked(kind: &str, payload: &Value) -> Result<(), BackendError> {
    let given = match payload {
        Value::Null if kind != "kv_put" => return Ok(()),
        Value::Null => return Err(bad("kv_put needs `key` and `data`")),
        Value::Object(given) => given,
        _ => return Err(bad("the payload is an object")),
    };
    for (name, value) in given {
        if !parameters(kind).contains(&name.as_str()) {
            return Err(bad(format!("`{name}` is not a parameter of {kind}")));
        }
        let (valid, wanted) = match name.as_str() {
            "seq" | "keep" | "revision" => (value.as_u64().is_some_and(|number| number > 0), "a whole number of 1 or more"),
            "subject" | "key" | "name" | "source" | "reply" => (value.as_str().is_some_and(|text| !text.trim().is_empty()), "a text that is not empty"),
            "jetstream" => (value.is_boolean(), "true or false"),
            "headers" | "config" => (value.is_object(), "an object"),
            "data_base64" | "description" => (value.is_string(), "a text"),
            _ => (!value.is_null(), "a value"),
        };
        if !valid {
            return Err(bad(format!("`{name}` must be {wanted}")));
        }
    }
    // A put with no value would write an empty one over the key: that is asked for in so many words.
    if kind == "kv_put" && !given.contains_key("data") && !given.contains_key("data_base64") {
        return Err(bad("kv_put needs `data` or `data_base64` (an empty text writes an empty value)"));
    }
    if given.contains_key("data") && given.contains_key("data_base64") {
        return Err(bad("`data` and `data_base64` do not go together"));
    }
    if given.contains_key("seq") && given.contains_key("keep") {
        return Err(bad("`seq` and `keep` do not go together"));
    }
    Ok(())
}

/// The options of a new bucket or store: only the ones read, each of its type.
fn settings_are(config: &serde_json::Map<String, Value>, allowed: &[&str]) -> Result<(), BackendError> {
    for (name, value) in config {
        if !allowed.contains(&name.as_str()) {
            return Err(bad(format!("`{name}` is not one of the settings ({})", allowed.join(", "))));
        }
        let (valid, wanted) = match name.as_str() {
            "description" | "storage" => (value.is_string(), "a text"),
            "compression" => (value.is_boolean(), "true or false"),
            _ => (value.is_i64(), "a whole number"),
        };
        if !valid {
            return Err(bad(format!("`{name}` must be {wanted}")));
        }
    }
    Ok(())
}

/// The server reads a configuration's field names whatever their case, so only the lowercase names it documents are taken: what is
/// checked here is then what the server acts on.
fn field_names(config: &serde_json::Map<String, Value>) -> Result<(), BackendError> {
    match config.keys().find(|name| !name.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')) {
        Some(name) => Err(bad(format!("`{name}` is not a field of a configuration (they are written in lowercase, as `max_msgs`)"))),
        None => Ok(()),
    }
}

/// A stream or consumer configuration may not make the server send stored messages to its own APIs, where each would be carried out
/// as a request (a delete, say), nor to a subject whose first token is only known when a message arrives.
fn server_config(config: &serde_json::Map<String, Value>) -> Result<(), BackendError> {
    field_names(config)?;
    if let Some(to) = config.get("deliver_subject").and_then(Value::as_str) {
        publish_subject(to).map_err(|error| bad(format!("`deliver_subject`: {}", error.message)))?;
    }
    if let Some(republish) = config.get("republish").and_then(Value::as_object) {
        field_names(republish)?;
        if let Some(to) = republish.get("dest").and_then(Value::as_str) {
            let first = to.split('.').next().unwrap_or_default();
            // `$1` is the old form of `{{wildcard(1)}}`, and every subject of the server's own starts with `$`.
            if first.trim().starts_with('$') || first == "*" || first == ">" || first.contains("{{") {
                return Err(bad(format!("`republish.dest` cannot be `{to}`: it starts with a fixed token, not a wildcard, a mapping or a `$`")));
            }
        }
    }
    Ok(())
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
    checked(&request.kind, payload)?;
    // The names of a delete are taken as they are.
    let exact = |name: &str| payload.get(name).and_then(Value::as_str);
    match request.kind.as_str() {
        "publish" => publish(connection, payload).await,
        "stream_create" | "stream_update" => {
            let name = js::token(object(request, "stream")?, "stream")?;
            let config = config_of(request)?;
            server_config(config)?;
            let mut config = Value::Object(config.clone());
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
            if let Some(subject) = exact("subject") {
                body.insert("filter".into(), json!(subscription_subject(subject)?));
            }
            for key in ["seq", "keep"] {
                if let Some(value) = payload.get(key) {
                    body.insert(key.into(), value.clone());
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
            server_config(config)?;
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
            let key = kv_key(exact("key").ok_or_else(|| bad("`key` names the key"))?)?;
            let store = jetstream::new(connection.client.clone()).get_key_value(bucket).await.map_err(|error| bad(format!("cannot open the bucket `{bucket}`: {error}")))?;
            match request.kind.as_str() {
                "kv_put" => {
                    let value = bytes_of(payload).map_err(bad)?;
                    match payload.get("revision").and_then(Value::as_u64) {
                        Some(revision) => store.update(key, value.into(), revision).await.map(|_| ()).map_err(|error| failed(format!("the key `{key}` changed since it was read (or cannot be written)"), &error))?,
                        None => store.put(key, value.into()).await.map(|_| ()).map_err(|error| failed(format!("cannot write `{key}`"), &error))?,
                    }
                }
                "kv_delete" => store.delete(key).await.map_err(|error| failed(format!("cannot delete `{key}`"), &error))?,
                _ => store.purge(key).await.map_err(|error| failed(format!("cannot purge `{key}`"), &error))?,
            }
            Ok(1)
        }
        "kv_create_bucket" => {
            let bucket = bucket_name(object(request, "bucket")?, "bucket")?;
            let config = config_of(request).cloned().unwrap_or_default();
            settings_are(&config, &["description", "history", "max_age_secs", "max_bytes", "max_value_size", "storage", "replicas"])?;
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
            jetstream::new(connection.client.clone()).create_key_value(settings).await.map_err(|error| failed(format!("cannot create the bucket `{bucket}`"), &error))?;
            Ok(1)
        }
        "kv_delete_bucket" => {
            let bucket = bucket_name(object(request, "bucket")?, "bucket")?;
            jetstream::new(connection.client.clone()).delete_key_value(bucket).await.map_err(|error| failed(format!("cannot delete the bucket `{bucket}`"), &error))?;
            Ok(1)
        }
        "object_put" => {
            let bucket = bucket_name(object(request, "store")?, "store")?;
            let store = crate::objects::open_store(connection, bucket).await.map_err(as_mutation)?;
            let name = exact("name").ok_or_else(|| bad("`name` names the object"))?;
            let source = exact("source").ok_or_else(|| bad("`source` names the file to upload"))?;
            let mut file = tokio::fs::File::open(source).await.map_err(|error| bad(format!("cannot read {source}: {error}")))?;
            let metadata = object_store::ObjectMetadata {
                name: name.to_owned(),
                description: text_of(payload, "description").map(str::to_owned),
                ..Default::default()
            };
            // The chunks of the version this replaces are purged once the new one is stored: a purge that is refused or unanswered
            // leaves the upload done, which has to be said.
            let purge = format!("$JS.API.STREAM.PURGE.OBJ_{bucket}");
            let mark = connection.violations.mark();
            let leftover = tokio::select! {
                biased;
                outcome = store.put(metadata, &mut file) => match outcome {
                    Ok(_) => None,
                    Err(error) if error.kind() == object_store::PutErrorKind::PurgeOldChunks => Some(error.to_string()),
                    Err(error) => return Err(failed(format!("cannot upload `{name}`"), &error)),
                },
                () = connection.violations.refused(mark, &purge) => Some(format!("the server does not allow this account to publish to `{purge}`")),
            };
            match leftover {
                None => Ok(1),
                Some(why) => Err(BackendError::with_code("mutation.partial", format!("`{name}` was uploaded, but the chunks of the version it replaces remain in the store: {why}"))),
            }
        }
        "object_delete" => {
            let store = crate::objects::open_store(connection, bucket_name(object(request, "store")?, "store")?).await.map_err(as_mutation)?;
            let name = exact("name").ok_or_else(|| bad("`name` names the object"))?;
            store.delete(name).await.map_err(|error| failed(format!("cannot delete `{name}`"), &error))?;
            Ok(1)
        }
        "object_create_store" => {
            let name = bucket_name(object(request, "store")?, "store")?;
            let config = config_of(request).cloned().unwrap_or_default();
            settings_are(&config, &["description", "max_age_secs", "max_bytes", "storage", "replicas", "compression"])?;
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
            jetstream::new(connection.client.clone()).create_object_store(settings).await.map_err(|error| failed(format!("cannot create the object store `{name}`"), &error))?;
            Ok(1)
        }
        "object_delete_store" => {
            let name = bucket_name(object(request, "store")?, "store")?;
            jetstream::new(connection.client.clone()).delete_object_store(name).await.map_err(|error| failed(format!("cannot delete the object store `{name}`"), &error))?;
            Ok(1)
        }
        _ => unreachable!("every kind of KINDS is handled above"),
    }
}

fn may_have_been_applied(what: String) -> BackendError {
    BackendError::with_code("operation.timeout", format!("{what}; the change may have been applied"))
}

/// A change that failed. With no answer from the server nothing says whether it was applied.
fn failed(what: String, error: &(dyn std::error::Error + 'static)) -> BackendError {
    if js::unanswered(error) {
        may_have_been_applied(format!("{what}: no answer from the server ({error})"))
    } else {
        bad(format!("{what}: {error}"))
    }
}

/// A failure of the API in the words of a mutation.
fn as_mutation(error: BackendError) -> BackendError {
    let code = match error.code.as_deref() {
        Some(code) if code.starts_with("mutation.") => return error,
        Some("query.not_found") => "mutation.not_found",
        Some("query.bad_request") => "mutation.bad_request",
        Some("query.permission_denied") => "mutation.permission_denied",
        // A change that got no answer is not one to send again.
        Some("operation.timeout") if error.message.ends_with("may have been applied") => return error,
        Some("operation.timeout") => return may_have_been_applied(error.message),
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
        .map_err(|error| failed(format!("cannot publish to `{subject}`"), &error))?;
        let ack = ack.await.map_err(|error| failed(format!("no stream stored `{subject}`"), &error))?;
        // The stream already had a message with this `Nats-Msg-Id` and kept it instead.
        return Ok(u64::from(!ack.duplicate));
    }
    let client = &connection.client;
    let mark = connection.violations.mark();
    let sent = match (headers, reply) {
        (Some(headers), Some(reply)) => client.publish_with_reply_and_headers(subject.to_owned(), reply.to_owned(), headers, data.into()).await,
        (Some(headers), None) => client.publish_with_headers(subject.to_owned(), headers, data.into()).await,
        (None, Some(reply)) => client.publish_with_reply(subject.to_owned(), reply.to_owned(), data.into()).await,
        (None, None) => client.publish(subject.to_owned(), data.into()).await,
    };
    sent.map_err(|error| failed(format!("cannot publish to `{subject}`"), &error))?;
    client.flush().await.map_err(|error| failed(format!("cannot publish to `{subject}`"), &error))?;
    // Core NATS answers a publish with nothing but a refusal: wait for what the server has to say about it.
    let answered = connection.violations.round_trip(client).await;
    match connection.violations.published(mark, |refused| refused == subject || Some(refused) == reply) {
        Some(refused) => Err(denied("mutation", "publish to", &refused)),
        None if !answered => Err(may_have_been_applied(format!("`{subject}` was sent, but the server did not answer"))),
        None => Ok(1),
    }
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
    fn a_parameter_that_is_not_the_changes_or_not_valid_is_refused() {
        for (kind, payload) in [
            ("stream_purge", json!({"keep": "100"})),
            ("stream_purge", json!({"seq": "50"})),
            ("stream_purge", json!({"seq": 0})),
            ("stream_purge", json!({"keep": 0})),
            ("stream_purge", json!({"keep": -1})),
            ("stream_purge", json!({"keep": null})),
            ("stream_purge", json!({"subject": ""})),
            ("stream_purge", json!({"subject": "  "})),
            ("stream_purge", json!({"subject": ["a"]})),
            ("stream_purge", json!({"filter": "a"})),
            ("stream_purge", json!({"seq": 5, "keep": 5})),
            ("stream_purge", json!([])),
            ("stream_delete", json!({"subject": "a"})),
            ("stream_delete_message", json!({"seq": "5"})),
            ("kv_put", json!({"key": "a", "data": "x", "revision": "5"})),
            ("kv_put", json!({"key": "a", "data": "x", "revision": 0})),
            ("kv_put", json!({"key": "a", "data_base64": 5})),
            ("kv_put", json!({"key": "a", "data": "x", "data_base64": "eA=="})),
            ("kv_put", json!({"key": "a", "data": null})),
            ("kv_put", json!({"key": "a"})),
            ("kv_put", json!({"key": "a", "revision": 3})),
            ("kv_put", Value::Null),
            ("kv_delete", json!({"key": "a", "revision": 5})),
            ("kv_purge", json!({"keys": "a"})),
            ("kv_delete_bucket", json!({"key": "a"})),
            ("consumer_delete", json!({"name": 5})),
            ("object_delete", json!({"name": ""})),
            ("publish", json!({"subject": "a", "jetstream": "true"})),
            ("publish", json!({"subject": "a", "headers": "A: 1"})),
            ("publish", json!({"subject": "a", "reply": ""})),
        ] {
            assert!(checked(kind, &payload).is_err(), "{kind} {payload}");
        }
        for (kind, payload) in [
            ("stream_delete", json!({})),
            ("stream_delete", Value::Null),
            ("stream_purge", json!({"subject": "a.>", "keep": 1})),
            ("kv_put", json!({"key": "a", "data": {"n": 1}, "revision": 7})),
            ("kv_put", json!({"key": "a", "data": ""})),
            ("publish", json!({"subject": "a", "data": "", "jetstream": false, "headers": {}})),
            ("object_put", json!({"name": "a", "source": "/x", "description": ""})),
        ] {
            assert!(checked(kind, &payload).is_ok(), "{kind} {payload}");
        }
        let config = |value: Value| value.as_object().unwrap().clone();
        assert!(settings_are(&config(json!({"history": 5, "storage": "file"})), &["history", "storage"]).is_ok());
        for bad in [json!({"histroy": 5}), json!({"history": "5"}), json!({"storage": 1}), json!({"history": null})] {
            assert!(settings_are(&config(bad.clone()), &["history", "storage"]).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_configuration_cannot_send_messages_to_the_servers_own_apis() {
        let check = |value: Value| server_config(value.as_object().unwrap());
        for dest in ["$JS.API.STREAM.DELETE.orders", "$KV.cfg.k", "$O.files.M.x", "$SYS.REQ.SERVER.PING", "$JS", "*.API.x", ">", "{{wildcard(1)}}.API.x", "$1.API.x", "$1.x", "$custom.x"] {
            assert!(check(json!({"republish": {"src": "a.>", "dest": dest}})).is_err(), "{dest}");
        }
        for dest in ["$JS.API.STREAM.DELETE.orders", "$KV.cfg.k", "a.*", "a b"] {
            assert!(check(json!({"deliver_subject": dest})).is_err(), "{dest}");
        }
        // The server reads `Republish` and `DEST` as the fields they are.
        assert!(check(json!({"Republish": {"dest": "$JS.API.x"}})).is_err());
        assert!(check(json!({"republish": {"Dest": "$JS.API.x"}})).is_err());
        assert!(check(json!({"Deliver_Subject": "$JS.API.x"})).is_err());
        assert!(check(json!({"deliver_\u{17f}ubject": "$JS.API.x"})).is_err());
        assert!(check(json!({"republish": {"src": "a.>", "dest": "copy.a.>"}, "deliver_subject": "push.a", "metadata": {"Any Key": "x"}})).is_ok());
    }

    #[test]
    fn a_change_with_no_answer_may_have_been_applied_and_is_not_retried() {
        let timed_out = std::io::Error::other("request timed out: no responses");
        let error = failed("cannot write `a`".into(), &timed_out);
        assert_eq!(error.code.as_deref(), Some("operation.timeout"));
        assert!(error.message.contains("may have been applied") && !error.retryable, "{}", error.message);
        let refused = failed("cannot write `a`".into(), &std::io::Error::other("wrong last sequence"));
        assert_eq!(refused.code.as_deref(), Some("mutation.bad_request"));
        let api = as_mutation(BackendError::with_code("operation.timeout", "JetStream: no answer in time").retryable());
        assert!(api.message.contains("may have been applied") && !api.retryable, "{}", api.message);
    }

    #[test]
    fn every_kind_is_distinct() {
        let mut kinds = KINDS.to_vec();
        kinds.sort_unstable();
        kinds.dedup();
        assert_eq!(kinds.len(), KINDS.len());
    }
}
