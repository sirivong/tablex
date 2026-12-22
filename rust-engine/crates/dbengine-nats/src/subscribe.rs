//! `nats.subscribe`: a live subscription as a long poll over `open_query`, like Redis Pub/Sub.
//!
//! The app opens a **dedicated session** for it and calls `nats.subscribe` in a loop. Each
//! subscription is a task of the driver that moves every message into one bounded buffer;
//! closing the session drops the state, which ends the subscriptions on the server.
//!
//! `payload`:
//!
//! * `subscribe`: the wanted subscriptions, each a subject (wildcards allowed) or
//!   `{"subject": "orders.*", "queue": "workers"}`. A subscription already there is left alone, so
//!   a caller may send its whole wanted set every time;
//! * `unsubscribe`: the subscriptions to end, each named by its subject, or by
//!   `subject` + `\u{0}` + `queue` when it was made with a queue group;
//! * `wait_ms` (default 500, at most 1000): how long to wait for a first message when none is
//!   buffered. The call returns as soon as one is;
//! * `limit` of the request (default 500, at most 1000): rows of the page; it also stops at 8 MiB.
//!
//! The page holds the oldest buffered messages first: `seq` (one more per message, so a gap is a
//! drop), `received` (the driver's clock), `subject`, `pattern` (the subscription that matched),
//! `reply`, `headers`, `size`, `format`, `data` (cut at 64 KiB), `truncated` and `dropped` (the
//! messages the buffer dropped since the session began, the same on every row).
//!
//! The buffer keeps 10 000 messages and 16 MiB; past that the oldest go and are counted: a slow
//! reader costs messages, never memory.
//!
//! A subscription the server refuses (`query.permission_denied`, on the call that asked for it, or
//! a later one when the permissions changed since) is ended; the others go on.

use crate::payload::{cut, describe, headers_text};
use crate::permissions::denied;
use crate::table::{Cell, Kind, Table};
use crate::{bad_request, output, payload_of, NatsConn, PageSource};
use engine_driver_kit::api::QueryRequest;
use engine_driver_kit::{BackendError, QueryOutput};
use futures_util::StreamExt;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

pub(crate) const MAX_MESSAGES: usize = 10_000;
pub(crate) const MAX_BUFFER_BYTES: usize = 16 << 20;
pub(crate) const MAX_PAYLOAD: usize = 64 << 10;
const MAX_WAIT_MS: u64 = 1_000;
const DEFAULT_WAIT_MS: u64 = 500;
const DEFAULT_ROWS: u64 = 500;
const MAX_ROWS: u64 = 1_000;
const MAX_PAGE_BYTES: usize = 8 << 20;
const MESSAGE_OVERHEAD: usize = 128;
/// Subscriptions one session may hold.
const MAX_SUBSCRIPTIONS: usize = 64;

#[derive(Debug, PartialEq)]
pub(crate) struct Received {
    seq: i64,
    received_us: i64,
    subject: String,
    pattern: String,
    reply: Option<String>,
    headers: Option<String>,
    size: usize,
    payload: Vec<u8>,
    truncated: bool,
}

impl Received {
    fn cost(&self) -> usize {
        MESSAGE_OVERHEAD + self.subject.len() + self.pattern.len() + self.payload.len() + self.headers.as_ref().map_or(0, String::len)
    }
}

/// The messages waiting for the next poll, bounded in count and bytes.
#[derive(Debug)]
pub(crate) struct Buffer {
    messages: VecDeque<Received>,
    bytes: usize,
    dropped: i64,
    next_seq: i64,
    max_messages: usize,
    max_bytes: usize,
}

impl Buffer {
    pub(crate) fn new(max_messages: usize, max_bytes: usize) -> Self {
        Self { messages: VecDeque::new(), bytes: 0, dropped: 0, next_seq: 1, max_messages, max_bytes }
    }

    pub(crate) fn push(&mut self, message: &async_nats::Message, pattern: &str) {
        let payload = cut(&message.payload, MAX_PAYLOAD);
        let truncated = payload.len() < message.payload.len();
        let received = Received {
            seq: self.next_seq,
            received_us: now_us(),
            subject: message.subject.to_string(),
            pattern: pattern.to_owned(),
            reply: message.reply.as_ref().map(ToString::to_string),
            headers: headers_text(message.headers.as_ref()),
            size: message.payload.len(),
            payload: payload.to_vec(),
            truncated,
        };
        self.next_seq += 1;
        self.bytes += received.cost();
        self.messages.push_back(received);
        // The newest message always stays, however large.
        while self.messages.len() > 1 && (self.messages.len() > self.max_messages || self.bytes > self.max_bytes) {
            if let Some(oldest) = self.messages.pop_front() {
                self.bytes -= oldest.cost();
                self.dropped += 1;
            }
        }
    }

    fn take(&mut self, rows: usize) -> Vec<Received> {
        let mut taken = Vec::new();
        let mut page_bytes = 0;
        while taken.len() < rows {
            let Some(next) = self.messages.front() else { break };
            if !taken.is_empty() && page_bytes + next.payload.len() > MAX_PAGE_BYTES {
                break;
            }
            let message = self.messages.pop_front().expect("peeked above");
            self.bytes -= message.cost();
            page_bytes += message.payload.len();
            taken.push(message);
        }
        taken
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }
}

struct Shared {
    buffer: Mutex<Buffer>,
    ready: tokio::sync::Notify,
}

impl Shared {
    fn buffer(&self) -> std::sync::MutexGuard<'_, Buffer> {
        self.buffer.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The subscriptions of one driver session.
pub(crate) struct State {
    shared: Arc<Shared>,
    /// `subject` or `subject\0queue` -> its reader.
    tasks: HashMap<String, Reader>,
}

/// One subscription: the task that reads it, and what tells whether the server refused it.
struct Reader {
    task: tokio::task::JoinHandle<()>,
    mark: u64,
    subject: String,
    queue: Option<String>,
}

impl Drop for Reader {
    /// Ends the task, which drops its subscriber and so the subscription on the server.
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn now_us() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |elapsed| i64::try_from(elapsed.as_micros()).unwrap_or(i64::MAX))
}

/// The key of a subscription.
fn key_of(subject: &str, queue: Option<&str>) -> String {
    match queue {
        Some(queue) => format!("{subject}\u{0}{queue}"),
        None => subject.to_owned(),
    }
}

/// A subject to subscribe to: wildcards allowed, but well formed.
pub(crate) fn subscription_subject(subject: &str) -> Result<&str, BackendError> {
    let subject = subject.trim();
    if subject.is_empty() || subject.contains(char::is_whitespace) || subject.starts_with('.') || subject.ends_with('.') || subject.contains("..") {
        return Err(bad_request(format!("`{subject}` is not a valid subject")));
    }
    let tokens: Vec<&str> = subject.split('.').collect();
    for (index, token) in tokens.iter().enumerate() {
        if *token == ">" && index + 1 != tokens.len() {
            return Err(bad_request("`>` can only be the last token of a subject"));
        }
    }
    Ok(subject)
}

fn wanted(payload: &serde_json::Value, name: &str) -> Result<Vec<(String, Option<String>)>, BackendError> {
    let Some(list) = payload.get(name).and_then(serde_json::Value::as_array) else {
        return Ok(Vec::new());
    };
    list.iter()
        .map(|item| match item {
            serde_json::Value::String(subject) => Ok((subscription_subject(subject)?.to_owned(), None)),
            serde_json::Value::Object(object) => {
                let subject = object.get("subject").and_then(serde_json::Value::as_str).ok_or_else(|| bad_request("a subscription needs its `subject`"))?;
                let queue = object.get("queue").and_then(serde_json::Value::as_str).map(str::trim).filter(|queue| !queue.is_empty());
                if queue.is_some_and(|queue| queue.contains(char::is_whitespace)) {
                    return Err(bad_request("a queue group name has no spaces"));
                }
                Ok((subscription_subject(subject)?.to_owned(), queue.map(str::to_owned)))
            }
            _ => Err(bad_request("a subscription is a subject or {subject, queue}")),
        })
        .collect()
}

/// `true`: a new subscription was made.
async fn start(connection: &NatsConn, state: &mut State, subject: &str, queue: Option<&str>) -> Result<bool, BackendError> {
    let key = key_of(subject, queue);
    if state.tasks.contains_key(&key) {
        return Ok(false);
    }
    if state.tasks.len() >= MAX_SUBSCRIPTIONS {
        return Err(bad_request(format!("a session holds at most {MAX_SUBSCRIPTIONS} subscriptions")));
    }
    let mark = connection.violations.mark();
    let mut subscriber = match queue {
        Some(queue) => connection.client.queue_subscribe(subject.to_owned(), queue.to_owned()).await,
        None => connection.client.subscribe(subject.to_owned()).await,
    }
    .map_err(|error| BackendError::new(format!("cannot subscribe to `{subject}`: {error}")))?;
    // The server has the subscription before the first poll returns.
    connection.client.flush().await.map_err(|error| BackendError::new(format!("cannot subscribe to `{subject}`: {error}")))?;
    let shared = Arc::clone(&state.shared);
    let pattern = subject.to_owned();
    let task = tokio::spawn(async move {
        while let Some(message) = subscriber.next().await {
            shared.buffer().push(&message, &pattern);
            shared.ready.notify_one();
        }
    });
    state.tasks.insert(key, Reader { task, mark, subject: subject.to_owned(), queue: queue.map(str::to_owned) });
    Ok(true)
}

pub(crate) async fn poll(connection: &NatsConn, request: &QueryRequest) -> Result<QueryOutput<PageSource>, BackendError> {
    let payload = payload_of(request);
    let subscribe = wanted(payload, "subscribe")?;
    let unsubscribe: Vec<String> = payload
        .get("unsubscribe")
        .and_then(serde_json::Value::as_array)
        .map(|list| list.iter().filter_map(serde_json::Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default();
    let wait = Duration::from_millis(payload.get("wait_ms").and_then(serde_json::Value::as_u64).unwrap_or(DEFAULT_WAIT_MS).min(MAX_WAIT_MS));
    let rows = if request.limit == 0 { DEFAULT_ROWS } else { request.limit.min(MAX_ROWS) } as usize;

    let mut guard = connection.subscriptions.lock().await;
    let state = guard.get_or_insert_with(|| State {
        shared: Arc::new(Shared { buffer: Mutex::new(Buffer::new(MAX_MESSAGES, MAX_BUFFER_BYTES)), ready: tokio::sync::Notify::new() }),
        tasks: HashMap::new(),
    });
    for key in &unsubscribe {
        state.tasks.remove(key);
    }
    let mut added = false;
    for (subject, queue) in &subscribe {
        added |= start(connection, state, subject, queue.as_deref()).await?;
    }
    if added {
        // With no answer the subscriptions stand: every later poll looks for a refusal again.
        connection.violations.round_trip(&connection.client).await;
    }
    let refused = state
        .tasks
        .iter()
        .find(|(_, reader)| connection.violations.subscribed(reader.mark, &reader.subject, reader.queue.as_deref()))
        .map(|(key, reader)| (key.clone(), reader.subject.clone()));
    if let Some((key, subject)) = refused {
        state.tasks.remove(&key);
        return Err(denied("query", "subscribe to", &subject));
    }
    let shared = Arc::clone(&state.shared);
    drop(guard);

    // Waiting for a first message: the notification is taken before the buffer is looked at, so
    // one that arrives in between is not missed.
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let notified = shared.ready.notified();
        if !shared.buffer().is_empty() || tokio::time::Instant::now() >= deadline {
            break;
        }
        let _ = tokio::time::timeout_at(deadline, notified).await;
    }
    let (taken, dropped) = {
        let mut buffer = shared.buffer();
        (buffer.take(rows), buffer.dropped)
    };
    let mut table = Table::new(&[
        ("seq", Kind::Int),
        ("received", Kind::Time),
        ("subject", Kind::Text),
        ("pattern", Kind::Text),
        ("reply", Kind::Text),
        ("headers", Kind::Text),
        ("size", Kind::Int),
        ("format", Kind::Text),
        ("data", Kind::Text),
        ("truncated", Kind::Bool),
        ("dropped", Kind::Int),
    ]);
    for message in taken {
        let (data, format) = describe(&message.payload);
        table.push(vec![
            message.seq.into(),
            Cell::Time(message.received_us),
            message.subject.into(),
            message.pattern.into(),
            message.reply.into(),
            message.headers.into(),
            message.size.into(),
            format.into(),
            data.into(),
            message.truncated.into(),
            dropped.into(),
        ]);
    }
    output(table, None, false, PageSource::Plain)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(subject: &str, payload: &[u8]) -> async_nats::Message {
        async_nats::Message {
            subject: subject.into(),
            reply: None,
            payload: payload.to_vec().into(),
            headers: None,
            status: None,
            description: None,
            length: payload.len(),
        }
    }

    #[test]
    fn the_buffer_drops_the_oldest_and_counts_them() {
        let mut buffer = Buffer::new(3, usize::MAX);
        for n in 0..5 {
            buffer.push(&message("a", format!("m{n}").as_bytes()), "a");
        }
        assert_eq!(buffer.dropped, 2);
        let taken = buffer.take(10);
        assert_eq!(taken.iter().map(|m| m.seq).collect::<Vec<_>>(), [3, 4, 5], "a gap in `seq` is what was dropped");
        assert!(buffer.is_empty() && buffer.bytes == 0);
    }

    #[test]
    fn the_newest_message_stays_however_large_and_a_payload_is_cut() {
        let mut buffer = Buffer::new(10, 1000);
        buffer.push(&message("a", &vec![b'x'; MAX_PAYLOAD + 10]), "a");
        let taken = buffer.take(10);
        assert_eq!(taken.len(), 1);
        assert!(taken[0].truncated);
        assert_eq!(taken[0].payload.len(), MAX_PAYLOAD);
        assert_eq!(taken[0].size, MAX_PAYLOAD + 10);
        // A cut inside a character drops the character, so a text stays a text.
        buffer.push(&message("a", "é".repeat(MAX_PAYLOAD).as_bytes()), "a");
        buffer.push(&message("a", format!("a{}", "é".repeat(MAX_PAYLOAD)).as_bytes()), "a");
        for taken in buffer.take(10) {
            assert!(taken.truncated);
            assert_eq!(describe(&taken.payload).1, "text");
        }
    }

    #[test]
    fn a_page_stops_at_its_byte_budget_but_always_takes_one() {
        let mut buffer = Buffer::new(100, usize::MAX);
        for _ in 0..3 {
            buffer.push(&message("a", &vec![b'x'; 40 << 10]), "a");
        }
        assert_eq!(buffer.take(100).len(), 3, "3 x 40 KiB fits in a page");
        let mut buffer = Buffer::new(1000, usize::MAX);
        for _ in 0..300 {
            buffer.push(&message("a", &vec![b'x'; 60 << 10]), "a");
        }
        let page = buffer.take(1000);
        assert!(page.len() < 300 && page.len() > 100, "{}", page.len());
    }

    #[test]
    fn wanted_subscriptions_are_checked() {
        let list = wanted(&serde_json::json!({"subscribe": ["a.*", {"subject": "b.>", "queue": "q"}]}), "subscribe").unwrap();
        assert_eq!(list, [("a.*".to_owned(), None), ("b.>".to_owned(), Some("q".to_owned()))]);
        assert!(wanted(&serde_json::json!({"subscribe": ["a.>.b"]}), "subscribe").is_err());
        assert!(wanted(&serde_json::json!({"subscribe": ["a b"]}), "subscribe").is_err());
        assert!(wanted(&serde_json::json!({"subscribe": [{"subject": "a", "queue": "q r"}]}), "subscribe").is_err());
        assert!(wanted(&serde_json::json!({"subscribe": [5]}), "subscribe").is_err());
        assert!(wanted(&serde_json::json!({}), "subscribe").unwrap().is_empty());
        assert_eq!(key_of("a", Some("q")), "a\u{0}q");
    }
}
