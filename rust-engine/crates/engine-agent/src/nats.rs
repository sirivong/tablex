//! `nats_read` and `nats_write`: what each request asks of the NATS driver, and which changes are dangerous.
//!
//! A read is one of the driver's query kinds (`nats.messages`, `nats.kv_keys`, ...) and never changes the server: browsing reads
//! through an ephemeral consumer the driver deletes again. A change is one of the driver's mutation kinds; the ones that delete or
//! overwrite data (a purge, a delete, a stream update) are dangerous and need `dangerous: true`, then the user's approval. A file upload
//! and a download are not offered: they would read or write files of the machine the agent runs on.

use crate::error::AgentError;
use crate::tools::{NatsReadRequest, NatsWriteRequest};
use serde_json::{json, Map, Value};

/// A read, ready for the driver.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ReadPlan {
    pub kind: &'static str,
    pub object: Option<String>,
    pub payload: Value,
}

/// A change, ready for the driver.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WritePlan {
    pub kind: &'static str,
    pub object: Option<String>,
    pub payload: Value,
    /// Why the change is dangerous, when it is.
    pub dangerous: Option<String>,
    /// What the user is shown (the secrets of a request are never in it: there are none).
    pub shown: Value,
}

pub(crate) const READ_KINDS: [&str; 11] = ["info", "streams", "buckets", "stores", "stream_info", "consumers", "messages", "keys", "key", "key_history", "objects"];
pub(crate) const WRITE_KINDS: [&str; 16] = [
    "publish",
    "kv_put",
    "kv_delete",
    "kv_purge",
    "stream_create",
    "stream_update",
    "stream_delete",
    "stream_purge",
    "stream_delete_message",
    "consumer_create",
    "consumer_delete",
    "kv_create_bucket",
    "kv_delete_bucket",
    "object_delete",
    "object_create_store",
    "object_delete_store",
];

/// The most a name the tools pass on may be long.
const MAX_NAME: usize = 256;

fn invalid(message: impl Into<String>) -> AgentError {
    AgentError::invalid(message)
}

fn text<'a>(value: &'a Option<String>, what: &str, kind: &str) -> Result<&'a str, AgentError> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| invalid(format!("`{what}` is required for kind `{kind}`")))
}

/// A name that goes into a subject of the server's API: one token, as short as a name is.
fn name_of<'a>(value: &'a Option<String>, what: &str, kind: &str) -> Result<&'a str, AgentError> {
    let name = text(value, what, kind)?;
    if name.chars().count() > MAX_NAME || name.contains(|c: char| c.is_whitespace() || c.is_control() || matches!(c, '.' | '*' | '>' | '/' | '\\' | '$')) {
        return Err(invalid(format!("`{what}` must be one name: no spaces, dots, wildcards or slashes, at most {MAX_NAME} characters")));
    }
    Ok(name)
}

/// A subject of a message: tokens with dots, wildcards only where `wildcards` says.
fn subject_of(value: &str, wildcards: bool, what: &str) -> Result<String, AgentError> {
    let subject = value.trim();
    if subject.is_empty()
        || subject.chars().count() > MAX_NAME
        || subject.contains(|c: char| c.is_whitespace() || c.is_control())
        || subject.starts_with('.')
        || subject.ends_with('.')
        || subject.contains("..")
    {
        return Err(invalid(format!("`{what}` is not a valid subject")));
    }
    if !wildcards && subject.split('.').any(|token| token == "*" || token == ">") {
        return Err(invalid(format!("`{what}` names one subject: wildcards are for reading")));
    }
    // The server's own APIs (`$JS.API.STREAM.DELETE.orders` deletes a stream): a message to one is a change the typed kinds make, with
    // their own `dangerous` and approval.
    if !wildcards && ["$JS.", "$KV.", "$O.", "$SYS."].iter().any(|prefix| subject.starts_with(prefix) || subject == prefix.trim_end_matches('.')) {
        return Err(invalid(format!("`{what}` is one of the server's own subjects (`$JS.`, `$KV.`, `$O.`, `$SYS.`): use the kind of change that does what you mean (stream_delete, kv_purge, ...)")));
    }
    Ok(subject.to_owned())
}

fn check_limit(limit: Option<usize>) -> Result<(), AgentError> {
    match limit {
        Some(0) => Err(invalid("`limit` must be at least 1")),
        _ => Ok(()),
    }
}

pub(crate) fn read_plan(request: &NatsReadRequest) -> Result<ReadPlan, AgentError> {
    check_limit(request.limit)?;
    let kind = request.kind.as_str();
    let plan = |driver: &'static str, object: Option<String>, payload: Value| ReadPlan { kind: driver, object, payload };
    Ok(match kind {
        "info" => plan("nats.info", None, json!({})),
        "streams" => plan("nats.streams", None, json!({"scope": "streams"})),
        "buckets" => plan("nats.streams", None, json!({"scope": "kv"})),
        "stores" => plan("nats.streams", None, json!({"scope": "objects"})),
        "stream_info" => plan("nats.stream_info", Some(name_of(&request.name, "name", kind)?.to_owned()), json!({})),
        "consumers" => plan("nats.consumers", Some(name_of(&request.name, "name", kind)?.to_owned()), json!({})),
        "objects" => plan("nats.objects", Some(name_of(&request.name, "name", kind)?.to_owned()), json!({})),
        "messages" => {
            let stream = name_of(&request.name, "name", kind)?.to_owned();
            let mut payload = Map::new();
            match request.start.as_deref().unwrap_or("last") {
                "last" => {
                    payload.insert("start".into(), json!("last"));
                    if let Some(before) = request.before_seq {
                        payload.insert("before_seq".into(), json!(before));
                    }
                }
                "first" => {
                    payload.insert("start".into(), json!("first"));
                }
                "seq" => {
                    let seq = request.seq.filter(|seq| *seq > 0).ok_or_else(|| invalid("`seq` (1 or more) is required with `start` seq"))?;
                    payload.insert("start".into(), json!("seq"));
                    payload.insert("seq".into(), json!(seq));
                }
                "time" => {
                    let time = text(&request.time, "time", "messages")?;
                    payload.insert("start".into(), json!("time"));
                    payload.insert("time".into(), json!(time));
                }
                other => return Err(invalid(format!("`start` is last, first, seq or time, not `{other}`"))),
            }
            if let Some(subject) = &request.subject {
                payload.insert("subject".into(), json!(subject_of(subject, true, "subject")?));
            }
            plan("nats.messages", Some(stream), Value::Object(payload))
        }
        "keys" => {
            let bucket = name_of(&request.name, "name", kind)?.to_owned();
            let mut payload = Map::new();
            if let Some(pattern) = &request.subject {
                payload.insert("filter".into(), json!(subject_of(pattern, true, "subject")?));
            }
            if request.include_deleted == Some(true) {
                payload.insert("include_deleted".into(), json!(true));
            }
            plan("nats.kv_keys", Some(bucket), Value::Object(payload))
        }
        "key" => {
            let bucket = name_of(&request.name, "name", kind)?.to_owned();
            let key = subject_of(text(&request.key, "key", kind)?, false, "key")?;
            plan("nats.kv_keys", Some(bucket), json!({"filter": key, "include_deleted": true}))
        }
        "key_history" => {
            let bucket = name_of(&request.name, "name", kind)?.to_owned();
            let key = subject_of(text(&request.key, "key", kind)?, false, "key")?;
            plan("nats.kv_history", Some(bucket), json!({"key": key}))
        }
        other => return Err(invalid(format!("unknown `kind` `{other}`: it is one of {}", READ_KINDS.join(", ")))),
    })
}

fn dangerous_reason(kind: &str, name: &str) -> Option<String> {
    Some(match kind {
        "kv_delete" => format!("marks a key of the bucket {name} as deleted"),
        "kv_purge" => format!("removes a key of the bucket {name} with its whole history"),
        "stream_purge" => format!("removes messages of the stream {name}"),
        "stream_delete_message" => format!("removes a message of the stream {name}"),
        "stream_delete" => format!("deletes the stream {name} with its messages and consumers"),
        "stream_update" => format!("changes the configuration of the stream {name}, which can discard messages (its limits)"),
        "consumer_delete" => format!("deletes a consumer of the stream {name}"),
        "kv_delete_bucket" => format!("deletes the bucket {name} with every key"),
        "object_delete" => format!("deletes an object of the store {name}"),
        "object_delete_store" => format!("deletes the object store {name} with every object"),
        _ => return None,
    })
}

pub(crate) fn write_plan(request: &NatsWriteRequest) -> Result<WritePlan, AgentError> {
    let kind = request.kind.as_str();
    let canonical = WRITE_KINDS.iter().copied().find(|candidate| *candidate == kind).ok_or_else(|| invalid(format!("unknown `kind` `{kind}`: it is one of {}", WRITE_KINDS.join(", "))))?;
    let config = |what: &str| -> Result<Value, AgentError> {
        request.config.clone().map(Value::Object).ok_or_else(|| invalid(format!("`config` is required for kind `{what}`")))
    };
    let (object, payload): (Option<String>, Value) = match canonical {
        "publish" => {
            let subject = subject_of(text(&request.subject, "subject", kind)?, false, "subject")?;
            let mut payload = json!({"subject": subject, "data": request.data.clone().unwrap_or_default()});
            if let Some(headers) = &request.headers {
                // On a stream's subject this header deletes messages: that is `stream_purge`, with its own `dangerous` and approval.
                if headers.keys().any(|name| name.eq_ignore_ascii_case("Nats-Rollup")) {
                    return Err(invalid("the `Nats-Rollup` header deletes the messages of a stream: use kind `stream_purge`".to_owned()));
                }
                payload["headers"] = Value::Object(headers.clone());
            }
            if request.jetstream == Some(true) {
                payload["jetstream"] = json!(true);
            }
            (None, payload)
        }
        "kv_put" => {
            let key = subject_of(text(&request.key, "key", kind)?, false, "key")?;
            (Some(name_of(&request.name, "name", kind)?.to_owned()), json!({"key": key, "data": request.data.clone().unwrap_or_default()}))
        }
        "kv_delete" | "kv_purge" => {
            let key = subject_of(text(&request.key, "key", kind)?, false, "key")?;
            (Some(name_of(&request.name, "name", kind)?.to_owned()), json!({"key": key}))
        }
        "stream_create" | "stream_update" => (Some(name_of(&request.name, "name", kind)?.to_owned()), json!({"config": config(canonical)?})),
        "stream_delete" | "kv_delete_bucket" | "object_delete_store" => (Some(name_of(&request.name, "name", kind)?.to_owned()), json!({})),
        "stream_purge" => {
            let mut payload = json!({});
            if let Some(subject) = &request.subject {
                payload["subject"] = json!(subject_of(subject, true, "subject")?);
            }
            (Some(name_of(&request.name, "name", kind)?.to_owned()), payload)
        }
        "stream_delete_message" => {
            let seq = request.seq.filter(|seq| *seq > 0).ok_or_else(|| invalid("`seq` (1 or more) is required for kind `stream_delete_message`"))?;
            (Some(name_of(&request.name, "name", kind)?.to_owned()), json!({"seq": seq}))
        }
        "consumer_create" => (Some(name_of(&request.name, "name", kind)?.to_owned()), json!({"config": config(canonical)?})),
        "consumer_delete" => {
            let consumer = name_of(&request.item, "item", kind)?;
            (Some(name_of(&request.name, "name", kind)?.to_owned()), json!({"name": consumer}))
        }
        "kv_create_bucket" | "object_create_store" => (Some(name_of(&request.name, "name", kind)?.to_owned()), json!({"config": request.config.clone().map_or_else(|| json!({}), Value::Object)})),
        "object_delete" => {
            let object = text(&request.item, "item", kind)?;
            (Some(name_of(&request.name, "name", kind)?.to_owned()), json!({"name": object}))
        }
        _ => unreachable!("every kind of WRITE_KINDS is handled above"),
    };
    let dangerous = dangerous_reason(canonical, object.as_deref().unwrap_or_default());
    if dangerous.is_some() && request.dangerous != Some(true) {
        return Err(invalid(format!(
            "`{kind}` deletes or overwrites data: send it with `dangerous: true` (the user is then asked to approve it)"
        )));
    }
    let shown = json!({"change": canonical, "target": object, "details": payload});
    Ok(WritePlan { kind: canonical, object, payload, dangerous, shown })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(kind: &str) -> NatsReadRequest {
        NatsReadRequest { connection_id: "c".into(), kind: kind.into(), name: None, subject: None, key: None, start: None, seq: None, time: None, before_seq: None, include_deleted: None, limit: None }
    }

    fn write(kind: &str) -> NatsWriteRequest {
        NatsWriteRequest { connection_id: "c".into(), kind: kind.into(), name: None, subject: None, key: None, data: None, headers: None, seq: None, item: None, config: None, jetstream: None, dangerous: None }
    }

    #[test]
    fn every_read_kind_has_a_plan_and_asks_for_what_it_needs() {
        let named = |kind: &str| NatsReadRequest { name: Some("orders".into()), key: Some("app.name".into()), ..read(kind) };
        for kind in READ_KINDS {
            assert!(read_plan(&named(kind)).is_ok(), "{kind}");
        }
        assert!(read_plan(&read("stream_info")).is_err() && read_plan(&read("bogus")).is_err());
        assert_eq!(read_plan(&read("buckets")).unwrap().payload, json!({"scope": "kv"}));
        let messages = NatsReadRequest { name: Some("orders".into()), subject: Some("orders.*".into()), before_seq: Some(40), ..read("messages") };
        assert_eq!(read_plan(&messages).unwrap(), ReadPlan { kind: "nats.messages", object: Some("orders".into()), payload: json!({"start": "last", "before_seq": 40, "subject": "orders.*"}) });
        let from_seq = NatsReadRequest { name: Some("orders".into()), start: Some("seq".into()), ..read("messages") };
        assert!(read_plan(&from_seq).is_err(), "a sequence start needs its sequence");
        let key = NatsReadRequest { name: Some("cfg".into()), key: Some("app.*".into()), ..read("key") };
        assert!(read_plan(&key).is_err(), "a key is one name, not a pattern");
        assert!(read_plan(&NatsReadRequest { name: Some("a.b".into()), ..read("consumers") }).is_err(), "a name is one token");
        assert!(read_plan(&NatsReadRequest { limit: Some(0), ..read("info") }).is_err());
    }

    #[test]
    fn a_change_that_deletes_needs_dangerous_and_one_that_adds_does_not() {
        let delete = NatsWriteRequest { name: Some("orders".into()), seq: Some(3), ..write("stream_delete_message") };
        assert!(write_plan(&delete).unwrap_err().to_string().contains("dangerous"));
        let allowed = NatsWriteRequest { dangerous: Some(true), ..delete };
        let plan = write_plan(&allowed).unwrap();
        assert_eq!((plan.kind, plan.payload.clone()), ("stream_delete_message", json!({"seq": 3})));
        assert!(plan.dangerous.unwrap().contains("orders"));
        let publish = NatsWriteRequest { subject: Some("orders.new".into()), data: Some("{}".into()), jetstream: Some(true), ..write("publish") };
        let plan = write_plan(&publish).unwrap();
        assert_eq!((plan.dangerous, plan.object, plan.payload), (None, None, json!({"subject": "orders.new", "data": "{}", "jetstream": true})));
        assert!(write_plan(&NatsWriteRequest { subject: Some("orders.*".into()), ..write("publish") }).is_err(), "a message goes to one subject");
        let rollup = write_plan(&NatsWriteRequest { subject: Some("orders.x".into()), headers: serde_json::from_value(json!({"nats-rollup": "all"})).ok(), dangerous: Some(true), ..write("publish") });
        assert!(rollup.unwrap_err().to_string().contains("stream_purge"), "a rollup is a purge");
        for api in ["$JS.API.STREAM.DELETE.orders", "$KV.cfg.k", "$O.files.M.x", "$SYS.REQ.SERVER.PING", "$JS.ACK.x.y"] {
            let refused = write_plan(&NatsWriteRequest { subject: Some(api.into()), data: Some("{}".into()), dangerous: Some(true), ..write("publish") });
            assert!(refused.unwrap_err().to_string().contains("own subjects"), "{api}: even with `dangerous`");
        }
        let put = NatsWriteRequest { name: Some("cfg".into()), key: Some("app.name".into()), data: Some("x".into()), ..write("kv_put") };
        assert_eq!(write_plan(&put).unwrap().payload, json!({"key": "app.name", "data": "x"}));
        for kind in ["kv_delete", "kv_purge", "stream_delete", "stream_purge", "stream_update", "consumer_delete", "kv_delete_bucket", "object_delete", "object_delete_store"] {
            let request = NatsWriteRequest { name: Some("n".into()), key: Some("k".into()), item: Some("i".into()), config: Some(Map::new()), ..write(kind) };
            assert!(write_plan(&request).is_err(), "{kind} without `dangerous`");
            assert!(write_plan(&NatsWriteRequest { dangerous: Some(true), ..request }).unwrap().dangerous.is_some(), "{kind}");
        }
        assert!(write_plan(&write("bogus")).is_err());
        assert!(write_plan(&NatsWriteRequest { name: Some("s".into()), ..write("stream_create") }).is_err(), "a stream needs its configuration");
    }

    #[test]
    fn every_write_kind_is_one_the_driver_has_a_token_for() {
        for kind in WRITE_KINDS {
            assert!(!kind.is_empty() && kind.chars().all(|c| c.is_ascii_lowercase() || c == '_'), "{kind}");
        }
        let mut sorted = WRITE_KINDS.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), WRITE_KINDS.len());
    }
}
