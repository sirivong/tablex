//! `dbengine_list_nav_nodes`: what a NATS server holds.
//!
//! | request                      | lists                                                          |
//! |------------------------------|----------------------------------------------------------------|
//! | no parent                    | the groups: Streams, Key-Value, Object Stores, Server          |
//! | parent / `payload.group`     | the streams, buckets or object stores (one `STREAM.LIST`)      |
//!
//! A Key-Value bucket and an Object store are streams on the server (`KV_<bucket>` and
//! `OBJ_<store>`); each is listed under its own group with the prefix taken off, and the
//! Streams group leaves them out. Without JetStream (or without the permission to ask for it,
//! which the Server node's subtitle then says) the three groups are absent and only the server
//! remains.
//!
//! Node payloads: a group `{"group": "streams" | "kv" | "objects" | "server"}`; a stream
//! `{"group": "streams", "name", "messages", "bytes", "subjects", "consumers", "storage",
//! "replicas"}`; a bucket `{"group": "kv", "name", "keys", "bytes", "history"}`; an object store
//! `{"group": "objects", "name", "objects"?, "bytes"}`.

use crate::{js, NatsConn};
use engine_driver_kit::api::{NavigatorNode, NavigatorPage, NavigatorRequest};
use engine_driver_kit::BackendError;
use serde_json::{json, Value};

/// The kinds start with `nats_`: the app tells a node by its kind, and `bucket` and `group` are the names other tree
/// providers already use.
pub(crate) const NAVIGATOR_KINDS: [&str; 5] = ["nats_group", "nats_stream", "nats_kv", "nats_objects", "nats_server"];

pub(crate) const KV_PREFIX: &str = "KV_";
pub(crate) const OBJ_PREFIX: &str = "OBJ_";

const GROUPS: [(&str, &str); 4] = [("streams", "Streams"), ("kv", "Key-Value"), ("objects", "Object Stores"), ("server", "Server")];
/// The most entries one group lists.
const MAX_ENTRIES: usize = 10_000;

fn group_of(request: &NavigatorRequest) -> Option<String> {
    request
        .payload
        .as_ref()
        .and_then(|payload| payload.get("group"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| request.parent.as_deref().and_then(|parent| parent.strip_prefix("group:")).map(str::to_owned))
}

fn size_text(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn count(value: &Value, path: &[&str]) -> u64 {
    path.iter().try_fold(value, |value, key| value.get(*key)).and_then(Value::as_u64).unwrap_or(0)
}

fn group_node(group: &str, label: &str, subtitle: Option<String>) -> NavigatorNode {
    NavigatorNode {
        id: format!("group:{group}"),
        kind: if group == "server" { "nats_server" } else { "nats_group" }.into(),
        label: label.into(),
        subtitle,
        icon: Some(group.into()),
        has_children: group != "server",
        payload: json!({ "group": group }),
        // The server's information opens; a group expands.
        actions: if group == "server" { vec!["open".into()] } else { Vec::new() },
    }
}

pub(crate) async fn list(connection: &NatsConn, request: &NavigatorRequest) -> Result<NavigatorPage, BackendError> {
    let Some(group) = group_of(request) else {
        let streams = streams_of(connection).await;
        let mut nodes = Vec::new();
        match streams {
            Ok(Some(all)) => {
                let (plain, kv, objects) = split(&all);
                for (group, label) in GROUPS {
                    let n = match group {
                        "streams" => plain.len(),
                        "kv" => kv.len(),
                        "objects" => objects.len(),
                        _ => 0,
                    };
                    nodes.push(group_node(group, label, (group != "server").then(|| n.to_string())));
                }
            }
            // No JetStream for the account: the server's information is all there is.
            Ok(None) => nodes.push(group_node("server", "Server", None)),
            Err(error) if denied(&error) => nodes.push(group_node("server", "Server", Some("no permission for JetStream".into()))),
            Err(error) => return Err(error),
        }
        return Ok(NavigatorPage { nodes, next_cursor: None });
    };
    let all = match streams_of(connection).await {
        Ok(Some(all)) => all,
        Ok(None) => return Ok(NavigatorPage { nodes: Vec::new(), next_cursor: None }),
        Err(error) if denied(&error) => return Ok(NavigatorPage { nodes: Vec::new(), next_cursor: None }),
        Err(error) => return Err(error),
    };
    let (plain, kv, objects) = split(&all);
    let nodes = match group.as_str() {
        "streams" => plain.into_iter().map(stream_node).collect(),
        "kv" => kv.into_iter().map(bucket_node).collect(),
        "objects" => objects.into_iter().map(store_node).collect(),
        _ => Vec::new(),
    };
    Ok(NavigatorPage { nodes, next_cursor: None })
}

/// Whether the account may not make the call.
pub(crate) fn denied(error: &BackendError) -> bool {
    error.code.as_deref() == Some("query.permission_denied")
}

/// Every stream with its configuration and state; `None` when JetStream is not available.
pub(crate) async fn streams_of(connection: &NatsConn) -> Result<Option<Vec<Value>>, BackendError> {
    match js::list_all(connection, "STREAM.LIST", "streams", MAX_ENTRIES).await {
        Ok((streams, _)) => Ok(Some(streams)),
        Err(error) if error.message.contains("no responders") || error.message.contains("not enabled") => Ok(None),
        Err(error) => Err(error),
    }
}

fn name_of(stream: &Value) -> &str {
    stream.pointer("/config/name").and_then(Value::as_str).unwrap_or_default()
}

/// The streams, the Key-Value buckets and the Object stores of a stream list, by name.
pub(crate) fn split(all: &[Value]) -> (Vec<&Value>, Vec<&Value>, Vec<&Value>) {
    let mut sorted: Vec<&Value> = all.iter().collect();
    sorted.sort_by(|a, b| name_of(a).cmp(name_of(b)));
    let (mut plain, mut kv, mut objects) = (Vec::new(), Vec::new(), Vec::new());
    for stream in sorted {
        let name = name_of(stream);
        if name.starts_with(KV_PREFIX) {
            kv.push(stream);
        } else if name.starts_with(OBJ_PREFIX) {
            objects.push(stream);
        } else {
            plain.push(stream);
        }
    }
    (plain, kv, objects)
}

fn stream_node(stream: &Value) -> NavigatorNode {
    let name = name_of(stream);
    let messages = count(stream, &["state", "messages"]);
    let bytes = count(stream, &["state", "bytes"]);
    NavigatorNode {
        id: format!("stream:{name}"),
        kind: "nats_stream".into(),
        label: name.into(),
        subtitle: Some(format!("{messages} msgs, {}", size_text(bytes))),
        icon: Some("stream".into()),
        has_children: false,
        payload: json!({
            "group": "streams",
            "name": name,
            "messages": messages,
            "bytes": bytes,
            "subjects": stream.pointer("/config/subjects").cloned().unwrap_or(json!([])),
            "consumers": count(stream, &["state", "consumer_count"]),
            "storage": stream.pointer("/config/storage").cloned().unwrap_or(Value::Null),
            "replicas": stream.pointer("/config/num_replicas").cloned().unwrap_or(Value::Null),
        }),
        actions: vec!["open".into()],
    }
}

fn bucket_node(stream: &Value) -> NavigatorNode {
    let name = name_of(stream).strip_prefix(KV_PREFIX).unwrap_or_default();
    let values = count(stream, &["state", "messages"]);
    let bytes = count(stream, &["state", "bytes"]);
    NavigatorNode {
        id: format!("kv:{name}"),
        kind: "nats_kv".into(),
        label: name.into(),
        subtitle: Some(format!("{values} values, {}", size_text(bytes))),
        icon: Some("kv".into()),
        has_children: false,
        payload: json!({
            "group": "kv",
            "name": name,
            "values": values,
            "bytes": bytes,
            "history": stream.pointer("/config/max_msgs_per_subject").cloned().unwrap_or(Value::Null),
        }),
        actions: vec!["open".into()],
    }
}

fn store_node(stream: &Value) -> NavigatorNode {
    let name = name_of(stream).strip_prefix(OBJ_PREFIX).unwrap_or_default();
    let bytes = count(stream, &["state", "bytes"]);
    NavigatorNode {
        id: format!("objstore:{name}"),
        kind: "nats_objects".into(),
        label: name.into(),
        subtitle: Some(size_text(bytes)),
        icon: Some("objects".into()),
        has_children: false,
        payload: json!({ "group": "objects", "name": name, "bytes": bytes }),
        actions: vec!["open".into()],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(name: &str, messages: u64) -> Value {
        json!({"config": {"name": name, "subjects": ["a.>"], "storage": "file", "num_replicas": 1}, "state": {"messages": messages, "bytes": 2048, "consumer_count": 2}})
    }

    #[test]
    fn the_prefixes_decide_the_group_and_each_group_is_sorted() {
        let all = vec![stream("b", 1), stream("KV_cfg", 4), stream("OBJ_files", 9), stream("a", 2)];
        let (plain, kv, objects) = split(&all);
        assert_eq!(plain.iter().map(|s| name_of(s)).collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(kv.len(), 1);
        assert_eq!(objects.len(), 1);
        assert_eq!(bucket_node(kv[0]).label, "cfg");
        assert_eq!(store_node(objects[0]).label, "files");
        assert_eq!(bucket_node(kv[0]).payload["values"], 4);
    }

    #[test]
    fn a_stream_node_carries_what_the_tree_shows() {
        let node = stream_node(&stream("orders", 12));
        assert_eq!(node.id, "stream:orders");
        assert_eq!(node.kind, "nats_stream");
        assert_eq!(node.actions, ["open"]);
        assert_eq!(node.subtitle.as_deref(), Some("12 msgs, 2.0 KB"));
        assert_eq!(node.payload["consumers"], 2);
        assert_eq!(node.payload["subjects"], json!(["a.>"]));
        assert!(!node.has_children);
    }

    #[test]
    fn the_group_comes_from_the_payload_or_the_parent_id() {
        let request = |parent: Option<&str>, payload: Option<Value>| NavigatorRequest { parent: parent.map(Into::into), database: None, payload, cursor: None, limit: 0 };
        assert_eq!(group_of(&request(None, None)), None);
        assert_eq!(group_of(&request(Some("group:kv"), None)).as_deref(), Some("kv"));
        assert_eq!(group_of(&request(None, Some(json!({"group": "streams"})))).as_deref(), Some("streams"));
    }

    #[test]
    fn sizes_are_short_text() {
        assert_eq!(size_text(0), "0 B");
        assert_eq!(size_text(1536), "1.5 KB");
        assert_eq!(size_text(5 << 30), "5.0 GB");
    }
}
