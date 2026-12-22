//! The session the Redis Slowlog and Pub/Sub tabs read through, off the UI thread.
//!
//! **A session of its own** (`secondary_session_spec`, as the Process List's): the key browser and the console of the connection are
//! never queued behind a Pub/Sub wait, and closing the tab disconnects it, which ends its subscriptions on the server. The tab keeps
//! the session for as long as it lives; it opens when the first request needs it and goes after a failed request (the next one
//! connects again).
//!
//! What the tabs ask is typed here ([`RedisSession`]); the driver implementation turns it into `redis.slowlog` / `redis.pubsub` /
//! `redis.command` queries and `slowlog_reset`, and reads the Arrow pages back. Tests inject a scripted session instead.

use std::sync::{Arc, Mutex};

use arrow_array::cast::AsArray;
use arrow_array::types::Int64Type;
use arrow_array::{Array, RecordBatch};
use engine_driver_api::{MutationRequest, QueryRequest};

use super::accounts::DriverCatalog;
use super::AppRoot;
use super::structure_edit::apply::SessionSpec;
use crate::sql_account::catalog::ReadError;

/// The most messages of one poll (the driver's own limit is 1000).
const POLL_ROWS: u64 = 500;
/// How long a poll waits for a message when none is buffered. A change of the subscriptions is applied by the next poll, so this is
/// also how long a Subscribe click can wait; the driver's limit is one second.
const POLL_WAIT_MS: u64 = 500;
/// The first characters of a payload shown in a row.
const PREVIEW_CHARS: usize = 200;

/// One entry of the server's slowlog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct SlowlogEntry {
    pub(in crate::app) id: i64,
    /// Unix milliseconds on the server's clock.
    pub(in crate::app) time_ms: i64,
    pub(in crate::app) duration_us: i64,
    /// The arguments joined by a space (binary bytes as `\xNN`).
    pub(in crate::app) command: String,
    pub(in crate::app) client: Option<String>,
    pub(in crate::app) client_name: Option<String>,
    /// The master of a cluster that logged it (`host:port`); `None` for one server.
    pub(in crate::app) node: Option<String>,
}

/// What the server says about its slowlog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) struct SlowlogSummary {
    pub(in crate::app) len: i64,
    /// `slowlog-log-slower-than` in microseconds; `None`: the server refuses `CONFIG`.
    pub(in crate::app) threshold_us: Option<i64>,
    pub(in crate::app) max_len: Option<i64>,
}

/// The subscription changes one poll applies. Subscribing to what is already subscribed changes nothing, so `subscribe` may hold the
/// whole wanted set.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::app) struct PollRequest {
    pub(in crate::app) subscribe: Vec<String>,
    pub(in crate::app) psubscribe: Vec<String>,
    pub(in crate::app) unsubscribe: Vec<String>,
    pub(in crate::app) punsubscribe: Vec<String>,
}

/// One message, ready to show: what a row draws is made here, off the UI thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct PubMessage {
    /// Counts up by one per message of the session: a gap is what the driver dropped.
    pub(in crate::app) seq: i64,
    /// The driver's clock.
    pub(in crate::app) received_ms: i64,
    pub(in crate::app) pattern: Option<String>,
    pub(in crate::app) channel: String,
    /// One line, at most [`PREVIEW_CHARS`] characters, binary escaped like a grid cell.
    pub(in crate::app) preview: String,
    pub(in crate::app) payload: Vec<u8>,
    /// The driver cut the payload (it keeps 64 KiB).
    pub(in crate::app) truncated: bool,
}

/// The answer of one poll.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::app) struct PollReply {
    pub(in crate::app) messages: Vec<PubMessage>,
    /// Messages the driver's buffer dropped since the session began.
    pub(in crate::app) dropped: i64,
}

/// What the Slowlog and Pub/Sub tabs ask of their session.
pub(in crate::app) trait RedisSession: Send {
    fn slowlog_summary(&mut self) -> Result<SlowlogSummary, ReadError>;
    fn slowlog_entries(&mut self, count: u64) -> Result<Vec<SlowlogEntry>, ReadError>;
    /// `SLOWLOG RESET`: the number of entries it removed.
    fn slowlog_reset(&mut self) -> Result<u64, ReadError>;
    /// Applies `request`, then answers the buffered messages (an empty reply: none came within the wait).
    fn pubsub_poll(&mut self, request: &PollRequest) -> Result<PollReply, ReadError>;
    /// `PUBLISH`: how many subscribers received the message.
    fn publish(&mut self, channel: &str, message: &str) -> Result<i64, ReadError>;
}

/// Test double: makes the session a tab asks for.
#[cfg(test)]
pub(in crate::app) type InjectedRedisSession = dyn Fn() -> Box<dyn RedisSession> + Send + Sync;

/// How to open the session, when the tab has none.
pub(in crate::app) enum SessionSource {
    Driver(Box<SessionSpec>),
    #[cfg(test)]
    Injected(Arc<InjectedRedisSession>),
}

impl SessionSource {
    fn open(self) -> Result<Box<dyn RedisSession>, ReadError> {
        match self {
            Self::Driver(spec) => Ok(Box::new(DriverRedisSession(DriverCatalog::open(*spec)?))),
            #[cfg(test)]
            Self::Injected(make) => Ok(make()),
        }
    }
}

/// The tab's session, once it has one.
pub(in crate::app) type Slot = Arc<Mutex<Option<Box<dyn RedisSession>>>>;

/// Runs `work` on the tab's session (opened from `source` if there is none), blocking: call it off the UI thread. A failed request
/// drops the session, so the next one starts from a new connection. So does an `Err` source: a connection that is not open has no
/// session either, and nothing goes through one that is left from before.
pub(in crate::app) fn with_session<T>(
    slot: &Slot,
    source: Result<SessionSource, String>,
    work: impl FnOnce(&mut dyn RedisSession) -> Result<T, ReadError>,
) -> Result<T, ReadError> {
    let mut guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let source = source.map_err(|why| {
        *guard = None;
        ReadError::Failed(why)
    })?;
    if guard.is_none() {
        *guard = Some(source.open()?);
    }
    let session = guard.as_mut().expect("opened above");
    let result = work(&mut **session);
    if result.is_err() {
        *guard = None;
    }
    result
}

/// Lets go of the session without waiting for the server (a disconnect is a network round trip). The tab gets an empty slot; the
/// old one is dropped on a worker thread, or by the thread of the request still using it, which is then the last to hold it.
pub(in crate::app) fn release(slot: &mut Slot) {
    let old = std::mem::take(slot);
    std::thread::spawn(move || drop(old));
}

/// The one cell a command that answers a text (`INFO`, `CLIENT LIST`) gives: bytes of a bulk string, or text of a verbatim one.
pub(in crate::app) fn text_reply(batch: &RecordBatch) -> Option<String> {
    let column = batch.column_by_name("value")?;
    if let Some(bytes) = column.as_binary_opt::<i32>() {
        return (bytes.len() == 1 && !bytes.is_null(0)).then(|| String::from_utf8_lossy(bytes.value(0)).into_owned());
    }
    let text = column.as_string_opt::<i32>()?;
    (text.len() == 1 && !text.is_null(0)).then(|| text.value(0).to_owned())
}

/// The `node` and `value` of each row of a reply that [`crate::redis::command_payload_each`] asked for. Empty when the page has
/// no `node` column (a driver from before cluster support) or names no node (one server): the reply is then [`text_reply`]'s.
pub(in crate::app) fn node_texts(batch: &RecordBatch) -> Vec<(String, String)> {
    let (Some(nodes), Some(values)) = (
        batch.column_by_name("node").and_then(|column| column.as_string_opt::<i32>()),
        batch.column_by_name("value").and_then(|column| column.as_string_opt::<i32>()),
    ) else {
        return Vec::new();
    };
    if nodes.iter().all(|node| node.is_none_or(str::is_empty)) {
        return Vec::new();
    }
    (0..batch.num_rows()).map(|row| (nodes.value(row).to_owned(), values.value(row).to_owned())).collect()
}

/// A session of the driver.
pub(in crate::app) struct DriverRedisSession(pub(in crate::app) DriverCatalog);

fn failure(error: impl std::fmt::Display) -> ReadError {
    ReadError::from_server(crate::sessions::redact_secrets(&error.to_string()))
}

impl DriverRedisSession {
    /// Runs one query and reads its page.
    pub(in crate::app) fn query(&mut self, kind: &str, payload: serde_json::Value, limit: u64) -> Result<RecordBatch, ReadError> {
        let session = self.0.driver_session();
        let operation = session.begin_operation().map_err(failure)?;
        let request = QueryRequest { kind: kind.into(), operation_id: operation.id(), database: None, object: None, offset: 0, limit, payload };
        let json = serde_json::to_string(&request).map_err(|error| ReadError::Malformed(error.to_string()))?;
        let page = session.open_query(&json).map_err(failure)?;
        let read = (|| {
            let lease = session.acquire_arrow_page(page.page_id, 0, page.row_count).map_err(|error| ReadError::Malformed(error.to_string()))?;
            // SAFETY: the lease holds the Arrow C Data pair the driver exported for this page; import consumes it once.
            let imported = unsafe { lease.into_record_batch() }.map_err(|error| ReadError::Malformed(error.to_string()))?;
            Ok(imported.batch.clone())
        })();
        let _ = session.release_page(page.page_id);
        read
    }
}

impl RedisSession for DriverRedisSession {
    fn slowlog_summary(&mut self) -> Result<SlowlogSummary, ReadError> {
        let batch = self.query("redis.slowlog", serde_json::json!({"action": "summary"}), 0)?;
        parse_summary(&batch).ok_or_else(|| ReadError::Malformed("the slowlog summary has an unexpected shape".into()))
    }

    fn slowlog_entries(&mut self, count: u64) -> Result<Vec<SlowlogEntry>, ReadError> {
        let batch = self.query("redis.slowlog", serde_json::json!({"action": "get", "count": count}), 0)?;
        parse_entries(&batch).ok_or_else(|| ReadError::Malformed("the slowlog has an unexpected shape".into()))
    }

    fn slowlog_reset(&mut self) -> Result<u64, ReadError> {
        let session = self.0.driver_session();
        let operation = session.begin_operation().map_err(failure)?;
        let request = MutationRequest { operation_id: operation.id(), kind: "slowlog_reset".into(), database: None, object: None, identity: serde_json::json!({}), payload: serde_json::json!({}) };
        session.mutate(&request).map(|result| result.affected_rows).map_err(failure)
    }

    fn pubsub_poll(&mut self, request: &PollRequest) -> Result<PollReply, ReadError> {
        let payload = serde_json::json!({
            "subscribe": request.subscribe,
            "psubscribe": request.psubscribe,
            "unsubscribe": request.unsubscribe,
            "punsubscribe": request.punsubscribe,
            "wait_ms": POLL_WAIT_MS,
            "max": POLL_ROWS,
        });
        let batch = self.query("redis.pubsub", payload, 0)?;
        parse_poll(&batch).ok_or_else(|| ReadError::Malformed("the Pub/Sub page has an unexpected shape".into()))
    }

    fn publish(&mut self, channel: &str, message: &str) -> Result<i64, ReadError> {
        let command = format!("PUBLISH {} {}", quote_arg(channel), quote_arg(message));
        let batch = self.query("redis.command", crate::redis::command_payload(&command, false), 0)?;
        batch
            .columns()
            .iter()
            .find_map(|column| column.as_primitive_opt::<Int64Type>().filter(|array| array.len() == 1).map(|array| array.value(0)))
            .ok_or_else(|| ReadError::Malformed("PUBLISH did not answer a number".into()))
    }
}

/// `text` as one argument of a console command: quoted, with `\` and `"` escaped.
fn quote_arg(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('"');
    for ch in text.chars() {
        if matches!(ch, '\\' | '"') {
            quoted.push('\\');
        }
        quoted.push(ch);
    }
    quoted.push('"');
    quoted
}

fn int(batch: &RecordBatch, name: &str, row: usize) -> Option<i64> {
    let array = batch.column_by_name(name)?.as_primitive_opt::<Int64Type>()?;
    (!array.is_null(row)).then(|| array.value(row))
}

fn text(batch: &RecordBatch, name: &str, row: usize) -> Option<String> {
    let array = batch.column_by_name(name)?.as_string_opt::<i32>()?;
    (!array.is_null(row)).then(|| array.value(row).to_owned())
}

fn parse_summary(batch: &RecordBatch) -> Option<SlowlogSummary> {
    (batch.num_rows() == 1).then_some(())?;
    Some(SlowlogSummary { len: int(batch, "len", 0)?, threshold_us: int(batch, "log_slower_than", 0), max_len: int(batch, "max_len", 0) })
}

fn parse_entries(batch: &RecordBatch) -> Option<Vec<SlowlogEntry>> {
    (0..batch.num_rows())
        .map(|row| {
            Some(SlowlogEntry {
                id: int(batch, "id", row)?,
                time_ms: int(batch, "time", row)?,
                duration_us: int(batch, "duration_us", row)?,
                command: text(batch, "command", row)?,
                client: text(batch, "client", row),
                client_name: text(batch, "client_name", row),
                node: text(batch, "node", row),
            })
        })
        .collect()
}

/// A payload as one line of at most [`PREVIEW_CHARS`] characters: escaped like a grid cell, a line break shown as `\n`.
pub(in crate::app) fn preview_of(payload: &[u8]) -> String {
    let shown = crate::redis::display_key(payload);
    let mut line = String::with_capacity(shown.len().min(PREVIEW_CHARS * 2));
    for ch in shown.chars().take(PREVIEW_CHARS + 1) {
        match ch {
            '\n' => line.push_str("\\n"),
            '\r' => line.push_str("\\r"),
            '\t' => line.push_str("\\t"),
            control if control.is_ascii_control() => line.push_str(&format!("\\x{:02x}", control as u32)),
            other => line.push(other),
        }
    }
    if line.chars().count() > PREVIEW_CHARS {
        line = line.chars().take(PREVIEW_CHARS - 1).collect();
        line.push('\u{2026}');
    }
    line
}

fn parse_poll(batch: &RecordBatch) -> Option<PollReply> {
    let binary = |name: &str, row: usize| -> Option<Vec<u8>> {
        let array = batch.column_by_name(name)?.as_binary_opt::<i32>()?;
        (!array.is_null(row)).then(|| array.value(row).to_vec())
    };
    let truncated = batch.column_by_name("truncated")?.as_boolean_opt()?;
    let mut messages = Vec::with_capacity(batch.num_rows());
    for row in 0..batch.num_rows() {
        let payload = binary("payload", row)?;
        messages.push(PubMessage {
            seq: int(batch, "seq", row)?,
            received_ms: int(batch, "received_ms", row)?,
            pattern: text(batch, "pattern", row),
            channel: crate::redis::display_key(&binary("channel", row)?),
            preview: preview_of(&payload),
            payload,
            truncated: truncated.value(row),
        });
    }
    let dropped = if batch.num_rows() > 0 { int(batch, "dropped", batch.num_rows() - 1)? } else { 0 };
    Some(PollReply { messages, dropped })
}

/// The Redis driver version that has `redis.slowlog` and `redis.pubsub`.
pub(in crate::app) const PANEL_DRIVER_VERSION: &str = "0.1.3";

/// Whether the connection's driver can serve a Redis tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum PanelDriver {
    Ready,
    /// The installed driver is older than [`PANEL_DRIVER_VERSION`].
    TooOld,
}

/// What the connection's settings say about changing something on the server from a Redis tab.
#[derive(Clone)]
pub(in crate::app) struct PanelGate {
    /// Why changing is refused (a read-only connection); `None`: allowed.
    pub(in crate::app) read_only: Option<String>,
    /// The connection wants its explicit confirmation before it executes anything (Production, or confirm-execute).
    pub(in crate::app) needs_ack: bool,
    /// "Production \u{00B7} shop": the connection as the dialogs name it.
    pub(in crate::app) subject: String,
    /// What it was read from: the connection profiles and the settings (the render asks every frame; reading builds strings).
    policy: u64,
    settings: Arc<crate::settings::Settings>,
}

impl AppRoot {
    /// Whether the connection has a Slowlog and a Pub/Sub tab (a Redis server).
    pub(in crate::app) fn redis_panels_supported(&self, connection: &str) -> bool {
        self.saved_connections.iter().find(|saved| saved.matches_id(connection)).is_some_and(|saved| saved.kind == crate::connections::ConnectionKind::Redis)
    }

    /// Whether the driver behind `connection` advertises `capability`. A driver whose capabilities are not known (a fixture's) is
    /// taken to have it.
    pub(in crate::app) fn redis_panel_driver(&self, connection: &str, capability: engine_driver_api::Capability) -> PanelDriver {
        match self.driver_capabilities(connection, crate::connections::ConnectionKind::Redis.driver_id()) {
            Some(capabilities) if !capabilities.has(capability) => PanelDriver::TooOld,
            _ => PanelDriver::Ready,
        }
    }

    /// The connection is open (a fixture's has no driver session to look for: its status says).
    pub(in crate::app) fn redis_panel_connected(&self, connection: &str) -> bool {
        if self.scenario_ui.service.is_some() {
            self.sessions.is_connected(connection)
        } else {
            self.driver_runtime.sessions.contains_key(connection)
        }
    }

    /// Where a tab of `connection` gets its session: a second one of the connection. A connection that is not open has none.
    pub(in crate::app) fn redis_panel_source(&self, connection: &str, capability: engine_driver_api::Capability) -> Result<SessionSource, String> {
        if !self.redis_panel_connected(connection) {
            return Err(t!("redis.connection_closed").into_owned());
        }
        #[cfg(test)]
        if let Some(make) = &self.redis_session_injected {
            return Ok(SessionSource::Injected(Arc::clone(make)));
        }
        let saved = self.saved_connections.iter().find(|saved| saved.matches_id(connection)).cloned().ok_or_else(|| t!("redis.connection_gone").into_owned())?;
        self.secondary_session_spec_needing(&saved, connection, capability, "This Redis driver is too old for this tab; update it in the Driver Manager.")
            .map(|spec| SessionSource::Driver(Box::new(spec)))
    }

    /// What `connection`'s settings allow `what` ("Publishing is"): read-only refuses, Production asks for its confirmation.
    pub(in crate::app) fn redis_panel_gate(&self, connection: &str, what: &str) -> PanelGate {
        let effective = self.effective_for(connection);
        let production = effective.connection_type.as_ref().is_some_and(|ty| ty.is_production());
        PanelGate {
            read_only: self.read_only_connection_message(connection, what),
            needs_ack: effective.confirm_execute || production,
            subject: self.connection_subject(connection, &effective),
            policy: self.connection_policy.revision(),
            settings: Arc::clone(&self.settings),
        }
    }

    /// `gate` still says what the connection's profile and the settings say (no allocation).
    pub(in crate::app) fn redis_panel_gate_current(&self, gate: &PanelGate) -> bool {
        gate.policy == self.connection_policy.revision() && Arc::ptr_eq(&gate.settings, &self.settings)
    }

    /// The command palette's: the active tab's connection, else the one selected in the navigator; `None` when it is not Redis.
    pub(in crate::app) fn redis_panel_connection_from_context(&mut self, cx: &mut gpui::Context<Self>) -> Option<String> {
        let connection = self.accounts_connection_from_context().filter(|connection| self.redis_panels_supported(connection));
        if connection.is_none() {
            self.sidebar.notice = Some(t!("redis.select_a_redis_connection").into_owned());
            cx.notify();
        }
        connection
    }

    /// The connection's session is going (Disconnect, a lost or replaced session): its Redis tabs let go of their sessions, which ends
    /// a subscription, and say so.
    pub(in crate::app) fn redis_panels_connection_released(&mut self, connection: &str, cx: &mut gpui::Context<Self>) {
        for view in self.redis_slowlog_views_of(connection) {
            view.update(cx, |view, cx| view.connection_released(cx));
        }
        for view in self.redis_pubsub_views_of(connection) {
            view.update(cx, |view, cx| view.connection_released(cx));
        }
    }

    /// The connection is open again: its Redis tabs read again.
    pub(in crate::app) fn redis_panels_connection_reopened(&mut self, connection: &str, cx: &mut gpui::Context<Self>) {
        use engine_driver_api::Capability;
        for view in self.redis_slowlog_views_of(connection) {
            // Handed over: the view cannot ask the app while the app is being updated.
            let (source, driver) = (self.redis_panel_source(connection, Capability::QueryRedisSlowlog), self.redis_panel_driver(connection, Capability::QueryRedisSlowlog));
            view.update(cx, |view, cx| view.connection_reopened(source, driver, cx));
        }
        for view in self.redis_pubsub_views_of(connection) {
            let (source, driver) = (self.redis_panel_source(connection, Capability::QueryRedisPubsub), self.redis_panel_driver(connection, Capability::QueryRedisPubsub));
            view.update(cx, |view, cx| view.connection_reopened(source, driver, cx));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::builder::{BinaryBuilder, BooleanBuilder, Int64Builder, StringBuilder};
    use arrow_array::{ArrayRef, Int64Array, StringArray};
    use arrow_schema::{DataType, Field, Schema};

    #[test]
    fn arguments_are_quoted_for_the_console_parser() {
        assert_eq!(quote_arg("plain"), "\"plain\"");
        assert_eq!(quote_arg("a \"b\" \\ c\nd"), "\"a \\\"b\\\" \\\\ c\nd\"");
        // What the driver's parser reads back is the original text.
        let parsed = crate_parse(&format!("PUBLISH {} {}", quote_arg("ch an"), quote_arg("he said \"hi\" \\o/")));
        assert_eq!(parsed, ["PUBLISH", "ch an", "he said \"hi\" \\o/"]);
    }

    /// The driver's command splitter, as the app depends on it (quotes group, a backslash escapes the next character).
    fn crate_parse(command: &str) -> Vec<String> {
        let (mut args, mut current, mut quoted, mut escaped) = (Vec::new(), String::new(), false, false);
        for ch in command.chars() {
            if escaped {
                current.push(ch);
                escaped = false;
            } else if ch == '\\' && quoted {
                escaped = true;
            } else if ch == '"' {
                quoted = !quoted;
            } else if ch.is_whitespace() && !quoted {
                if !current.is_empty() {
                    args.push(std::mem::take(&mut current));
                }
            } else {
                current.push(ch);
            }
        }
        args.push(current);
        args
    }

    #[test]
    fn a_preview_is_one_short_escaped_line() {
        assert_eq!(preview_of(b"{\"a\":1}"), "{\"a\":1}");
        assert_eq!(preview_of(b"line one\nline two\r\n"), "line one\\nline two\\r\\n");
        assert_eq!(preview_of(&[0xac, 0xed, b'x']), "\\xac\\xedx");
        assert_eq!(preview_of(b"a\x00b\x1b[0m\x7f"), "a\\x00b\\x1b[0m\\x7f", "control characters of valid text are escaped too");
        let long = "é".repeat(500);
        let shown = preview_of(long.as_bytes());
        assert_eq!(shown.chars().count(), PREVIEW_CHARS);
        assert!(shown.ends_with('\u{2026}'));
        assert_eq!(preview_of("é".repeat(PREVIEW_CHARS).as_bytes()).chars().count(), PREVIEW_CHARS, "exactly the limit is not cut");
    }

    /// `(seq, pattern, channel, payload, truncated)`.
    type Row<'a> = (i64, Option<&'a str>, &'a str, &'a [u8], bool);

    fn poll_batch(rows: &[Row<'_>], dropped: i64) -> RecordBatch {
        let mut seq = Int64Builder::new();
        let mut received = Int64Builder::new();
        let mut kind = StringBuilder::new();
        let mut pattern = StringBuilder::new();
        let mut channel = BinaryBuilder::new();
        let mut payload = BinaryBuilder::new();
        let mut truncated = BooleanBuilder::new();
        let mut total = Int64Builder::new();
        for (n, pat, chan, data, cut) in rows {
            seq.append_value(*n);
            received.append_value(1_700_000_000_000 + n);
            kind.append_value(if pat.is_some() { "pmessage" } else { "message" });
            pattern.append_option(*pat);
            channel.append_value(chan.as_bytes());
            payload.append_value(data);
            truncated.append_value(*cut);
            total.append_value(dropped);
        }
        let schema = Arc::new(Schema::new(vec![
            Field::new("seq", DataType::Int64, false),
            Field::new("received_ms", DataType::Int64, false),
            Field::new("kind", DataType::Utf8, false),
            Field::new("pattern", DataType::Utf8, true),
            Field::new("channel", DataType::Binary, false),
            Field::new("payload", DataType::Binary, false),
            Field::new("truncated", DataType::Boolean, false),
            Field::new("dropped", DataType::Int64, false),
        ]));
        let columns: Vec<ArrayRef> = vec![
            Arc::new(seq.finish()),
            Arc::new(received.finish()),
            Arc::new(kind.finish()),
            Arc::new(pattern.finish()),
            Arc::new(channel.finish()),
            Arc::new(payload.finish()),
            Arc::new(truncated.finish()),
            Arc::new(total.finish()),
        ];
        RecordBatch::try_new(schema, columns).unwrap()
    }

    #[test]
    fn a_poll_page_becomes_messages_with_previews_and_the_dropped_total() {
        let batch = poll_batch(&[(5, None, "news", b"hello\n", false), (6, Some("n*"), "news", &[0xff, b'{'], true)], 4);
        let reply = parse_poll(&batch).unwrap();
        assert_eq!(reply.dropped, 4);
        assert_eq!(reply.messages.len(), 2);
        assert_eq!((reply.messages[0].seq, reply.messages[0].pattern.clone()), (5, None));
        assert_eq!(reply.messages[0].preview, "hello\\n");
        assert_eq!(reply.messages[1].pattern.as_deref(), Some("n*"));
        assert_eq!(reply.messages[1].payload, [0xff, b'{']);
        assert_eq!(reply.messages[1].preview, "\\xff{");
        assert!(reply.messages[1].truncated);
        assert_eq!(parse_poll(&poll_batch(&[], 0)).unwrap(), PollReply::default());
        assert!(parse_poll(&RecordBatch::new_empty(Arc::new(Schema::empty()))).is_none());
    }

    #[test]
    fn the_slowlog_pages_become_entries_and_a_summary() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("time", DataType::Int64, false),
            Field::new("duration_us", DataType::Int64, false),
            Field::new("command", DataType::Utf8, false),
            Field::new("client", DataType::Utf8, true),
            Field::new("client_name", DataType::Utf8, true),
        ]));
        let columns: Vec<ArrayRef> = vec![
            Arc::new(Int64Array::from(vec![2, 1])),
            Arc::new(Int64Array::from(vec![2000, 1000])),
            Arc::new(Int64Array::from(vec![15, 9])),
            Arc::new(StringArray::from(vec!["GET k", "SET k v"])),
            Arc::new(StringArray::from(vec![Some("1.2.3.4:5"), None])),
            Arc::new(StringArray::from(vec![None, Some("w")])),
        ];
        let entries = parse_entries(&RecordBatch::try_new(schema, columns).unwrap()).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0], SlowlogEntry { id: 2, time_ms: 2000, duration_us: 15, command: "GET k".into(), client: Some("1.2.3.4:5".into()), client_name: None, node: None });
        assert_eq!(entries[1].client_name.as_deref(), Some("w"));

        let schema = Arc::new(Schema::new(vec![
            Field::new("len", DataType::Int64, false),
            Field::new("log_slower_than", DataType::Int64, true),
            Field::new("max_len", DataType::Int64, true),
        ]));
        let columns: Vec<ArrayRef> = vec![Arc::new(Int64Array::from(vec![37])), Arc::new(Int64Array::from(vec![None])), Arc::new(Int64Array::from(vec![Some(128)]))];
        let summary = parse_summary(&RecordBatch::try_new(schema, columns).unwrap()).unwrap();
        assert_eq!(summary, SlowlogSummary { len: 37, threshold_us: None, max_len: Some(128) });
    }
}
