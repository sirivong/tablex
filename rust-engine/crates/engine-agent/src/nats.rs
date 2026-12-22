//! `nats_read` and `nats_write`: what each request asks of the NATS driver, and which changes are dangerous.
//!
//! A read is one of the driver's query kinds (`nats.messages`, `nats.kv_keys`, ...) and never changes the server: browsing reads
//! through an ephemeral consumer the driver deletes again. A change is one of the driver's mutation kinds; the ones that delete or
//! overwrite data (a purge, a delete, a stream update) are dangerous and need `dangerous: true`, then the user's approval, as do a new
//! stream that copies from others or republishes and a new consumer that sends messages to a subject. A field a kind does not use is refused, never skipped: an ignored one can turn a narrow
//! request into a wide one. A file upload and a download are not offered: they would read or write files of the machine the agent runs on.

use crate::error::AgentError;
use crate::tools::{NatsReadRequest, NatsWriteRequest};
use serde::Serialize;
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

/// The server's own APIs: JetStream, the Key-Value and Object stores and the system account.
const SERVER_SUBJECTS: [&str; 4] = ["$JS.", "$KV.", "$O.", "$SYS."];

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

fn server_subject(subject: &str) -> bool {
    SERVER_SUBJECTS.iter().any(|prefix| subject.starts_with(prefix) || subject == prefix.trim_end_matches('.'))
}

/// Refuses what `request` gives that its kind does not use. A `false` flag says nothing and is let through.
fn refuse_unused(request: &impl Serialize, kind: &str, used: &[&str]) -> Result<(), AgentError> {
    let Ok(Value::Object(given)) = serde_json::to_value(request) else {
        return Err(AgentError::Internal("the request cannot be read back".into()));
    };
    let unused = given.iter().find(|(field, value)| {
        !matches!(field.as_str(), "connection_id" | "kind" | "dangerous" | "limit") && !used.contains(&field.as_str()) && **value != Value::Bool(false)
    });
    match unused {
        Some((field, _)) => Err(invalid(format!("`{field}` is not used by kind `{kind}` here: leave it out"))),
        None => Ok(()),
    }
}

/// A sequence number or a count: 1 or more when it is given.
fn counted(value: Option<u64>, what: &str) -> Result<Option<u64>, AgentError> {
    match value {
        Some(0) => Err(invalid(format!("`{what}` must be 1 or more"))),
        value => Ok(value),
    }
}

/// The server reads a configuration's field names whatever their case, so only lowercase ones are taken; and it may not be told to
/// send stored messages to its own APIs, where each would be carried out as a request. The driver checks the same.
fn check_config(config: &Map<String, Value>) -> Result<(), AgentError> {
    let lowercase = |object: &Map<String, Value>| match object.keys().find(|name| !name.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')) {
        Some(name) => Err(invalid(format!("`{name}` is not a field of a configuration (they are written in lowercase, as `max_msgs`)"))),
        None => Ok(()),
    };
    lowercase(config)?;
    if let Some(to) = config.get("deliver_subject").and_then(Value::as_str) {
        subject_of(to, false, "config.deliver_subject")?;
    }
    if let Some(republish) = config.get("republish").and_then(Value::as_object) {
        lowercase(republish)?;
        if let Some(to) = republish.get("dest").and_then(Value::as_str) {
            let first = to.split('.').next().unwrap_or_default();
            // `$1` is the old form of `{{wildcard(1)}}`, and every subject of the server's own starts with `$`.
            if first.trim().starts_with('$') || first == "*" || first == ">" || first.contains("{{") {
                return Err(invalid("`config.republish.dest` starts with a fixed token, not a wildcard, a mapping or a `$`"));
            }
        }
    }
    Ok(())
}

/// Whether a stream's configuration brings messages in from other streams or sends its own on.
fn moves_messages(config: &Value) -> bool {
    ["mirror", "sources", "republish"].iter().any(|field| config.get(field).is_some_and(|value| !value.is_null() && value.as_array().is_none_or(|list| !list.is_empty())))
}

/// The subject a push consumer's configuration sends the stored messages to.
fn delivers_to(config: &Value) -> Option<&str> {
    config.get("deliver_subject").and_then(Value::as_str).filter(|subject| !subject.is_empty())
}

/// A name that goes into a subject of the server's API: one token, as short as a name is.
fn name_of<'a>(value: &'a Option<String>, what: &str, kind: &str) -> Result<&'a str, AgentError> {
    let name = text(value, what, kind)?;
    if name.chars().count() > MAX_NAME || name.contains(|c: char| c.is_whitespace() || c.is_control() || matches!(c, '.' | '*' | '>' | '/' | '\\')) {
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
    if !wildcards && server_subject(subject) {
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
    let start = request.start.as_deref().unwrap_or("last");
    let read = match kind {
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
            match start {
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
                    let time = match &request.time {
                        Some(Value::String(text)) if !text.trim().is_empty() => json!(text.trim()),
                        Some(Value::Number(millis)) if millis.is_i64() => json!(millis),
                        _ => return Err(invalid("`time` (RFC 3339 or unix milliseconds) is required with `start` time")),
                    };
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
            if let Some(after) = request.after_seq {
                payload.insert("after_seq".into(), json!(after));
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
    };
    let used: &[&str] = match (kind, start) {
        ("info" | "streams" | "buckets" | "stores", _) => &[],
        ("stream_info" | "consumers" | "objects", _) => &["name"],
        ("messages", "seq") => &["name", "subject", "start", "seq"],
        ("messages", "time") => &["name", "subject", "start", "time"],
        ("messages", "first") => &["name", "subject", "start"],
        ("messages", _) => &["name", "subject", "start", "before_seq"],
        ("keys", _) => &["name", "subject", "include_deleted", "after_seq"],
        // One key: its deleted state is always shown.
        ("key", _) => &["name", "key", "include_deleted"],
        _ => &["name", "key"],
    };
    refuse_unused(request, kind, used)?;
    Ok(read)
}

/// Why a change is dangerous, saying exactly what it affects: what the user is asked about.
fn dangerous_reason(kind: &str, name: &str, payload: &Value) -> Option<String> {
    // What the request names, as one line: a control character cannot redraw the question.
    let shown = |field: &str| payload[field].as_str().unwrap_or_default().chars().take(MAX_NAME).flat_map(char::escape_debug).collect::<String>();
    Some(match kind {
        "kv_delete" => format!("marks the key {} of the bucket {name} as deleted", shown("key")),
        "kv_purge" => format!("removes the key {} of the bucket {name} with its whole history", shown("key")),
        "stream_purge" => {
            let which = if payload["subject"].is_string() { format!("the messages of subject {}", shown("subject")) } else { "every message".into() };
            match (payload["seq"].as_u64(), payload["keep"].as_u64()) {
                (Some(seq), _) => format!("removes {which} below sequence {seq} from the stream {name}"),
                (None, Some(keep)) => format!("removes {which} from the stream {name}, keeping only the newest {keep}"),
                (None, None) => format!("removes {which} of the stream {name}"),
            }
        }
        "stream_delete_message" => format!("removes message {} of the stream {name}", payload["seq"]),
        "stream_delete" => format!("deletes the stream {name} with its messages and consumers"),
        "stream_update" => format!("changes the configuration of the stream {name}, which can discard messages (its limits)"),
        "stream_create" if moves_messages(&payload["config"]) => {
            format!("creates the stream {name}, which copies messages from other streams or republishes its own to other subjects")
        }
        "consumer_create" => {
            let to = delivers_to(&payload["config"])?.chars().take(MAX_NAME).flat_map(char::escape_debug).collect::<String>();
            format!("creates a consumer of the stream {name} that sends its messages to the subject {to}")
        }
        "consumer_delete" => format!("deletes the consumer {} of the stream {name}", shown("name")),
        "kv_delete_bucket" => format!("deletes the bucket {name} with every key"),
        "object_delete" => format!("deletes the object {} of the store {name}", shown("name")),
        "object_delete_store" => format!("deletes the object store {name} with every object"),
        _ => return None,
    })
}

pub(crate) fn write_plan(request: &NatsWriteRequest) -> Result<WritePlan, AgentError> {
    let kind = request.kind.as_str();
    let canonical = WRITE_KINDS.iter().copied().find(|candidate| *candidate == kind).ok_or_else(|| invalid(format!("unknown `kind` `{kind}`: it is one of {}", WRITE_KINDS.join(", "))))?;
    let used: &[&str] = match canonical {
        "publish" => &["subject", "data", "headers", "jetstream"],
        "kv_put" => &["name", "key", "data", "revision"],
        "kv_delete" | "kv_purge" => &["name", "key"],
        "stream_create" | "stream_update" | "consumer_create" | "kv_create_bucket" | "object_create_store" => &["name", "config"],
        "stream_purge" => &["name", "subject", "seq", "keep"],
        "stream_delete_message" => &["name", "seq"],
        "consumer_delete" | "object_delete" => &["name", "item"],
        _ => &["name"],
    };
    refuse_unused(request, canonical, used)?;
    let config = |what: &str| -> Result<Value, AgentError> {
        let config = request.config.as_ref().ok_or_else(|| invalid(format!("`config` is required for kind `{what}`")))?;
        check_config(config)?;
        Ok(Value::Object(config.clone()))
    };
    let (object, payload): (Option<String>, Value) = match canonical {
        "publish" => {
            let subject = subject_of(text(&request.subject, "subject", kind)?, false, "subject")?;
            let mut payload = json!({"subject": subject, "data": request.data.clone().unwrap_or_default()});
            if let Some(headers) = &request.headers {
                // On a stream's subject this header deletes messages: that is `stream_purge`, with its own `dangerous` and approval.
                if headers.keys().any(|name| name.eq_ignore_ascii_case("Nats-Rollup") || name.eq_ignore_ascii_case("Nats-Schedule-Rollup")) {
                    return Err(invalid("the `Nats-Rollup` and `Nats-Schedule-Rollup` headers delete the messages of a stream: use kind `stream_purge`".to_owned()));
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
            // With no value the key would be overwritten by an empty one: that is asked for in so many words.
            let data = request.data.clone().ok_or_else(|| invalid("`data` is required for kind `kv_put` (an empty text writes an empty value)"))?;
            let mut payload = json!({"key": key, "data": data});
            if let Some(revision) = counted(request.revision, "revision")? {
                payload["revision"] = json!(revision);
            }
            (Some(name_of(&request.name, "name", kind)?.to_owned()), payload)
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
            let (seq, keep) = (counted(request.seq, "seq")?, counted(request.keep, "keep")?);
            if seq.is_some() && keep.is_some() {
                return Err(invalid("`seq` and `keep` do not go together"));
            }
            if let Some(seq) = seq {
                payload["seq"] = json!(seq);
            }
            if let Some(keep) = keep {
                payload["keep"] = json!(keep);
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
    let dangerous = dangerous_reason(canonical, object.as_deref().unwrap_or_default(), &payload);
    if dangerous.is_some() && request.dangerous != Some(true) {
        return Err(invalid(format!(
            "`{kind}` deletes, overwrites or moves data: send it with `dangerous: true` (the user is then asked to approve it)"
        )));
    }
    let shown = json!({"change": canonical, "target": object, "details": payload});
    Ok(WritePlan { kind: canonical, object, payload, dangerous, shown })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(kind: &str) -> NatsReadRequest {
        NatsReadRequest { connection_id: "c".into(), kind: kind.into(), name: None, subject: None, key: None, start: None, seq: None, time: None, before_seq: None, include_deleted: None, after_seq: None, limit: None }
    }

    fn write(kind: &str) -> NatsWriteRequest {
        NatsWriteRequest { connection_id: "c".into(), kind: kind.into(), name: None, subject: None, key: None, data: None, headers: None, seq: None, keep: None, revision: None, item: None, config: None, jetstream: None, dangerous: None }
    }

    #[test]
    fn every_read_kind_has_a_plan_and_asks_for_what_it_needs() {
        for kind in READ_KINDS {
            let mut request = read(kind);
            if !matches!(kind, "info" | "streams" | "buckets" | "stores") {
                request.name = Some("orders".into());
            }
            if matches!(kind, "key" | "key_history") {
                request.key = Some("app.name".into());
            }
            assert!(read_plan(&request).is_ok(), "{kind}");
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
    fn a_read_refuses_what_it_would_ignore() {
        let orders = |kind: &str| NatsReadRequest { name: Some("orders".into()), ..read(kind) };
        for request in [
            NatsReadRequest { seq: Some(5), ..orders("messages") },
            NatsReadRequest { start: Some("first".into()), before_seq: Some(5), ..orders("messages") },
            NatsReadRequest { time: Some(json!(0)), ..orders("messages") },
            NatsReadRequest { after_seq: Some(5), ..orders("messages") },
            NatsReadRequest { before_seq: Some(5), ..orders("keys") },
            NatsReadRequest { key: Some("a".into()), ..orders("keys") },
            NatsReadRequest { name: Some("orders".into()), ..read("streams") },
            NatsReadRequest { subject: Some("a".into()), ..orders("stream_info") },
        ] {
            let error = read_plan(&request).unwrap_err().to_string();
            assert!(error.contains("not used"), "{request:?}: {error}");
        }
        let keys = NatsReadRequest { after_seq: Some(40), include_deleted: Some(false), ..orders("keys") };
        assert_eq!(read_plan(&keys).unwrap().payload, json!({"after_seq": 40}));
        for time in [json!("2024-05-01T12:00:00Z"), json!(1_714_564_800_000i64), json!("1714564800000")] {
            let request = NatsReadRequest { start: Some("time".into()), time: Some(time.clone()), ..orders("messages") };
            assert_eq!(read_plan(&request).unwrap().payload, json!({"start": "time", "time": time}));
        }
        for time in [json!(true), json!(""), json!(1.5)] {
            assert!(read_plan(&NatsReadRequest { start: Some("time".into()), time: Some(time), ..orders("messages") }).is_err());
        }
        assert!(read_plan(&NatsReadRequest { name: Some("$MQTT_msgs".into()), ..read("stream_info") }).is_ok());
    }

    #[test]
    fn a_change_refuses_what_it_would_ignore_and_says_what_it_affects() {
        let purge = || NatsWriteRequest { name: Some("orders".into()), dangerous: Some(true), ..write("stream_purge") };
        for (request, payload, words) in [
            (purge(), json!({}), "every message of the stream orders"),
            (NatsWriteRequest { seq: Some(1000), ..purge() }, json!({"seq": 1000}), "every message below sequence 1000"),
            (NatsWriteRequest { keep: Some(10), ..purge() }, json!({"keep": 10}), "keeping only the newest 10"),
            (NatsWriteRequest { subject: Some("orders.old".into()), keep: Some(2), ..purge() }, json!({"subject": "orders.old", "keep": 2}), "subject orders.old"),
        ] {
            let plan = write_plan(&request).unwrap();
            assert_eq!(plan.payload, payload);
            assert_eq!(plan.shown["details"], payload);
            let reason = plan.dangerous.unwrap();
            assert!(reason.contains(words), "{reason}");
        }
        for request in [
            NatsWriteRequest { seq: Some(0), ..purge() },
            NatsWriteRequest { keep: Some(0), ..purge() },
            NatsWriteRequest { seq: Some(5), keep: Some(5), ..purge() },
            NatsWriteRequest { key: Some("a".into()), ..purge() },
            NatsWriteRequest { data: Some("x".into()), ..purge() },
            NatsWriteRequest { keep: Some(1), ..write("stream_delete") },
            NatsWriteRequest { name: Some("cfg".into()), key: Some("a".into()), seq: Some(4), ..write("kv_put") },
            NatsWriteRequest { name: Some("cfg".into()), key: Some("a".into()), revision: Some(0), ..write("kv_put") },
            NatsWriteRequest { name: Some("orders".into()), subject: Some("orders.x".into()), ..write("publish") },
            NatsWriteRequest { name: Some("cfg".into()), key: Some("a".into()), ..write("kv_put") },
            NatsWriteRequest { subject: Some("a.b".into()), headers: serde_json::from_value(json!({"nats-schedule-rollup": "sub"})).ok(), ..write("publish") },
        ] {
            assert!(write_plan(&request).is_err(), "{request:?}");
        }
        let put = NatsWriteRequest { name: Some("cfg".into()), key: Some("a".into()), data: Some("x".into()), revision: Some(7), ..write("kv_put") };
        assert_eq!(write_plan(&put).unwrap().payload, json!({"key": "a", "data": "x", "revision": 7}));
        let empty = NatsWriteRequest { data: Some(String::new()), ..put };
        assert_eq!(write_plan(&empty).unwrap().payload["data"], "");
        let object = NatsWriteRequest { name: Some("files".into()), item: Some("a\nDELETE nothing".into()), dangerous: Some(true), ..write("object_delete") };
        assert!(!write_plan(&object).unwrap().dangerous.unwrap().contains('\n'));
    }

    #[test]
    fn a_stream_that_moves_messages_is_dangerous_and_never_into_the_servers_apis() {
        let with = |kind: &str, config: Value| NatsWriteRequest { name: Some("s".into()), config: config.as_object().cloned(), ..write(kind) };
        assert!(write_plan(&with("stream_create", json!({"subjects": ["a.>"]}))).unwrap().dangerous.is_none());
        assert!(write_plan(&with("stream_create", json!({"subjects": ["a.>"], "sources": []}))).unwrap().dangerous.is_none());
        for config in [json!({"mirror": {"name": "x"}}), json!({"sources": [{"name": "x"}]}), json!({"republish": {"src": "a.>", "dest": "b.>"}})] {
            let request = with("stream_create", config.clone());
            assert!(write_plan(&request).unwrap_err().to_string().contains("dangerous"), "{config}");
            assert!(write_plan(&NatsWriteRequest { dangerous: Some(true), ..request }).unwrap().dangerous.is_some(), "{config}");
        }
        for (kind, config) in [
            ("stream_create", json!({"republish": {"src": "a.>", "dest": "$JS.API.STREAM.DELETE.orders"}})),
            ("stream_update", json!({"republish": {"src": "a.>", "dest": "$KV.cfg.k"}})),
            ("stream_create", json!({"republish": {"src": "a.*", "dest": "{{wildcard(1)}}.API.x"}})),
            ("stream_create", json!({"republish": {"src": "a.*", "dest": "$1.API.x"}})),
            ("stream_create", json!({"Republish": {"dest": "$JS.API.x"}})),
            ("consumer_create", json!({"deliver_subject": "$JS.API.STREAM.PURGE.orders"})),
            ("consumer_create", json!({"deliver_subject": "$SYS.x"})),
        ] {
            let request = NatsWriteRequest { dangerous: Some(true), ..with(kind, config.clone()) };
            assert!(write_plan(&request).is_err(), "{kind} {config}");
        }
        // A push consumer sends what is stored to another subject.
        let push = with("consumer_create", json!({"durable_name": "w", "deliver_subject": "push.w"}));
        assert!(write_plan(&push).unwrap_err().to_string().contains("dangerous"));
        let reason = write_plan(&NatsWriteRequest { dangerous: Some(true), ..push }).unwrap().dangerous.unwrap();
        assert!(reason.contains("sends its messages to the subject push.w"), "{reason}");
        assert!(write_plan(&with("consumer_create", json!({"durable_name": "w"}))).unwrap().dangerous.is_none());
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
            let mut request = NatsWriteRequest { name: Some("n".into()), ..write(kind) };
            match kind {
                "kv_delete" | "kv_purge" => request.key = Some("k".into()),
                "consumer_delete" | "object_delete" => request.item = Some("i".into()),
                "stream_update" => request.config = Some(Map::new()),
                _ => {}
            }
            assert!(write_plan(&request).is_err(), "{kind} without `dangerous`");
            assert!(write_plan(&NatsWriteRequest { dangerous: Some(true), ..request }).unwrap().dangerous.is_some(), "{kind}");
        }
        assert!(write_plan(&write("bogus")).is_err());
        assert!(write_plan(&NatsWriteRequest { name: Some("s".into()), ..write("stream_create") }).is_err(), "a stream needs its configuration");
    }

    #[test]
    fn every_write_kind_is_one_the_driver_has_a_token_for() {
        let driver = include_str!("../../dbengine-nats/src/mutation.rs");
        let kinds = driver.split_once("pub(crate) const KINDS").expect("the driver's kinds").1.split_once("];").expect("their end").0;
        for kind in WRITE_KINDS {
            assert!(kinds.contains(&format!("\"{kind}\"")), "the driver has no `{kind}`");
        }
        let mut sorted = WRITE_KINDS.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), WRITE_KINDS.len());
    }
}
