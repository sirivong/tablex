//! `nats.messages`: the messages of a stream, and the reader that the Key-Value history and
//! listing share.
//!
//! The reader asks the server for an **ephemeral pull consumer** (no durable name, memory
//! storage, a short inactive threshold), reads one page through it and deletes it, so browsing
//! leaves nothing behind on the server, and a stream's consumers list never shows a browse.
//!
//! `payload` of `nats.messages` (`object` is the stream):
//!
//! * `start`: `last` (the default: the newest messages, shown oldest first), `first`, `seq`
//!   (`seq` names it) or `time` (`time`: RFC 3339, or unix milliseconds);
//! * `subject`: a filter, wildcards allowed (`orders.*`, `orders.>`);
//! * `before_seq`: with `start: last`, the newest messages with a sequence below it (the page
//!   before the one shown);
//! * `limit` of the request: how many messages (default 100, at most 10 000).
//!
//! Columns: `seq`, `subject`, `time`, `headers` (a JSON object text), `size`, `format` (`json`,
//! `text` or `base64`), `data`. `truncated` says there are more messages in the direction read.

use crate::payload::{describe, headers_text, micros};
use crate::table::{Cell, Kind, Table};
use crate::{bad_request, output, page_rows, payload_of, text_of, NatsConn, PageSource};
use async_nats::jetstream::consumer::{pull, AckPolicy, DeliverPolicy};
use engine_driver_kit::api::QueryRequest;
use engine_driver_kit::{BackendError, QueryOutput};
use futures_util::StreamExt;
use serde_json::Value;
use std::time::Duration;
use time::OffsetDateTime;

/// A message read from a stream.
#[derive(Debug, Clone)]
pub(crate) struct Msg {
    pub seq: u64,
    pub subject: String,
    pub time_us: i64,
    pub headers: Option<async_nats::HeaderMap>,
    pub data: Vec<u8>,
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
    pub take: usize,
}

pub(crate) struct Page {
    pub messages: Vec<Msg>,
    /// More messages exist in the direction read.
    pub more: bool,
    /// The messages of the stream, when the page says (no filter, the whole stream).
    pub stream_messages: u64,
}

/// The most messages one attempt of a backward read pulls in.
const MAX_WINDOW_READ: u64 = 20_000;
const FETCH_WAIT: Duration = Duration::from_secs(5);

fn consumer_name() -> String {
    format!("tablex-browse-{}", nuid::next())
}

async fn open_consumer(
    stream: &async_nats::jetstream::stream::Stream,
    filter: Option<&str>,
    policy: DeliverPolicy,
) -> Result<(async_nats::jetstream::consumer::Consumer<pull::Config>, u64), BackendError> {
    let name = consumer_name();
    let config = pull::Config {
        name: Some(name),
        deliver_policy: policy,
        ack_policy: AckPolicy::None,
        filter_subject: filter.unwrap_or_default().to_owned(),
        inactive_threshold: Duration::from_secs(30),
        memory_storage: true,
        num_replicas: 1,
        ..Default::default()
    };
    let consumer = stream.create_consumer(config).await.map_err(|error| BackendError::new(format!("cannot read the stream: {error}")))?;
    let pending = consumer.cached_info().num_pending;
    Ok((consumer, pending))
}

async fn drop_consumer(stream: &async_nats::jetstream::stream::Stream, name: &str) {
    // Best effort: an ephemeral consumer that is not deleted goes by itself after its inactive threshold.
    let _ = stream.delete_consumer(name).await;
}

/// Reads up to `count` messages of the consumer, and stops at `until` (a stream sequence).
async fn pull_messages(
    consumer: &async_nats::jetstream::consumer::Consumer<pull::Config>,
    count: usize,
    until: Option<u64>,
) -> Result<Vec<Msg>, BackendError> {
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut batch = consumer
        .fetch()
        .max_messages(count)
        .expires(FETCH_WAIT)
        .messages()
        .await
        .map_err(|error| BackendError::new(format!("cannot read the stream: {error}")))?;
    let mut messages = Vec::with_capacity(count.min(4096));
    while let Some(next) = batch.next().await {
        let message = next.map_err(|error| BackendError::new(format!("reading the stream failed: {error}")))?;
        let info = message.info().map_err(|error| BackendError::new(format!("a message without its stream position: {error}")))?;
        let (seq, published) = (info.stream_sequence, info.published);
        if until.is_some_and(|until| seq > until) {
            break;
        }
        let inner = message.message;
        messages.push(Msg {
            seq,
            subject: inner.subject.to_string(),
            time_us: micros(published),
            headers: inner.headers,
            data: inner.payload.to_vec(),
        });
        if messages.len() >= count {
            break;
        }
    }
    Ok(messages)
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
    if state.messages == 0 {
        return Ok(Page { messages: Vec::new(), more: false, stream_messages: 0 });
    }
    let take = read.take.max(1);
    // A start after the newest message has nothing to read (the server would not say so itself).
    if matches!(&read.start, Start::Time(start) if *start > state.last_timestamp) {
        return Ok(Page { messages: Vec::new(), more: false, stream_messages: state.messages });
    }
    match read.start {
        Start::Last => {
            let end = read.before.map_or(last, |before| before.saturating_sub(1).min(last));
            if end < first {
                return Ok(Page { messages: Vec::new(), more: false, stream_messages: state.messages });
            }
            let mut window = (take as u64).saturating_mul(4).max(256);
            loop {
                let start = end.saturating_sub(window - 1).max(first).max(1);
                let (consumer, pending) = open_consumer(&stream, read.filter, DeliverPolicy::ByStartSequence { start_sequence: start }).await?;
                let name = consumer.cached_info().name.clone();
                if pending > MAX_WINDOW_READ && window > 4 {
                    drop_consumer(&stream, &name).await;
                    window = (window / 4).max(take as u64);
                    continue;
                }
                let found = pull_messages(&consumer, usize::try_from(pending).unwrap_or(usize::MAX), Some(end)).await;
                drop_consumer(&stream, &name).await;
                let mut found = found?;
                if found.len() > take {
                    let skip = found.len() - take;
                    found.drain(..skip);
                    return Ok(Page { messages: found, more: true, stream_messages: state.messages });
                }
                if start <= first {
                    return Ok(Page { messages: found, more: false, stream_messages: state.messages });
                }
                window = window.saturating_mul(4);
            }
        }
        ref start => {
            let (consumer, pending) = open_consumer(&stream, read.filter, policy_of(start)).await?;
            let name = consumer.cached_info().name.clone();
            let want = usize::try_from(pending).unwrap_or(usize::MAX).min(take + 1);
            let found = pull_messages(&consumer, want, None).await;
            drop_consumer(&stream, &name).await;
            let mut found = found?;
            let more = found.len() > take;
            found.truncate(take);
            Ok(Page { messages: found, more, stream_messages: state.messages })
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
        ("time", Kind::Time),
        ("headers", Kind::Text),
        ("size", Kind::Int),
        ("format", Kind::Text),
        ("data", Kind::Text),
    ]);
    for message in messages {
        let (data, format) = describe(&message.data);
        table.push(vec![
            message.seq.into(),
            message.subject.clone().into(),
            Cell::Time(message.time_us),
            headers_text(message.headers.as_ref()).into(),
            message.data.len().into(),
            format.into(),
            data.into(),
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
    let page = read(connection, &Read { stream, filter, start: start.clone(), before, take: page_rows(request.limit) as usize }).await?;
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
            Msg { seq: 4, subject: "a.b".into(), time_us: 5, headers: Some(headers), data: br#"{"x":1}"#.to_vec() },
            Msg { seq: 5, subject: "a.c".into(), time_us: 6, headers: None, data: vec![0xff] },
        ]);
        assert_eq!(table.len(), 2);
        let batch = table.finish().unwrap();
        use arrow_array::cast::AsArray;
        assert_eq!(batch.column(5).as_string::<i32>().value(0), "json");
        assert_eq!(batch.column(3).as_string::<i32>().value(0), r#"{"Content-Type":"application/json"}"#);
        assert!(batch.column(3).is_null(1));
        assert_eq!(batch.column(5).as_string::<i32>().value(1), "base64");
        assert_eq!(batch.column(6).as_string::<i32>().value(1), "/w==");
    }
}
