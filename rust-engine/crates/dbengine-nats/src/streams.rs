//! `nats.info`, `nats.streams`, `nats.stream_info` and `nats.consumers`: what the server and
//! JetStream say about themselves. Every number comes from the server's own JSON.
//!
//! * `nats.info`: rows `section`, `name`, `value`: the server (id, name, version, cluster,
//!   limits of a message), and JetStream (enabled, the account's usage and limits).
//! * `nats.streams`: `payload.scope` is `streams` (the default), `kv` or `objects`; one row per
//!   stream, bucket or store.
//! * `nats.stream_info` (`object` is the stream): rows `section`, `name`, `value` for the
//!   configuration, the state and the cluster, and a last row `json`/`config` with the
//!   configuration as the JSON the server takes back (what an edit sends).
//! * `nats.consumers` (`object` is the stream): one row per consumer.

use crate::navigator::{denied, split, streams_of, KV_PREFIX, OBJ_PREFIX};
use crate::table::{Cell, Kind, Table};
use crate::{bad_request, js, output, payload_of, text_of, NatsConn, PageSource};
use engine_driver_kit::api::QueryRequest;
use engine_driver_kit::{BackendError, QueryOutput};
use serde_json::Value;

pub(crate) fn size_text(bytes: i64) -> String {
    if bytes < 0 {
        return "unlimited".into();
    }
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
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

/// `90000000000` ns as `1m30s`; `0` and negative values are `unlimited` for a limit.
pub(crate) fn duration_text(nanos: i64) -> String {
    if nanos <= 0 {
        return "unlimited".into();
    }
    let mut seconds = nanos / 1_000_000_000;
    if seconds == 0 {
        return format!("{}ms", nanos / 1_000_000);
    }
    let mut text = String::new();
    for (unit, size) in [("d", 86_400), ("h", 3_600), ("m", 60), ("s", 1)] {
        if seconds >= size {
            text.push_str(&format!("{}{unit}", seconds / size));
            seconds %= size;
        }
    }
    text
}

fn time_cell(value: Option<&Value>) -> Cell {
    value
        .and_then(Value::as_str)
        .and_then(|text| time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339).ok())
        .map_or(Cell::Null, |time| Cell::Time(crate::payload::micros(time)))
}

fn number(value: &Value, pointer: &str) -> Option<i64> {
    value.pointer(pointer).and_then(Value::as_i64)
}

fn scalar_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items.iter().map(scalar_text).collect::<Vec<_>>().join(", "),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn limit_text(value: i64) -> String {
    if value < 0 {
        "unlimited".into()
    } else {
        value.to_string()
    }
}

fn info_rows(table: &mut Table, section: &str, rows: Vec<(&str, String)>) {
    for (name, value) in rows {
        table.push(vec![section.into(), name.into(), value.into()]);
    }
}

pub(crate) async fn server_info(connection: &NatsConn) -> Result<QueryOutput<PageSource>, BackendError> {
    let info = connection.client.server_info();
    let mut table = Table::new(&[("section", Kind::Text), ("name", Kind::Text), ("value", Kind::Text)]);
    info_rows(
        &mut table,
        "server",
        vec![
            ("server_id", info.server_id.clone()),
            ("server_name", info.server_name.clone()),
            ("version", info.version.clone()),
            ("go", info.go.clone()),
            ("host", info.host.clone()),
            ("port", info.port.to_string()),
            ("protocol", info.proto.to_string()),
            ("max_payload", size_text(i64::try_from(info.max_payload).unwrap_or(i64::MAX))),
            ("headers", info.headers.to_string()),
            ("auth_required", info.auth_required.to_string()),
            ("tls_required", info.tls_required.to_string()),
            ("lame_duck_mode", info.lame_duck_mode.to_string()),
            ("cluster", info.cluster.clone().unwrap_or_default()),
            ("domain", info.domain.clone().unwrap_or_default()),
            ("client_id", info.client_id.to_string()),
            ("client_ip", info.client_ip.clone()),
            ("connect_urls", info.connect_urls.join(", ")),
        ],
    );
    let account = match js::account_info(connection).await {
        // The server's own information stands without it.
        Err(error) if denied(&error) => {
            info_rows(&mut table, "jetstream", vec![("enabled", "unknown".into()), ("note", "no permission to ask for it (`$JS.API.INFO`)".into())]);
            return output(table, None, false, PageSource::Plain);
        }
        account => account?,
    };
    match account {
        None => info_rows(&mut table, "jetstream", vec![("enabled", "false".into())]),
        Some(account) => {
            let used = |pointer: &str| size_text(number(&account, pointer).unwrap_or(0));
            let limit = |pointer: &str| number(&account, pointer).map_or_else(String::new, limit_text);
            let sized = |pointer: &str| number(&account, pointer).map_or_else(String::new, size_text);
            info_rows(
                &mut table,
                "jetstream",
                vec![
                    ("enabled", "true".into()),
                    ("domain", account.get("domain").and_then(Value::as_str).unwrap_or_default().into()),
                    ("streams", number(&account, "/streams").unwrap_or(0).to_string()),
                    ("consumers", number(&account, "/consumers").unwrap_or(0).to_string()),
                    ("memory_used", used("/memory")),
                    ("storage_used", used("/storage")),
                    ("api_requests", number(&account, "/api/total").unwrap_or(0).to_string()),
                    ("api_errors", number(&account, "/api/errors").unwrap_or(0).to_string()),
                    ("max_memory", sized("/limits/max_memory")),
                    ("max_storage", sized("/limits/max_storage")),
                    ("max_streams", limit("/limits/max_streams")),
                    ("max_consumers", limit("/limits/max_consumers")),
                    ("max_ack_pending", limit("/limits/max_ack_pending")),
                ],
            );
        }
    }
    output(table, None, false, PageSource::Plain)
}

fn list_row(stream: &Value, prefix: &str) -> Vec<Cell> {
    let name = stream.pointer("/config/name").and_then(Value::as_str).unwrap_or_default();
    let name = name.strip_prefix(prefix).unwrap_or(name);
    vec![
        name.into(),
        stream.pointer("/config/subjects").map(scalar_text).filter(|text| !text.is_empty()).into(),
        number(stream, "/state/messages").into(),
        number(stream, "/state/bytes").into(),
        number(stream, "/state/consumer_count").into(),
        stream.pointer("/config/storage").and_then(Value::as_str).into(),
        number(stream, "/config/num_replicas").into(),
        stream.pointer("/config/retention").and_then(Value::as_str).into(),
        number(stream, "/state/first_seq").into(),
        number(stream, "/state/last_seq").into(),
        time_cell(stream.get("created")),
        stream.pointer("/config/description").and_then(Value::as_str).filter(|text| !text.is_empty()).into(),
    ]
}

pub(crate) async fn list(connection: &NatsConn, request: &QueryRequest) -> Result<QueryOutput<PageSource>, BackendError> {
    let scope = text_of(payload_of(request), "scope").unwrap_or("streams");
    let Some(all) = streams_of(connection).await? else {
        return Err(BackendError::with_code("query.not_found", "JetStream is not enabled for this account"));
    };
    let (plain, kv, objects) = split(&all);
    let (picked, prefix) = match scope {
        "streams" => (plain, ""),
        "kv" => (kv, KV_PREFIX),
        "objects" => (objects, OBJ_PREFIX),
        other => return Err(bad_request(format!("`scope` is streams, kv or objects, got `{other}`"))),
    };
    let mut table = Table::new(&[
        ("name", Kind::Text),
        ("subjects", Kind::Text),
        ("messages", Kind::Int),
        ("bytes", Kind::Int),
        ("consumers", Kind::Int),
        ("storage", Kind::Text),
        ("replicas", Kind::Int),
        ("retention", Kind::Text),
        ("first_seq", Kind::Int),
        ("last_seq", Kind::Int),
        ("created", Kind::Time),
        ("description", Kind::Text),
    ]);
    for stream in picked {
        table.push(list_row(stream, prefix));
    }
    output(table, None, false, PageSource::Plain)
}

fn config_value(key: &str, value: &Value) -> String {
    match (key, value.as_i64()) {
        ("max_age" | "duplicate_window" | "ack_wait" | "inactive_threshold", Some(nanos)) => duration_text(nanos),
        ("max_bytes" | "max_msg_size", Some(bytes)) => size_text(bytes),
        (key, Some(number)) if key.starts_with("max_") => limit_text(number),
        _ => scalar_text(value),
    }
}

pub(crate) async fn stream_info(connection: &NatsConn, request: &QueryRequest) -> Result<QueryOutput<PageSource>, BackendError> {
    let name = request.object.as_deref().map(str::trim).filter(|name| !name.is_empty()).ok_or_else(|| bad_request("`object` names the stream"))?;
    let name = js::token(name, "stream")?;
    let info = js::api(connection, &format!("STREAM.INFO.{name}"), None).await?;
    let mut table = Table::new(&[("section", Kind::Text), ("name", Kind::Text), ("value", Kind::Text)]);
    if let Some(config) = info.get("config").and_then(Value::as_object) {
        for (key, value) in config {
            // Objects (a mirror, the placement, the sources) are one JSON text.
            let text = if value.is_object() { value.to_string() } else { config_value(key, value) };
            table.push(vec!["config".into(), key.as_str().into(), text.into()]);
        }
    }
    if let Some(state) = info.get("state").and_then(Value::as_object) {
        for (key, value) in state {
            if value.is_object() || value.is_array() && key != "deleted" && key != "lost" {
                continue;
            }
            let text = if key == "bytes" { size_text(value.as_i64().unwrap_or(0)) } else { scalar_text(value) };
            table.push(vec!["state".into(), key.as_str().into(), text.into()]);
        }
    }
    if let Some(cluster) = info.get("cluster").and_then(Value::as_object) {
        for (key, value) in cluster {
            if !value.is_array() {
                table.push(vec!["cluster".into(), key.as_str().into(), scalar_text(value).into()]);
            }
        }
    }
    let config = info.get("config").cloned().unwrap_or(Value::Null);
    table.push(vec!["json".into(), "config".into(), serde_json::to_string(&config).unwrap_or_default().into()]);
    output(table, None, false, PageSource::Plain)
}

pub(crate) async fn consumers(connection: &NatsConn, request: &QueryRequest) -> Result<QueryOutput<PageSource>, BackendError> {
    let stream = request.object.as_deref().map(str::trim).filter(|name| !name.is_empty()).ok_or_else(|| bad_request("`object` names the stream"))?;
    let stream = js::token(stream, "stream")?;
    let (items, truncated) = js::list_all(connection, &format!("CONSUMER.LIST.{stream}"), "consumers", crate::MAX_ROWS as usize).await?;
    let mut table = Table::new(&[
        ("name", Kind::Text),
        ("durable", Kind::Bool),
        ("type", Kind::Text),
        ("filter", Kind::Text),
        ("deliver_policy", Kind::Text),
        ("ack_policy", Kind::Text),
        ("delivered", Kind::Int),
        ("ack_floor", Kind::Int),
        ("pending", Kind::Int),
        ("ack_pending", Kind::Int),
        ("redelivered", Kind::Int),
        ("waiting", Kind::Int),
        ("created", Kind::Time),
    ]);
    for item in &items {
        let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
        if name.starts_with("tablex-browse-") {
            continue;
        }
        let config = item.get("config").unwrap_or(&Value::Null);
        let filter = config
            .get("filter_subjects")
            .filter(|subjects| subjects.as_array().is_some_and(|list| !list.is_empty()))
            .or_else(|| config.get("filter_subject"))
            .map(scalar_text)
            .filter(|text| !text.is_empty());
        table.push(vec![
            name.into(),
            config.get("durable_name").is_some().into(),
            if config.get("deliver_subject").is_some() { "push" } else { "pull" }.into(),
            filter.into(),
            config.get("deliver_policy").and_then(Value::as_str).into(),
            config.get("ack_policy").and_then(Value::as_str).into(),
            number(item, "/delivered/stream_seq").into(),
            number(item, "/ack_floor/stream_seq").into(),
            number(item, "/num_pending").into(),
            number(item, "/num_ack_pending").into(),
            number(item, "/num_redelivered").into(),
            number(item, "/num_waiting").into(),
            time_cell(item.get("created")),
        ]);
    }
    output(table, None, truncated, PageSource::Plain)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::cast::AsArray;
    use serde_json::json;

    #[test]
    fn sizes_and_durations_are_short_text() {
        assert_eq!(size_text(-1), "unlimited");
        assert_eq!(size_text(512), "512 B");
        assert_eq!(size_text(1536), "1.5 KiB");
        assert_eq!(duration_text(0), "unlimited");
        assert_eq!(duration_text(90 * 1_000_000_000), "1m30s");
        assert_eq!(duration_text(86_400 * 1_000_000_000 + 3_600 * 1_000_000_000), "1d1h");
        assert_eq!(duration_text(250_000_000), "250ms");
    }

    #[test]
    fn config_values_read_by_their_name() {
        assert_eq!(config_value("max_age", &json!(0)), "unlimited");
        assert_eq!(config_value("max_msgs", &json!(-1)), "unlimited");
        assert_eq!(config_value("max_msgs", &json!(5)), "5");
        assert_eq!(config_value("max_bytes", &json!(2048)), "2.0 KiB");
        assert_eq!(config_value("subjects", &json!(["a.>", "b"])), "a.>, b");
        assert_eq!(config_value("name", &json!("orders")), "orders");
    }

    #[test]
    fn a_list_row_drops_the_prefix_of_a_bucket() {
        let stream = json!({"created": "2024-05-01T12:00:00Z", "config": {"name": "KV_cfg", "storage": "file", "num_replicas": 1, "retention": "limits"}, "state": {"messages": 3, "bytes": 90, "first_seq": 1, "last_seq": 9, "consumer_count": 0}});
        let mut table = Table::new(&[
            ("name", Kind::Text), ("subjects", Kind::Text), ("messages", Kind::Int), ("bytes", Kind::Int), ("consumers", Kind::Int), ("storage", Kind::Text),
            ("replicas", Kind::Int), ("retention", Kind::Text), ("first_seq", Kind::Int), ("last_seq", Kind::Int), ("created", Kind::Time), ("description", Kind::Text),
        ]);
        table.push(list_row(&stream, KV_PREFIX));
        let batch = table.finish().unwrap();
        assert_eq!(batch.column(0).as_string::<i32>().value(0), "cfg");
        assert!(batch.column(1).is_null(0));
        assert!(!batch.column(10).is_null(0));
    }
}
