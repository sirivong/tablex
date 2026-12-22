//! What a NATS tab shows and asks for, as plain data: no window, no session.
//!
//! The driver answers every read with an Arrow page of text, integers, instants and flags (see `dbengine-nats`). A page becomes a
//! [`Grid`]: the column names and one display text per cell, which is what the table draws; the detail of a row is built from the
//! same cells.

use arrow_array::cast::AsArray;
use arrow_array::types::{Int64Type, TimestampMicrosecondType};
use arrow_array::{Array, RecordBatch};
use arrow_schema::{DataType, TimeUnit};
use gpui::SharedString;
use serde_json::{json, Value};

/// What a tab is about.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(in crate::app) enum Target {
    Stream(String),
    Bucket(String),
    Store(String),
    Server,
}

impl Target {
    /// What a row of the tree opens, from the driver's node kind and payload.
    pub(in crate::app) fn of_node(kind: &str, payload: &Value) -> Option<Self> {
        let name = payload.get("name").and_then(Value::as_str).unwrap_or_default().to_owned();
        Some(match kind {
            "nats_stream" => Self::Stream(name),
            "nats_kv" => Self::Bucket(name),
            "nats_objects" => Self::Store(name),
            "nats_server" => Self::Server,
            _ => return None,
        })
    }

    /// The name of the stream, bucket or store; empty for the server.
    pub(in crate::app) fn name(&self) -> &str {
        match self {
            Self::Stream(name) | Self::Bucket(name) | Self::Store(name) => name,
            Self::Server => "",
        }
    }

    /// The stream a bucket or a store is made of on the server.
    pub(in crate::app) fn server_stream(&self) -> Option<String> {
        match self {
            Self::Stream(name) => Some(name.clone()),
            Self::Bucket(name) => Some(format!("KV_{name}")),
            Self::Store(name) => Some(format!("OBJ_{name}")),
            Self::Server => None,
        }
    }

    /// The panes the tab can show, the first is where it opens.
    pub(in crate::app) fn panes(&self) -> &'static [Pane] {
        match self {
            Self::Stream(_) => &[Pane::Messages, Pane::Info, Pane::Consumers],
            Self::Bucket(_) => &[Pane::Keys, Pane::History, Pane::Info],
            Self::Store(_) => &[Pane::Objects, Pane::Info],
            Self::Server => &[Pane::Server],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(in crate::app) enum Pane {
    Messages,
    Info,
    Consumers,
    Keys,
    History,
    Objects,
    Server,
    /// The reply of a request (the server tab, after one).
    Reply,
}

impl Pane {
    /// The driver's query kind of the pane (`Info` of a bucket or a store is the stream it is made of).
    pub(in crate::app) fn kind(self) -> &'static str {
        match self {
            Self::Messages => "nats.messages",
            Self::Info => "nats.stream_info",
            Self::Consumers => "nats.consumers",
            Self::Keys => "nats.kv_keys",
            Self::History => "nats.kv_history",
            Self::Objects => "nats.objects",
            Self::Server => "nats.info",
            Self::Reply => "nats.request",
        }
    }

    pub(in crate::app) fn label(self) -> String {
        match self {
            Self::Messages => t!("nats.pane_messages"),
            Self::Info => t!("nats.pane_info"),
            Self::Consumers => t!("nats.pane_consumers"),
            Self::Keys => t!("nats.pane_keys"),
            Self::History => t!("nats.pane_history"),
            Self::Objects => t!("nats.pane_objects"),
            Self::Server => t!("nats.pane_server"),
            Self::Reply => t!("nats.pane_reply"),
        }
        .into_owned()
    }
}

/// Where a message read starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(in crate::app) enum Start {
    #[default]
    Newest,
    Oldest,
    Sequence,
    Time,
}

impl Start {
    pub(in crate::app) const ALL: [Self; 4] = [Self::Newest, Self::Oldest, Self::Sequence, Self::Time];

    pub(in crate::app) fn label(self) -> String {
        match self {
            Self::Newest => t!("nats.start_newest"),
            Self::Oldest => t!("nats.start_oldest"),
            Self::Sequence => t!("nats.start_sequence"),
            Self::Time => t!("nats.start_time"),
        }
        .into_owned()
    }

    /// Whether the start takes a value (a sequence number, a time).
    pub(in crate::app) fn takes_value(self) -> bool {
        matches!(self, Self::Sequence | Self::Time)
    }
}

/// The `payload` of a `nats.messages` read for the controls of the tab. `value` is the sequence or the time typed, `subject` the
/// filter, `before` the page-before request (with [`Start::Newest`]).
pub(in crate::app) fn messages_payload(start: Start, value: &str, subject: &str, before: Option<u64>) -> Result<Value, String> {
    let mut payload = serde_json::Map::new();
    let value = value.trim();
    match start {
        Start::Newest => {
            payload.insert("start".into(), json!("last"));
            if let Some(before) = before {
                payload.insert("before_seq".into(), json!(before));
            }
        }
        Start::Oldest => {
            payload.insert("start".into(), json!("first"));
        }
        Start::Sequence => {
            let seq: u64 = value.parse().ok().filter(|seq| *seq > 0).ok_or_else(|| t!("nats.sequence_invalid").into_owned())?;
            payload.insert("start".into(), json!("seq"));
            payload.insert("seq".into(), json!(seq));
        }
        Start::Time => {
            let time = parse_time(value).ok_or_else(|| t!("nats.time_invalid").into_owned())?;
            payload.insert("start".into(), json!("time"));
            payload.insert("time".into(), json!(time));
        }
    }
    let subject = subject.trim();
    if !subject.is_empty() {
        payload.insert("subject".into(), json!(subject));
    }
    Ok(Value::Object(payload))
}

/// `2024-05-01 12:30`, `2024-05-01T12:30:00Z` or unix milliseconds as the RFC 3339 text the driver takes (a time without a zone is
/// the local time zone's).
pub(in crate::app) fn parse_time(text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(millis) = text.parse::<i64>() {
        return chrono::DateTime::from_timestamp_millis(millis).map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
    }
    if let Ok(time) = chrono::DateTime::parse_from_rfc3339(text) {
        return Some(time.with_timezone(&chrono::Utc).to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
    }
    for format in ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M", "%Y-%m-%dT%H:%M"] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(text, format) {
            return naive
                .and_local_timezone(chrono::Local)
                .earliest()
                .map(|time| time.with_timezone(&chrono::Utc).to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
        }
    }
    chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d")
        .ok()
        .and_then(|date| date.and_hms_opt(0, 0, 0))
        .and_then(|naive| naive.and_local_timezone(chrono::Local).earliest())
        .map(|time| time.with_timezone(&chrono::Utc).to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

/// One column of a page: the name the driver gave it and whether the cells are numbers (drawn right-aligned).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct Col {
    pub(in crate::app) name: String,
    pub(in crate::app) number: bool,
}

/// A page as text.
#[derive(Debug, Clone, Default, PartialEq)]
pub(in crate::app) struct Grid {
    pub(in crate::app) columns: Vec<Col>,
    pub(in crate::app) rows: Vec<Vec<SharedString>>,
    /// The cell was null (shown empty).
    pub(in crate::app) nulls: Vec<Vec<bool>>,
}

/// The longest text of a cell the table draws (the detail panel has the whole value).
const CELL_CHARS: usize = 300;

/// `1700000000123456` microseconds as `2023-11-14 22:13:20.123` in the local time zone.
pub(in crate::app) fn local_time(micros: i64) -> String {
    chrono::DateTime::from_timestamp_micros(micros)
        .map(|time| time.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S%.3f").to_string())
        .unwrap_or_default()
}

/// One line of a cell: line breaks shown as `\n`, cut at [`CELL_CHARS`].
fn one_line(text: &str) -> String {
    let mut line = String::with_capacity(text.len().min(CELL_CHARS + 4));
    for (count, ch) in text.chars().enumerate() {
        if count >= CELL_CHARS {
            line.push('\u{2026}');
            break;
        }
        match ch {
            '\n' => line.push_str("\\n"),
            '\r' => line.push_str("\\r"),
            '\t' => line.push_str("\\t"),
            other => line.push(other),
        }
    }
    line
}

impl Grid {
    pub(in crate::app) fn of(batch: &RecordBatch) -> Self {
        let schema = batch.schema();
        let columns: Vec<Col> = schema
            .fields()
            .iter()
            .map(|field| Col { name: field.name().clone(), number: matches!(field.data_type(), DataType::Int64) })
            .collect();
        let mut rows = vec![Vec::with_capacity(columns.len()); batch.num_rows()];
        let mut nulls = vec![Vec::with_capacity(columns.len()); batch.num_rows()];
        for column in batch.columns() {
            for row in 0..batch.num_rows() {
                let null = column.is_null(row);
                let text = if null {
                    String::new()
                } else {
                    match column.data_type() {
                        DataType::Utf8 => column.as_string::<i32>().value(row).to_owned(),
                        DataType::Int64 => column.as_primitive::<Int64Type>().value(row).to_string(),
                        DataType::Timestamp(TimeUnit::Microsecond, _) => local_time(column.as_primitive::<TimestampMicrosecondType>().value(row)),
                        DataType::Boolean => column.as_boolean().value(row).to_string(),
                        _ => String::new(),
                    }
                };
                nulls[row].push(null);
                rows[row].push(text);
            }
        }
        // The table draws one line of each cell; the whole text is kept for the detail.
        let rows = rows.into_iter().map(|row| row.into_iter().map(SharedString::from).collect()).collect();
        Self { columns, rows, nulls }
    }

    pub(in crate::app) fn index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|column| column.name == name)
    }

    /// The text of a cell by column name.
    pub(in crate::app) fn text(&self, row: usize, name: &str) -> Option<&str> {
        let column = self.index(name)?;
        self.rows.get(row)?.get(column).map(SharedString::as_ref)
    }

    /// The cell as the table draws it: one line.
    pub(in crate::app) fn display(&self, row: usize, column: usize) -> String {
        self.rows.get(row).and_then(|cells| cells.get(column)).map(|text| one_line(text)).unwrap_or_default()
    }

    /// The number of a cell.
    pub(in crate::app) fn number(&self, row: usize, name: &str) -> Option<u64> {
        self.text(row, name)?.parse().ok()
    }
}

/// What the detail panel shows of a row, and what editing it writes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(in crate::app) struct Detail {
    /// The heading: `seq 12 · orders.new`.
    pub(in crate::app) title: SharedString,
    /// The lines above the value: `name: value` for the other cells.
    pub(in crate::app) facts: Vec<(SharedString, SharedString)>,
    /// The value, pretty-printed when it is JSON, base64 as it is.
    pub(in crate::app) value: String,
    /// The value is JSON (the panel can say so).
    pub(in crate::app) json: bool,
    /// The bytes are not text: the value shown is their base64, which is never written back as if it were the value.
    pub(in crate::app) binary: bool,
}

/// The detail of `row` of a page of `pane`.
pub(in crate::app) fn detail_of(pane: Pane, grid: &Grid, row: usize) -> Option<Detail> {
    grid.rows.get(row)?;
    let value_column = match pane {
        Pane::Messages | Pane::Reply => "data",
        Pane::Keys | Pane::History | Pane::Info | Pane::Server => "value",
        _ => "",
    };
    let value = grid.text(row, value_column).unwrap_or_default();
    let format = grid.text(row, "format").unwrap_or_default();
    // Only the whitespace changes: a value is saved back as this text, so no number is rounded and no key dropped.
    let pretty = if format == "json" || pane == Pane::Info { crate::value_view::json_pretty(value) } else { None };
    let json = pretty.is_some();
    let shown = pretty.unwrap_or_else(|| value.to_owned());
    let title = match pane {
        Pane::Messages => format!("#{} \u{00B7} {}", grid.text(row, "seq").unwrap_or_default(), grid.text(row, "subject").unwrap_or_default()),
        Pane::Reply => grid.text(row, "subject").unwrap_or_default().to_owned(),
        Pane::Keys | Pane::History => format!("{} \u{00B7} {}", grid.text(row, "key").unwrap_or_default(), t!("nats.revision_n", revision = grid.text(row, "revision").unwrap_or_default())),
        _ => grid.text(row, "name").or_else(|| grid.text(row, "subject")).unwrap_or_default().to_owned(),
    };
    let facts = grid
        .columns
        .iter()
        .enumerate()
        .filter(|(_, column)| column.name != value_column && !matches!(column.name.as_str(), "seq" | "key" | "format"))
        .filter(|(index, _)| !grid.nulls[row][*index])
        // Said only when the value is cut.
        .filter(|(index, column)| column.name != "truncated" || grid.rows[row][*index] == "true")
        .map(|(index, column)| (column.name.clone().into(), grid.rows[row][index].clone()))
        .collect();
    Some(Detail { title: title.into(), facts, value: shown, json, binary: format == "base64" })
}

/// The configuration of a stream as the JSON the server takes back, from the rows of `nats.stream_info`.
pub(in crate::app) fn stream_config(info: &Grid) -> Option<Value> {
    let row = (0..info.rows.len()).find(|row| info.text(*row, "section") == Some("json") && info.text(*row, "name") == Some("config"))?;
    serde_json::from_str(info.text(row, "value")?).ok()
}

/// The configuration a new stream starts from, as the dialog's text.
pub(in crate::app) fn new_stream_template(name: &str) -> String {
    serde_json::to_string_pretty(&json!({
        "name": name,
        "subjects": [format!("{}.>", if name.is_empty() { "subject" } else { name })],
        "retention": "limits",
        "storage": "file",
        "num_replicas": 1,
        "max_msgs": -1,
        "max_bytes": -1,
        "max_age": 0,
        "discard": "old",
    }))
    .unwrap_or_default()
}

/// A stream configuration as the dialog's text. A republish destination whose first token starts with `$` is one of the server's
/// own subjects (or the old form of a wildcard), which the driver refuses: said here, before it is sent.
pub(in crate::app) fn typed_stream_config(text: &str) -> Result<Value, String> {
    let config: Value = serde_json::from_str(text).map_err(|error| t!("nats.config_invalid", error = error.to_string()).into_owned())?;
    let republish = config.pointer("/republish/dest").and_then(Value::as_str);
    if republish.is_some_and(|to| to.trim_start().starts_with('$')) {
        return Err(t!("nats.republish_reserved").into_owned());
    }
    Ok(config)
}

/// A consumer configuration from the dialog's fields.
pub(in crate::app) fn consumer_config(name: &str, filter: &str, deliver: &str, ack: &str, durable: bool) -> Result<Value, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(t!("nats.consumer_name_needed").into_owned());
    }
    let mut config = serde_json::Map::new();
    config.insert(if durable { "durable_name" } else { "name" }.into(), json!(name));
    if !filter.trim().is_empty() {
        config.insert("filter_subject".into(), json!(filter.trim()));
    }
    config.insert("deliver_policy".into(), json!(deliver));
    config.insert("ack_policy".into(), json!(ack));
    config.insert("replay_policy".into(), json!("instant"));
    Ok(Value::Object(config))
}

/// A subject a message is sent to: not empty, and not one of the server's own (JetStream, Key-Value, Object store, system), which the
/// driver refuses too: streams, buckets and stores change through their own actions.
pub(in crate::app) fn publish_subject(text: &str) -> Result<String, String> {
    let subject = text.trim();
    if subject.is_empty() {
        return Err(t!("nats.subject_needed").into_owned());
    }
    if ["$JS.", "$KV.", "$O.", "$SYS."].iter().any(|prefix| subject.starts_with(prefix) || subject == prefix.trim_end_matches('.')) {
        return Err(t!("nats.subject_reserved", subject = subject).into_owned());
    }
    Ok(subject.to_owned())
}

/// A header text `Name: value` per line as the JSON object a publish takes; `None` when there are none.
pub(in crate::app) fn headers_of(text: &str) -> Result<Option<Value>, String> {
    let mut headers = serde_json::Map::new();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let (name, value) = line.split_once(':').ok_or_else(|| t!("nats.header_invalid", line = line).into_owned())?;
        let (name, value) = (name.trim(), value.trim());
        if name.is_empty() {
            return Err(t!("nats.header_invalid", line = line).into_owned());
        }
        // Both make the server drop the messages before this one.
        if name.eq_ignore_ascii_case("Nats-Rollup") || name.eq_ignore_ascii_case("Nats-Schedule-Rollup") {
            return Err(t!("nats.header_rollup", name = name).into_owned());
        }
        match headers.get_mut(name) {
            Some(Value::Array(values)) => values.push(json!(value)),
            Some(existing) => *existing = json!([existing.clone(), value]),
            None => {
                headers.insert(name.into(), json!(value));
            }
        }
    }
    Ok((!headers.is_empty()).then_some(Value::Object(headers)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::builder::{BooleanBuilder, Int64Builder, StringBuilder, TimestampMicrosecondBuilder};
    use arrow_array::ArrayRef;
    use arrow_schema::{Field, Schema};
    use std::sync::Arc;

    fn page() -> RecordBatch {
        let mut seq = Int64Builder::new();
        let mut subject = StringBuilder::new();
        let mut time = TimestampMicrosecondBuilder::new();
        let mut format = StringBuilder::new();
        let mut data = StringBuilder::new();
        let mut flag = BooleanBuilder::new();
        for n in 1..=2 {
            seq.append_value(n);
            subject.append_value(format!("orders.{n}"));
            time.append_value(1_700_000_000_000_000 + n);
            format.append_value(if n == 1 { "json" } else { "text" });
            data.append_value(if n == 1 { r#"{"a":[1,2],"b":"x"}"# } else { "line one\nline two" });
            flag.append_null();
        }
        let schema = Arc::new(Schema::new(vec![
            Field::new("seq", DataType::Int64, true),
            Field::new("subject", DataType::Utf8, true),
            Field::new("time", DataType::Timestamp(TimeUnit::Microsecond, None), true),
            Field::new("format", DataType::Utf8, true),
            Field::new("data", DataType::Utf8, true),
            Field::new("flag", DataType::Boolean, true),
        ]));
        let columns: Vec<ArrayRef> = vec![Arc::new(seq.finish()), Arc::new(subject.finish()), Arc::new(time.finish()), Arc::new(format.finish()), Arc::new(data.finish()), Arc::new(flag.finish())];
        RecordBatch::try_new(schema, columns).unwrap()
    }

    #[test]
    fn a_page_becomes_text_cells_and_a_row_one_line() {
        let grid = Grid::of(&page());
        assert_eq!(grid.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["seq", "subject", "time", "format", "data", "flag"]);
        assert!(grid.columns[0].number && !grid.columns[1].number);
        assert_eq!(grid.text(1, "subject"), Some("orders.2"));
        assert_eq!(grid.number(1, "seq"), Some(2));
        assert!(grid.nulls[0][5] && grid.text(0, "flag") == Some(""));
        assert_eq!(grid.display(1, 4), "line one\\nline two");
        assert!(grid.text(0, "time").unwrap().starts_with("2023-11-1"), "{:?}", grid.text(0, "time"));
        let long = Grid { columns: vec![Col { name: "x".into(), number: false }], rows: vec![vec!["é".repeat(1000).into()]], nulls: vec![vec![false]] };
        assert_eq!(long.display(0, 0).chars().count(), CELL_CHARS + 1);
    }

    #[test]
    fn the_detail_of_a_message_pretty_prints_json_and_keeps_text_as_it_is() {
        let grid = Grid::of(&page());
        let json = detail_of(Pane::Messages, &grid, 0).unwrap();
        assert_eq!(json.title, "#1 \u{00B7} orders.1");
        assert!(json.json && json.value.contains("\n  \"a\": [\n    1,"), "{}", json.value);
        assert!(json.facts.iter().any(|(name, _)| name == "time") && !json.facts.iter().any(|(name, _)| name == "data" || name == "flag"));
        let text = detail_of(Pane::Messages, &grid, 1).unwrap();
        assert!(!text.json && text.value == "line one\nline two");
        assert!(detail_of(Pane::Messages, &grid, 2).is_none());
    }

    #[test]
    fn a_read_asks_for_what_the_controls_say() {
        assert_eq!(messages_payload(Start::Newest, "", " orders.* ", None).unwrap(), json!({"start": "last", "subject": "orders.*"}));
        assert_eq!(messages_payload(Start::Newest, "", "", Some(40)).unwrap(), json!({"start": "last", "before_seq": 40}));
        assert_eq!(messages_payload(Start::Oldest, "ignored", "", Some(40)).unwrap(), json!({"start": "first"}));
        assert_eq!(messages_payload(Start::Sequence, " 7 ", "", None).unwrap(), json!({"start": "seq", "seq": 7}));
        assert!(messages_payload(Start::Sequence, "0", "", None).is_err());
        assert!(messages_payload(Start::Sequence, "x", "", None).is_err());
        assert_eq!(messages_payload(Start::Time, "1700000000000", "", None).unwrap(), json!({"start": "time", "time": "2023-11-14T22:13:20.000Z"}));
        assert!(messages_payload(Start::Time, "later", "", None).is_err());
    }

    #[test]
    fn a_time_is_read_in_the_forms_a_person_types() {
        assert_eq!(parse_time("2024-05-01T12:00:00Z").as_deref(), Some("2024-05-01T12:00:00.000Z"));
        assert_eq!(parse_time("2024-05-01T14:00:00+02:00").as_deref(), Some("2024-05-01T12:00:00.000Z"));
        assert!(parse_time("2024-05-01 12:30").is_some() && parse_time("2024-05-01").is_some());
        assert!(parse_time("").is_none() && parse_time("yesterday").is_none());
    }

    #[test]
    fn headers_are_one_per_line_and_repeats_are_kept() {
        assert_eq!(headers_of("").unwrap(), None);
        assert_eq!(headers_of("A: 1\n b :two words\nA: 3").unwrap(), Some(json!({"A": ["1", "3"], "b": "two words"})));
        assert!(headers_of("no colon").is_err());
        assert!(headers_of("nats-schedule-rollup: sub").is_err());
        assert!(typed_stream_config(r#"{"name":"a","republish":{"dest":"$JS.x"}}"#).is_err());
        assert!(typed_stream_config(r#"{"name":"a","republish":{"dest":"copy.>"}}"#).is_ok());
        assert!(headers_of(": x").is_err());
    }

    #[test]
    fn a_consumer_is_made_from_its_fields() {
        assert_eq!(
            consumer_config(" workers ", " orders.* ", "all", "explicit", true).unwrap(),
            json!({"durable_name": "workers", "filter_subject": "orders.*", "deliver_policy": "all", "ack_policy": "explicit", "replay_policy": "instant"})
        );
        assert!(consumer_config("", "", "all", "none", false).is_err());
        assert!(consumer_config("x", "", "all", "none", false).unwrap().get("name").is_some());
    }

    #[test]
    fn the_stream_config_is_the_json_row_of_the_info() {
        let schema = Arc::new(Schema::new(vec![Field::new("section", DataType::Utf8, true), Field::new("name", DataType::Utf8, true), Field::new("value", DataType::Utf8, true)]));
        let mut section = StringBuilder::new();
        let mut name = StringBuilder::new();
        let mut value = StringBuilder::new();
        for (a, b, c) in [("config", "name", "orders"), ("json", "config", r#"{"name":"orders","max_msgs":-1}"#)] {
            section.append_value(a);
            name.append_value(b);
            value.append_value(c);
        }
        let columns: Vec<ArrayRef> = vec![Arc::new(section.finish()), Arc::new(name.finish()), Arc::new(value.finish())];
        let grid = Grid::of(&RecordBatch::try_new(schema, columns).unwrap());
        assert_eq!(stream_config(&grid), Some(json!({"name": "orders", "max_msgs": -1})));
        assert!(new_stream_template("orders").contains("\"orders.>\""));
    }

    #[test]
    fn a_bucket_and_a_store_are_streams_of_their_own() {
        assert_eq!(Target::Bucket("cfg".into()).server_stream().as_deref(), Some("KV_cfg"));
        assert_eq!(Target::Store("files".into()).server_stream().as_deref(), Some("OBJ_files"));
        assert_eq!(Target::Server.server_stream(), None);
        assert_eq!(Target::Stream("s".into()).panes()[0], Pane::Messages);
    }
}
