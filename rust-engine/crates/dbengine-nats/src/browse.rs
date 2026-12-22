//! `nats.messages`: the messages of a stream, and the reader that the Key-Value history and
//! listing share.
//!
//! The reader asks the server for an **ephemeral pull consumer** (no durable name, memory
//! storage, a short inactive threshold), reads one page through it and deletes it, so browsing
//! leaves nothing behind on the server, and a stream's consumers list never shows a browse. A read
//! that is cancelled (its future dropped) deletes its consumer from the drop; the server's inactive
//! threshold is the net under that.
//!
//! `payload` of `nats.messages` (`object` is the stream):
//!
//! * `start`: `last` (the default: the newest messages, shown oldest first), `first`, `seq`
//!   (`seq` names it) or `time` (`time`: RFC 3339, or unix milliseconds);
//! * `subject`: a filter, wildcards allowed (`orders.*`, `orders.>`);
//! * `before_seq`: with `start: last`, the newest messages with a sequence below it (the page
//!   before the one shown);
//! * `full`: do not cut `data` (a page of one message, to show it whole);
//! * `limit` of the request: how many messages (default 100, at most 10 000).
//!
//! Columns: `seq`, `subject`, `data` (cut at 64 KiB: then `truncated`), `time`, `size` (bytes of the
//! whole message), `truncated`, `format` (`json`, `text` or `base64`) and `headers` (a JSON object
//! text). The page's `truncated` flag says there are more messages in the direction read.
//!
//! A read looks at no more than a window it can name: going back it reads the span `[start, end]`
//! below the page it was asked for (widening it by four while the filter finds too few), going
//! forward it stops at the page, so a deep page of a huge stream costs the page, not the stream.

use crate::payload::{cut, describe, headers_text, micros};
use crate::table::{Cell, Kind, Table};
use crate::{bad_request, output, page_rows, payload_of, text_of, NatsConn, PageSource};
use async_nats::jetstream::consumer::{pull, AckPolicy, DeliverPolicy};
use async_nats::jetstream::stream::Stream;
use engine_driver_kit::api::QueryRequest;
use engine_driver_kit::{BackendError, QueryOutput};
use futures_util::StreamExt;
use serde_json::Value;
use std::collections::VecDeque;
use std::time::Duration;
use time::OffsetDateTime;

/// The bytes of a message's data the grid holds; the rest is read when the row is opened (`full`).
pub(crate) const MAX_DATA: usize = 64 << 10;
/// Messages one fetch asks for, and the bytes it may carry.
const FETCH_BATCH: u64 = 1_000;
const FETCH_BYTES: usize = 32 << 20;
const FETCH_WAIT: Duration = Duration::from_secs(5);
/// The most messages one read looks at; past it the read stops and says there is more.
const MAX_SCAN: u64 = 200_000;
/// The same for a read that carries no payloads (a key listing reads the headers of every key; the values are fetched for the page).
const MAX_KEY_SCAN: u64 = 5_000_000;
/// Values fetched at once for a page of keys.
const VALUE_FETCHES: usize = 16;

/// A message read from a stream.
#[derive(Debug, Clone)]
pub(crate) struct Msg {
    pub seq: u64,
    pub subject: String,
    pub time_us: i64,
    pub headers: Option<async_nats::HeaderMap>,
    /// The data, cut at [`MAX_DATA`] unless the read asked for it whole.
    pub data: Vec<u8>,
    /// The size of the message's data before the cut.
    pub size: usize,
}

impl Msg {
    pub(crate) fn truncated(&self) -> bool {
        self.data.len() < self.size
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Start {
    First,
    Last,
    Seq(u64),
    Time(OffsetDateTime),
    LastPerSubject,
}

pub(crate) struct Read<'a> {
    pub stream: &'a str,
    pub filter: Option<&'a str>,
    pub start: Start,
    /// With [`Start::Last`]: only messages below this sequence.
    pub before: Option<u64>,
    /// With [`Start::LastPerSubject`]: only messages above this sequence (the page after the one shown).
    pub after: u64,
    /// With [`Start::LastPerSubject`]: leave out a key's delete and purge markers (they do not count toward the page).
    pub live_only: bool,
    /// Keep `data` whole.
    pub full: bool,
    /// Look at no more messages than this (the default is the driver's own cap; a test lowers it).
    pub scan_cap: Option<u64>,
    pub take: usize,
}

pub(crate) struct Page {
    pub messages: Vec<Msg>,
    /// More messages exist in the direction read.
    pub more: bool,
    /// The messages of the stream, when the page says (no filter, the whole stream).
    pub stream_messages: u64,
    /// The sequence the read got to: with an empty page that says there is more, where the next read starts.
    pub reached: u64,
}

fn consumer_name() -> String {
    format!("tablex-browse-{}", nuid::next())
}

type Consumer = async_nats::jetstream::consumer::Consumer<pull::Config>;

/// An ephemeral consumer that is deleted when the read ends: by [`Browse::finish`] when it does, by the drop when the read was
/// cancelled (the delete then goes to the runtime, which is still there while a driver call runs).
struct Browse {
    stream: Stream,
    name: String,
    live: bool,
}

impl Browse {
    async fn finish(mut self) {
        self.live = false;
        // Best effort: one that is not deleted goes by itself after its inactive threshold.
        let _ = self.stream.delete_consumer(&self.name).await;
    }
}

impl Drop for Browse {
    fn drop(&mut self) {
        if self.live {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let (stream, name) = (self.stream.clone(), self.name.clone());
                runtime.spawn(async move {
                    let _ = stream.delete_consumer(&name).await;
                });
            }
        }
    }
}

async fn open_consumer(stream: &Stream, filter: Option<&str>, policy: DeliverPolicy, headers_only: bool) -> Result<(Consumer, u64, Browse), BackendError> {
    let name = consumer_name();
    let config = pull::Config {
        name: Some(name.clone()),
        deliver_policy: policy,
        ack_policy: AckPolicy::None,
        filter_subject: filter.unwrap_or_default().to_owned(),
        inactive_threshold: Duration::from_secs(30),
        memory_storage: true,
        num_replicas: 1,
        headers_only,
        ..Default::default()
    };
    let consumer = stream.create_consumer(config).await.map_err(|error| BackendError::new(format!("cannot read the stream: {error}")))?;
    let pending = consumer.cached_info().num_pending;
    Ok((consumer, pending, Browse { stream: stream.clone(), name, live: true }))
}

/// What a pull keeps and where it stops.
struct Pull<'a> {
    /// At most this many kept messages (see `tail`).
    limit: usize,
    /// Keep the last `limit`, dropping the earliest, instead of stopping at the first `limit`.
    tail: bool,
    /// Stop after this stream sequence.
    until: Option<u64>,
    /// Skip messages up to this sequence.
    after: u64,
    /// The consumer's `num_pending` when it was made: what there is to read at most.
    pending: u64,
    /// Look at no more than this many messages.
    scan: u64,
    keep: &'a dyn Fn(&Msg) -> bool,
    full: bool,
    /// The bytes one fetch may carry: room for the largest message the server takes.
    max_bytes: usize,
}

struct Pulled {
    kept: Vec<Msg>,
    /// The read got to the end of what there was to read.
    reached_end: bool,
    /// The last sequence looked at, kept or not.
    last_seq: u64,
}

/// Reads the consumer in fetches of at most [`FETCH_BATCH`] messages; the messages kept, and whether the read reached the end of what
/// there was to read (`false`: it stopped at its limit or its scan cap).
async fn pull_messages(consumer: &Consumer, plan: &Pull<'_>) -> Result<Pulled, BackendError> {
    let mut kept: VecDeque<Msg> = VecDeque::new();
    let mut scanned = 0u64;
    let mut stopped_early = false;
    let mut drained = false;
    let mut last_seq = 0u64;
    // Messages up to `after` are passed over without counting toward the cap, so a read that goes on from a cursor makes progress.
    let mut looked = 0u64;
    'fetches: while scanned < plan.pending && looked < plan.scan {
        let want = (plan.pending - scanned).min(FETCH_BATCH);
        let mut batch = consumer
            .fetch()
            .max_messages(usize::try_from(want).unwrap_or(usize::MAX))
            .max_bytes(plan.max_bytes)
            .expires(FETCH_WAIT)
            .messages()
            .await
            .map_err(|error| BackendError::new(format!("cannot read the stream: {error}")))?;
        let mut got = 0u64;
        while let Some(next) = batch.next().await {
            let message = next.map_err(|error| BackendError::new(format!("reading the stream failed: {error}")))?;
            let info = message.info().map_err(|error| BackendError::new(format!("a message without its stream position: {error}")))?;
            let (seq, published) = (info.stream_sequence, info.published);
            got += 1;
            scanned += 1;
            last_seq = seq;
            if plan.until.is_some_and(|until| seq > until) {
                break 'fetches;
            }
            if seq <= plan.after {
                continue;
            }
            looked += 1;
            let inner = message.message;
            let size = if inner.payload.is_empty() { announced_size(inner.headers.as_ref()) } else { inner.payload.len() };
            let data = if plan.full { inner.payload.to_vec() } else { cut(&inner.payload, MAX_DATA).to_vec() };
            let item = Msg { seq, subject: inner.subject.to_string(), time_us: micros(published), headers: inner.headers, data, size };
            if !(plan.keep)(&item) {
                if looked >= plan.scan {
                    break 'fetches;
                }
                continue;
            }
            kept.push_back(item);
            if kept.len() > plan.limit {
                if plan.tail {
                    kept.pop_front();
                } else {
                    stopped_early = true;
                    break 'fetches;
                }
            }
            if looked >= plan.scan {
                break 'fetches;
            }
        }
        // A fetch that brought nothing is a server with nothing more to say (or one that did not answer in time).
        if got == 0 {
            drained = true;
            break;
        }
    }
    Ok(Pulled { kept: kept.into(), reached_end: !stopped_early && (scanned >= plan.pending || drained), last_seq })
}

/// The size a headers-only message says its payload had.
fn announced_size(headers: Option<&async_nats::HeaderMap>) -> usize {
    headers.and_then(|headers| headers.get("Nats-Msg-Size")).and_then(|size| size.as_str().parse().ok()).unwrap_or(0)
}

/// The values of `entries` (read with their headers only), fetched by sequence a few at a time: the page pays for its own values and
/// not for the ones it skipped. An entry that went since (a key written again) is left out.
async fn with_values(stream: &Stream, entries: Vec<Msg>, full: bool) -> Result<Vec<Msg>, BackendError> {
    let fetched: Vec<_> = futures_util::stream::iter(entries)
        .map(|entry| async move { (stream.get_raw_message(entry.seq).await, entry) })
        .buffered(VALUE_FETCHES)
        .collect()
        .await;
    let mut out = Vec::with_capacity(fetched.len());
    for (result, mut entry) in fetched {
        match result {
            Ok(raw) => {
                entry.size = raw.payload.len();
                entry.data = if full { raw.payload.to_vec() } else { cut(&raw.payload, MAX_DATA).to_vec() };
                out.push(entry);
            }
            Err(error) if matches!(error.kind(), async_nats::jetstream::stream::LastRawMessageErrorKind::NoMessageFound) => {}
            Err(error) => return Err(BackendError::new(format!("cannot read a value: {error}"))),
        }
    }
    Ok(out)
}

fn policy_of(start: &Start) -> DeliverPolicy {
    match start {
        Start::First | Start::Last => DeliverPolicy::All,
        Start::Seq(seq) => DeliverPolicy::ByStartSequence { start_sequence: (*seq).max(1) },
        Start::Time(time) => DeliverPolicy::ByStartTime { start_time: *time },
        Start::LastPerSubject => DeliverPolicy::LastPerSubject,
    }
}

pub(crate) async fn read(connection: &NatsConn, read: &Read<'_>) -> Result<Page, BackendError> {
    let js = async_nats::jetstream::new(connection.client.clone());
    let stream = js.get_stream(read.stream).await.map_err(|error| {
        let text = error.to_string();
        if text.contains("not found") {
            BackendError::with_code("query.not_found", format!("the stream `{}` does not exist", read.stream))
        } else {
            BackendError::new(format!("cannot open the stream `{}`: {text}", read.stream))
        }
    })?;
    let state = stream.cached_info().state.clone();
    let (first, last) = (state.first_sequence, state.last_sequence);
    let empty = |messages: u64| Page { messages: Vec::new(), more: false, stream_messages: messages, reached: 0 };
    let max_bytes = FETCH_BYTES.max(connection.client.max_payload());
    if state.messages == 0 {
        return Ok(empty(0));
    }
    let take = read.take.max(1);
    // A start after the newest message has nothing to read (the server would not say so itself).
    if matches!(&read.start, Start::Time(start) if *start > state.last_timestamp) {
        return Ok(empty(state.messages));
    }
    let all = |_: &Msg| true;
    match read.start {
        Start::Last => {
            let end = read.before.map_or(last, |before| before.saturating_sub(1).min(last));
            if end < first {
                return Ok(empty(state.messages));
            }
            let mut window = (take as u64).saturating_mul(4).max(256);
            let mut scanned_total = 0u64;
            loop {
                let start = end.saturating_sub(window - 1).max(first).max(1);
                let (consumer, pending, guard) = open_consumer(&stream, read.filter, DeliverPolicy::ByStartSequence { start_sequence: start }, false).await?;
                // The consumer counts to the end of the stream; the window is `[start, end]`.
                let span = end - start + 1;
                let plan = Pull { limit: take + 1, tail: true, until: Some(end), after: 0, pending, scan: span.min(pending), keep: &all, full: read.full, max_bytes };
                let found = pull_messages(&consumer, &plan).await;
                guard.finish().await;
                let mut found = found?.kept;
                scanned_total += span.min(pending);
                if found.len() > take {
                    let skip = found.len() - take;
                    found.drain(..skip);
                    return Ok(Page { messages: found, more: true, stream_messages: state.messages, reached: 0 });
                }
                if start <= first {
                    return Ok(Page { messages: found, more: false, stream_messages: state.messages, reached: 0 });
                }
                if scanned_total >= MAX_SCAN {
                    // The filter is sparse here: what was found, and the older part left unread.
                    return Ok(Page { messages: found, more: true, stream_messages: state.messages, reached: 0 });
                }
                window = window.saturating_mul(4);
            }
        }
        ref start => {
            // A listing of the last message of every subject (a bucket's keys) reads their headers only, which say what each one is
            // and how big; the values are then fetched for the page. Reading every value to skip it would cost the bucket per page.
            let keys = matches!(start, Start::LastPerSubject);
            let (consumer, pending, guard) = open_consumer(&stream, read.filter, policy_of(start), keys).await?;
            let live_only = read.live_only;
            let keep = move |message: &Msg| !live_only || crate::kv::operation_of(message) == "PUT";
            let scan = read.scan_cap.unwrap_or(if keys { MAX_KEY_SCAN } else { MAX_SCAN });
            let plan = Pull { limit: take, tail: false, until: None, after: read.after, pending, scan, keep: &keep, full: read.full, max_bytes };
            let found = pull_messages(&consumer, &plan).await;
            guard.finish().await;
            let Pulled { kept: mut found, reached_end, last_seq } = found?;
            // One more than the page is asked for: its presence is what says there is a next page.
            let more = found.len() > take || !reached_end;
            found.truncate(take);
            if keys {
                found = with_values(&stream, found, read.full).await?;
            }
            Ok(Page { messages: found, more, stream_messages: state.messages, reached: last_seq })
        }
    }
}

/// `2024-05-01T12:00:00Z` or unix milliseconds.
pub(crate) fn parse_time(value: &Value) -> Result<OffsetDateTime, BackendError> {
    match value {
        Value::Number(number) => {
            let millis = number.as_i64().ok_or_else(|| bad_request("`time` is not a whole number of milliseconds"))?;
            OffsetDateTime::from_unix_timestamp_nanos(i128::from(millis) * 1_000_000).map_err(|_| bad_request("`time` is out of range"))
        }
        Value::String(text) => OffsetDateTime::parse(text.trim(), &time::format_description::well_known::Rfc3339)
            .map_err(|_| bad_request(format!("`time` must be RFC 3339 (2024-05-01T12:00:00Z), got `{text}`"))),
        _ => Err(bad_request("`time` must be RFC 3339 text or unix milliseconds")),
    }
}

pub(crate) fn message_table(messages: &[Msg]) -> Table {
    let mut table = Table::new(&[
        ("seq", Kind::Int),
        ("subject", Kind::Text),
        // The payload comes right after the subject: in a narrow window it is what is seen next to them.
        ("data", Kind::Text),
        ("time", Kind::Time),
        ("size", Kind::Int),
        ("truncated", Kind::Bool),
        ("format", Kind::Text),
        ("headers", Kind::Text),
    ]);
    for message in messages {
        let (data, format) = describe(&message.data);
        table.push(vec![
            message.seq.into(),
            message.subject.clone().into(),
            data.into(),
            Cell::Time(message.time_us),
            message.size.into(),
            message.truncated().into(),
            format.into(),
            headers_text(message.headers.as_ref()).into(),
        ]);
    }
    table
}

pub(crate) async fn messages(connection: &NatsConn, request: &QueryRequest) -> Result<QueryOutput<PageSource>, BackendError> {
    let payload = payload_of(request);
    let stream = request.object.as_deref().map(str::trim).filter(|name| !name.is_empty()).ok_or_else(|| bad_request("`object` names the stream"))?;
    let start = match text_of(payload, "start").unwrap_or("last") {
        "last" => Start::Last,
        "first" => Start::First,
        "seq" | "sequence" => Start::Seq(payload.get("seq").and_then(Value::as_u64).filter(|seq| *seq > 0).ok_or_else(|| bad_request("`seq` must be a sequence number of 1 or more"))?),
        "time" => Start::Time(parse_time(payload.get("time").ok_or_else(|| bad_request("start `time` needs `time`"))?)?),
        other => return Err(bad_request(format!("`start` is last, first, seq or time, got `{other}`"))),
    };
    let before = payload.get("before_seq").and_then(Value::as_u64).filter(|seq| *seq > 0);
    let filter = text_of(payload, "subject");
    let full = payload.get("full").and_then(Value::as_bool) == Some(true);
    let page = read(connection, &Read { stream, filter, start: start.clone(), before, after: 0, live_only: false, full, scan_cap: None, take: page_rows(request.limit) as usize }).await?;
    let whole = filter.is_none() && before.is_none() && matches!(start, Start::First | Start::Last);
    let total = whole.then_some(page.stream_messages);
    output(message_table(&page.messages), total, page.more, PageSource::Messages(stream.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_is_rfc3339_or_unix_milliseconds() {
        let a = parse_time(&serde_json::json!("2024-05-01T12:00:00Z")).unwrap();
        let b = parse_time(&serde_json::json!(1_714_564_800_000i64)).unwrap();
        assert_eq!(a, b);
        assert!(parse_time(&serde_json::json!("yesterday")).is_err());
        assert!(parse_time(&serde_json::json!(true)).is_err());
        assert!(parse_time(&serde_json::json!(1.5)).is_err());
    }

    #[test]
    fn a_message_row_holds_its_text_headers_and_format() {
        let mut headers = async_nats::HeaderMap::new();
        headers.insert("Content-Type", "application/json");
        let table = message_table(&[
            Msg { seq: 4, subject: "a.b".into(), time_us: 5, headers: Some(headers), data: br#"{"x":1}"#.to_vec(), size: 7 },
            Msg { seq: 5, subject: "a.c".into(), time_us: 6, headers: None, data: vec![0xff], size: 1 },
        ]);
        assert_eq!(table.len(), 2);
        let batch = table.finish().unwrap();
        use arrow_array::cast::AsArray;
        assert_eq!(batch.column(6).as_string::<i32>().value(0), "json");
        assert_eq!(batch.column(7).as_string::<i32>().value(0), r#"{"Content-Type":"application/json"}"#);
        assert!(batch.column(7).is_null(1));
        assert_eq!(batch.column(6).as_string::<i32>().value(1), "base64");
        assert_eq!(batch.column(2).as_string::<i32>().value(1), "/w==");
        assert!(!batch.column(5).as_boolean().value(0));
    }

    #[test]
    fn a_cut_message_says_so_and_keeps_its_real_size() {
        let message = Msg { seq: 1, subject: "a".into(), time_us: 0, headers: None, data: b"abc".to_vec(), size: 200_000 };
        assert!(message.truncated());
        use arrow_array::cast::AsArray;
        let batch = message_table(&[message]).finish().unwrap();
        assert!(batch.column(5).as_boolean().value(0));
        assert_eq!(batch.column(4).as_primitive::<arrow_array::types::Int64Type>().value(0), 200_000);
    }
}
