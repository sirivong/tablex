//! `nats.messages`: the messages of a stream, and the reader that the Key-Value history and
//! listing share.
//!
//! The reader asks the server for an **ephemeral pull consumer** (no durable name, memory
//! storage, a short inactive threshold), reads one page through it and deletes it, so browsing
//! leaves nothing behind on the server, and a stream's consumers list never shows a browse. A read
//! that is cancelled (its future dropped) deletes its consumer from the drop; the server's inactive
//! threshold is the net under that.
//!
//! A stream with work-queue or interest retention removes what its consumers acknowledge, so it is
//! read without one: by sequence (`STREAM.MSG.GET`, a message a request, up to [`WALK_WIDTH`] at
//! once), which consumes nothing. Browsing never acknowledges, consumes or removes a message,
//! whatever the retention.
//!
//! `payload` of `nats.messages` (`object` is the stream):
//!
//! * `start`: `last` (the default: the newest messages, shown oldest first), `first`, `seq`
//!   (`seq` names it) or `time` (`time`: RFC 3339, or unix milliseconds as a number or digits);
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
//! A page costs about itself, not the stream. Going forward a read stops at the page. Going back it
//! first finds, without reading, a span `[start, end]` below what was asked for that holds more
//! matches than the page and at most four pages of them ([`window_by_count`]: a consumer says how
//! many are at or after a sequence; [`walk_back`] where there is no consumer), then reads it.
//! So a page back delivers at most twice the span (512 messages for a small page, eight pages of a
//! larger one: the span, and at most one fetch past its end), plus what is published while it is
//! looked for, over `O(log sequences)` requests, whatever lies above or below the matches.
//! A page also stops at [`PAGE_BYTES`] of payload and headers (the flag then says there is more),
//! and with `full` it is one message.

use crate::payload::{cut, describe, headers_text, micros};
use crate::permissions::Violations;
use crate::table::{Cell, Kind, Table};
use crate::{bad_request, output, page_rows, payload_of, text_of, NatsConn, PageSource};
use async_nats::jetstream::consumer::{pull, AckPolicy, DeliverPolicy};
use async_nats::jetstream::message::StreamMessage;
use async_nats::jetstream::stream::{LastRawMessageErrorKind, RetentionPolicy, Stream};
use engine_driver_kit::api::QueryRequest;
use engine_driver_kit::{BackendError, QueryOutput};
use futures_util::StreamExt;
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use time::OffsetDateTime;

/// The bytes of a message's data the grid holds; the rest is read when the row is opened (`full`).
pub(crate) const MAX_DATA: usize = 64 << 10;
/// The bytes of subjects, headers and data a page holds; past them it ends early and says there is more.
pub(crate) const PAGE_BYTES: usize = 16 << 20;
/// Messages one fetch asks for, and the bytes it may carry.
const FETCH_BATCH: u64 = 1_000;
const FETCH_BYTES: usize = 32 << 20;
/// Room in a fetch for the subject and the headers next to the largest payload the server takes.
const MESSAGE_ROOM: usize = 64 << 10;
const FETCH_WAIT: Duration = Duration::from_secs(5);
/// Fetches in a row that bring nothing while the consumer still has messages before the read is given up.
const EMPTY_FETCHES: u32 = 3;
/// The most messages one forward read looks at; past it the read stops and says there is more.
const MAX_SCAN: u64 = 200_000;
/// The same for a read that carries no payloads (a key listing reads the headers of every key; the values are fetched for the page).
const MAX_KEY_SCAN: u64 = 5_000_000;
/// Values fetched at once for a page of keys.
const VALUE_FETCHES: usize = 16;
/// Messages asked for at once by a read without a consumer.
const WALK_WIDTH: u64 = 16;
/// Messages the last page of a listing looks at among those written since it began (see [`written_since`]).
const CATCH_UP: usize = 64;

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

    /// What the message counts toward [`PAGE_BYTES`].
    fn cost(&self) -> usize {
        let headers: usize = self.headers.iter().flat_map(|headers| headers.iter()).map(|(name, values)| values.iter().map(|value| AsRef::<str>::as_ref(name).len() + value.as_str().len()).sum::<usize>()).sum();
        self.subject.len() + self.data.len() + headers
    }

    /// Sets the payload, cut unless the read asked for it whole.
    fn fill(&mut self, payload: &[u8], whole: bool) {
        self.size = payload.len();
        self.data = if whole { payload.to_vec() } else { cut(payload, MAX_DATA).to_vec() };
    }

    fn stored(raw: StreamMessage, whole: bool) -> Self {
        let headers = Some(raw.headers).filter(|headers| !headers.is_empty());
        let mut message = Self { seq: raw.sequence, subject: raw.subject.to_string(), time_us: micros(raw.time), headers, data: Vec::new(), size: 0 };
        message.fill(&raw.payload, whole);
        message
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
    /// A subject filter; with [`Read::bucket`], a key pattern.
    pub filter: Option<&'a str>,
    /// The stream is this Key-Value bucket: the filter is put under the bucket's subjects (those of its origin when it is a mirror).
    pub bucket: Option<&'a str>,
    pub start: Start,
    /// With [`Start::Last`]: only messages below this sequence.
    pub before: Option<u64>,
    /// With [`Start::LastPerSubject`]: only messages above this sequence (the page after the one shown).
    pub after: u64,
    /// With [`Start::LastPerSubject`]: leave out a key's delete and purge markers (they do not count toward the page).
    pub live_only: bool,
    /// Keep `data` whole; the page is then one message.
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
    /// The sequence of the last entry listed (of the last one looked at when none was): with an empty page that says there is more,
    /// where the next read starts.
    pub reached: u64,
    /// With [`Read::bucket`]: what the subject of an entry starts with before its key.
    pub prefix: String,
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

/// What a read has learnt about deleting its consumers: once one could not be deleted the others are not waited for.
struct Cleanup<'a> {
    violations: &'a Violations,
    failed: AtomicBool,
}

impl<'a> Cleanup<'a> {
    fn new(violations: &'a Violations) -> Self {
        Self { violations, failed: AtomicBool::new(false) }
    }
}

impl Browse {
    async fn finish(mut self, cleanup: &Cleanup<'_>) {
        // Left armed, it is deleted by the drop, which waits for nothing.
        if cleanup.failed.load(Ordering::Relaxed) {
            return;
        }
        self.live = false;
        // Best effort: one that is not deleted goes by itself after its inactive threshold. An account that may not delete is told
        // so at once, where the request would wait out its time.
        let subject = format!("$JS.API.CONSUMER.DELETE.{}.{}", self.stream.cached_info().config.name, self.name);
        let mark = cleanup.violations.mark();
        let deleted = tokio::select! {
            biased;
            outcome = tokio::time::timeout(Duration::from_secs(2), self.stream.delete_consumer(&self.name)) => matches!(outcome, Ok(Ok(_))),
            () = cleanup.violations.refused(mark, &subject) => false,
        };
        if !deleted {
            cleanup.failed.store(true, Ordering::Relaxed);
        }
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
    // Armed before the consumer is asked for: a cancel while the server makes it still deletes it (the delete goes after the create).
    // It stays armed when the create fails: one that timed out may still be made.
    let guard = Browse { stream: stream.clone(), name, live: true };
    let consumer = stream.create_consumer(config).await.map_err(|error| BackendError::new(format!("cannot read the stream: {error}")))?;
    let pending = consumer.cached_info().num_pending;
    Ok((consumer, pending, guard))
}

/// What a read keeps and where it stops.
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
    /// Ask for no more than this many at once.
    batch: u64,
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
    /// The limit or the byte budget left out something that was read.
    left_out: bool,
    /// The last sequence looked at, kept or not.
    last_seq: u64,
}

/// The messages a page keeps of a read that goes up the stream.
struct Keeper {
    kept: VecDeque<Msg>,
    bytes: usize,
    limit: usize,
    tail: bool,
    left_out: bool,
}

impl Keeper {
    fn new(plan: &Pull<'_>) -> Self {
        Self { kept: VecDeque::new(), bytes: 0, limit: plan.limit, tail: plan.tail, left_out: false }
    }

    /// `false`: the page is full, the read stops.
    fn push(&mut self, message: Msg) -> bool {
        let cost = message.cost();
        if !self.tail && !self.kept.is_empty() && self.bytes + cost > PAGE_BYTES {
            self.left_out = true;
            return false;
        }
        self.bytes += cost;
        self.kept.push_back(message);
        while self.tail && self.kept.len() > 1 && (self.kept.len() > self.limit || self.bytes > PAGE_BYTES) {
            self.bytes -= self.kept.pop_front().map_or(0, |message| message.cost());
            self.left_out = true;
        }
        if !self.tail && self.kept.len() > self.limit {
            self.left_out = true;
            return false;
        }
        true
    }

    fn end(self, reached_end: bool, last_seq: u64) -> Pulled {
        Pulled { reached_end: reached_end && (self.tail || !self.left_out), left_out: self.left_out, last_seq, kept: self.kept.into() }
    }
}

/// The server ends a pull with this status when the next message does not fit the bytes the pull may still carry. The client has no
/// typed form of it, and every other 409 (consumer deleted, leadership change, a limit exceeded, shutdown) is a failure.
fn fetch_is_full(error: &(dyn std::error::Error + Send + Sync)) -> bool {
    let text = error.to_string();
    text.contains("409") && text.contains("Message Size Exceeds MaxBytes")
}

fn lost() -> BackendError {
    BackendError::new("reading the stream failed: messages the server sent did not arrive (a slow or interrupted link): read again").retryable()
}

/// What a fetch that brought fewer than it asked for means, by what its consumer says it sent and still has: `Ok(None)` there is no
/// more (removed since), `Ok(Some(n))` fetch again (`n` fetches in a row have brought nothing).
fn after_short_fetch(got: u64, scanned: u64, delivered: u64, pending: u64, empties: u32) -> Result<Option<u32>, BackendError> {
    if delivered > scanned {
        return Err(lost());
    }
    if pending == 0 {
        return Ok(None);
    }
    let empties = if got == 0 { empties + 1 } else { 0 };
    if empties >= EMPTY_FETCHES {
        return Err(BackendError::new(format!("reading the stream failed: it has {pending} more messages but delivers none")).retryable());
    }
    Ok(Some(empties))
}

/// Reads the consumer in fetches of at most [`FETCH_BATCH`] messages; the messages kept, and whether the read reached the end of what
/// there was to read (`false`: it stopped at its limit, its byte budget or its scan cap).
async fn pull_messages(consumer: &Consumer, plan: &Pull<'_>) -> Result<Pulled, BackendError> {
    let mut keeper = Keeper::new(plan);
    let mut scanned = 0u64;
    let mut drained = false;
    let mut last_seq = 0u64;
    let mut empties = 0u32;
    // Messages up to `after` are passed over without counting toward the cap, so a read that goes on from a cursor makes progress.
    let mut looked = 0u64;
    'fetches: while scanned < plan.pending && looked < plan.scan {
        let want = (plan.pending - scanned).min(plan.batch.clamp(1, FETCH_BATCH));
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
            let message = match next {
                Ok(message) => message,
                // The next fetch starts with the message this one had no room for.
                Err(error) if got > 0 && fetch_is_full(&*error) => break,
                Err(error) => return Err(BackendError::new(format!("reading the stream failed: {error}"))),
            };
            let info = message.info().map_err(|error| BackendError::new(format!("a message without its stream position: {error}")))?;
            let (seq, published) = (info.stream_sequence, info.published);
            // The consumer numbers what it delivers: a hole is a message that was sent and never arrived.
            if info.consumer_sequence != scanned + 1 {
                return Err(lost());
            }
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
            let mut item = Msg { seq, subject: inner.subject.to_string(), time_us: micros(published), headers: inner.headers, data: Vec::new(), size: 0 };
            item.fill(&inner.payload, plan.full);
            if inner.payload.is_empty() {
                item.size = announced_size(item.headers.as_ref());
            }
            if (plan.keep)(&item) && !keeper.push(item) {
                break 'fetches;
            }
            if looked >= plan.scan {
                break 'fetches;
            }
        }
        // Fewer than asked for: the server has no more (removed since), or did not answer in time, or the link lost them. Only the
        // consumer can say which.
        if got < want {
            let info = consumer.get_info().await.map_err(|error| BackendError::new(format!("cannot read the stream: {error}")))?;
            match after_short_fetch(got, scanned, info.delivered.consumer_sequence, info.num_pending, empties)? {
                Some(count) => empties = count,
                None => {
                    drained = true;
                    break;
                }
            }
        }
    }
    Ok(keeper.end(scanned >= plan.pending || drained, last_seq))
}

/// The first message at or after `from` whose subject matches, by `STREAM.MSG.GET`: nothing is delivered, acknowledged or removed.
async fn next_stored(stream: &Stream, subject: &str, from: u64) -> Result<Option<StreamMessage>, BackendError> {
    match stream.get_first_raw_message_by_subject(subject, from).await {
        Ok(message) => Ok(Some(message)),
        Err(error) if matches!(error.kind(), LastRawMessageErrorKind::NoMessageFound) => Ok(None),
        Err(error) => Err(BackendError::new(format!("cannot read the stream: {error}"))),
    }
}

/// The matches from a sequence on, without a consumer, a few asked for at once: the first match at or after each of `from`,
/// `from + 1`, ... together are every match up to the furthest of them, in order.
struct Walker<'a> {
    stream: &'a Stream,
    subject: &'a str,
    from: u64,
    /// Asked at once: grows while every ask brings another message, so a sparse filter is not asked over and over.
    width: u64,
    ready: VecDeque<StreamMessage>,
    done: bool,
}

impl<'a> Walker<'a> {
    fn new(stream: &'a Stream, subject: Option<&'a str>, from: u64) -> Self {
        Self { stream, subject: subject.unwrap_or(">"), from, width: 1, ready: VecDeque::new(), done: false }
    }

    async fn next(&mut self) -> Result<Option<StreamMessage>, BackendError> {
        if self.ready.is_empty() && !self.done {
            let asks = (0..self.width).map(|ahead| next_stored(self.stream, self.subject, self.from.saturating_add(ahead)));
            self.done = take_in_order(&mut self.ready, futures_util::future::try_join_all(asks).await?);
            let got = self.ready.len() as u64;
            self.width = if got == self.width { (self.width * 2).min(WALK_WIDTH) } else { got.max(1) };
            if let Some(last) = self.ready.back() {
                self.from = last.sequence.saturating_add(1);
            }
        }
        Ok(self.ready.pop_front())
    }
}

/// Puts the answers to asks from consecutive sequences into `ready`, each message once. `true` at the first that found nothing:
/// there is nothing from there on, and what a later ask found was written while they were answered. Taking it could skip a
/// message written before it.
fn take_in_order(ready: &mut VecDeque<StreamMessage>, answers: Vec<Option<StreamMessage>>) -> bool {
    for found in answers {
        let Some(message) = found else { return true };
        if ready.back().is_none_or(|last| last.sequence < message.sequence) {
            ready.push_back(message);
        }
    }
    false
}

/// [`pull_messages`] without a consumer, for a stream whose retention removes what consumers acknowledge: a work queue takes no
/// consumer that does not acknowledge, and on an interest stream reading through one would count as interest met.
async fn walk_messages(stream: &Stream, subject: Option<&str>, from: u64, plan: &Pull<'_>) -> Result<Pulled, BackendError> {
    let mut walker = Walker::new(stream, subject, from);
    let mut keeper = Keeper::new(plan);
    let (mut last_seq, mut looked) = (0u64, 0u64);
    let reached_end = loop {
        if looked >= plan.scan {
            break false;
        }
        let Some(raw) = walker.next().await? else { break true };
        last_seq = raw.sequence;
        looked += 1;
        let item = Msg::stored(raw, plan.full);
        if (plan.keep)(&item) && !keeper.push(item) {
            break false;
        }
    };
    Ok(keeper.end(reached_end, last_seq))
}

/// The matches in `[start, end)`, or `None` when there are more than `room` of them, or, over more than one sequence, more than
/// `bytes` of payload and headers: a span that holds too much to keep is halved like one that holds too many.
async fn walk_range(stream: &Stream, subject: Option<&str>, start: u64, end: u64, room: usize, bytes: usize, full: bool) -> Result<Option<VecDeque<Msg>>, BackendError> {
    let mut walker = Walker::new(stream, subject, start);
    let mut found = VecDeque::new();
    let mut held = 0usize;
    while let Some(raw) = walker.next().await? {
        if raw.sequence >= end {
            break;
        }
        if found.len() == room {
            return Ok(None);
        }
        let message = Msg::stored(raw, full);
        held += message.cost();
        if held > bytes && end - start > 1 {
            return Ok(None);
        }
        found.push_back(message);
    }
    Ok(Some(found))
}

/// The sequence of the last match in `[start, end)`, which holds one: by halving, a request a step.
async fn last_match(stream: &Stream, subject: Option<&str>, start: u64, end: u64) -> Result<u64, BackendError> {
    let subject = subject.unwrap_or(">");
    let (mut low, mut high) = (next_stored(stream, subject, start).await?.map_or(start, |message| message.sequence), end);
    while high.saturating_sub(low) > 1 {
        let middle = low + (high - low) / 2;
        match next_stored(stream, subject, middle).await? {
            Some(message) if message.sequence < high => low = message.sequence,
            _ => high = middle,
        }
    }
    // What the caller found there may be gone since, and the next match past the end: the answer stays inside the range.
    Ok(low.min(end.saturating_sub(1)))
}

/// The newest matches up to `end`, without a consumer: more than `take` of them, or past [`PAGE_BYTES`], unless the stream holds no
/// more. The span below `end` is widened while it holds too few and halved when it holds more than four pages or more bytes than a
/// page has room for, so no more than that is ever kept. Every match walked is a request.
async fn walk_back(stream: &Stream, subject: Option<&str>, first: u64, end: u64, take: usize, full: bool) -> Result<VecDeque<Msg>, BackendError> {
    let floor = first.max(1);
    let room = (take + 1) * 4;
    // Every match in `[near, end]`, and a start from which `[far, near)` was found to hold more than there is room for.
    let (mut held, mut near, mut far) = (VecDeque::<Msg>::new(), end.saturating_add(1), None::<u64>);
    let mut width = take as u64 + 1;
    let mut located = false;
    let mut bytes = 0usize;
    while held.len() <= take && bytes <= PAGE_BYTES && near > floor {
        let start = match far {
            None => near.saturating_sub(width).max(floor),
            Some(far) => far + (near - far) / 2,
        };
        match walk_range(stream, subject, start, near, room - held.len(), PAGE_BYTES - bytes, full).await? {
            Some(mut found) => {
                bytes += found.iter().map(Msg::cost).sum::<usize>();
                found.append(&mut held);
                held = found;
                near = start;
                far = far.filter(|far| *far < near);
                if far.is_none() {
                    width = width.saturating_mul(4);
                }
            }
            // The first span found too full: rather than halving down to where its matches are, go on from the last of them.
            None if held.is_empty() && !located => {
                near = last_match(stream, subject, start, near).await? + 1;
                located = true;
                width = take as u64 + 1;
            }
            None => far = Some(start),
        }
    }
    Ok(held)
}

/// A span `[start, end]` to page back over, with the consumer at `start` that counted it.
struct Window {
    start: u64,
    consumer: Consumer,
    pending: u64,
    /// The matches in the span, at least.
    within: u64,
    guard: Browse,
}

/// What a consumer at `start` counts: the matches at or after it.
async fn count_from(stream: &Stream, filter: Option<&str>, start: u64) -> Result<(Consumer, u64, Browse), BackendError> {
    open_consumer(stream, filter, DeliverPolicy::ByStartSequence { start_sequence: start }, false).await
}

/// What [`window_by_count`] looks for.
struct Search<'a> {
    stream: &'a Stream,
    filter: Option<&'a str>,
    first: u64,
    end: u64,
    /// Count what is above `end` and leave it out. Without, what a consumer says is pending is the span's: true of the newest page,
    /// whose later messages are part of it, and of a page back from the stream's end until something is written.
    count_above: bool,
    take: usize,
    cleanup: &'a Cleanup<'a>,
}

/// The span below `near` (which holds at most `take` matches up to `end`) that holds more than `take` of them, or starts at the
/// stream's first message, and at most four pages: found by count alone. One consumer exists at a time, so a stream with room for
/// one is enough.
async fn window_by_count(search: &Search<'_>, near: u64) -> Result<Window, BackendError> {
    let &Search { stream, filter, first, end, count_above, take, cleanup } = search;
    let floor = first.max(1);
    let room = ((take as u64 + 1) * 4).max(256);
    let (mut near, mut far, mut width) = (near, None::<u64>, room);
    loop {
        let start = match far {
            None => near.saturating_sub(width).max(floor),
            Some(far) => far + (near - far) / 2,
        };
        let (consumer, pending, guard) = count_from(stream, filter, start).await?;
        let (mut open, mut within) = (Some((consumer, pending, guard)), pending);
        if count_above {
            if let Some((_, _, guard)) = open.take() {
                guard.finish(cleanup).await;
            }
            // Counted after `start`, so what is written meanwhile can only make the span look emptier, never fuller.
            let (_, above, counted) = count_from(stream, filter, end.saturating_add(1)).await?;
            counted.finish(cleanup).await;
            within = pending.saturating_sub(above);
        }
        // With `far` next to `near` one sequence is left: whatever it holds is the span.
        if within > room && far.is_none_or(|_| near - start > 1) {
            far = Some(start);
        } else if within <= take as u64 && start > floor {
            near = start;
            far = far.filter(|far| *far < near);
            if far.is_none() {
                width = width.saturating_mul(4);
            }
        } else {
            let (consumer, pending, guard) = match open {
                Some(open) => open,
                None => count_from(stream, filter, start).await?,
            };
            return Ok(Window { start, consumer, pending, within, guard });
        }
        if let Some((_, _, guard)) = open {
            guard.finish(cleanup).await;
        }
    }
}

/// The sequence a read from `time` starts at, found by halving (messages are stored in the order of their times).
async fn sequence_at(stream: &Stream, time: OffsetDateTime, first: u64, last: u64) -> Result<u64, BackendError> {
    let (mut low, mut high) = (first, last.saturating_add(1));
    while low < high {
        let middle = low + (high - low) / 2;
        match next_stored(stream, ">", middle).await? {
            Some(message) if message.time < time => low = message.sequence + 1,
            _ => high = middle,
        }
    }
    Ok(low)
}

/// The size a headers-only message says its payload had.
fn announced_size(headers: Option<&async_nats::HeaderMap>) -> usize {
    headers.and_then(|headers| headers.get("Nats-Msg-Size")).and_then(|size| size.as_str().parse().ok()).unwrap_or(0)
}

/// The values of `entries` (read with their headers only), fetched by sequence a few at a time: the page pays for its own values and
/// not for the ones it skipped. An entry written again since the listing is gone at its sequence: its subject is returned with the
/// values, for [`read_again`]. `true`: the byte budget ended the page.
async fn with_values(stream: &Stream, entries: Vec<Msg>, full: bool) -> Result<(Vec<Msg>, bool, Vec<String>), BackendError> {
    let count = entries.len();
    let mut fetched = futures_util::stream::iter(entries)
        .map(|entry| async move { (stream.get_raw_message(entry.seq).await, entry) })
        .buffered(VALUE_FETCHES);
    let (mut out, mut gone, mut bytes) = (Vec::with_capacity(count), Vec::new(), 0usize);
    while let Some((result, mut entry)) = fetched.next().await {
        match result {
            Ok(raw) => {
                entry.fill(&raw.payload, full);
                bytes += entry.cost();
                if !out.is_empty() && bytes > PAGE_BYTES {
                    return Ok((out, true, gone));
                }
                out.push(entry);
            }
            Err(error) if matches!(error.kind(), LastRawMessageErrorKind::NoMessageFound) => gone.push(entry.subject),
            Err(error) => return Err(BackendError::new(format!("cannot read a value: {error}"))),
        }
    }
    Ok((out, false, gone))
}

/// Adds the last message of each of `subjects` (gone at the sequence they were listed with) that is not listed yet. One after
/// `upto` is left for the page that starts there.
async fn read_again(stream: &Stream, subjects: Vec<String>, full: bool, upto: u64, keep: &dyn Fn(&Msg) -> bool, listed: &mut Vec<Msg>) -> Result<(), BackendError> {
    let mut fetched = futures_util::stream::iter(subjects)
        .map(|subject| async move { stream.get_last_raw_message_by_subject(&subject).await })
        .buffered(VALUE_FETCHES);
    while let Some(result) = fetched.next().await {
        match result {
            Ok(raw) => {
                let entry = Msg::stored(raw, full);
                if entry.seq <= upto && keep(&entry) && !listed.iter().any(|known| known.subject == entry.subject) {
                    listed.push(entry);
                }
            }
            Err(error) if matches!(error.kind(), LastRawMessageErrorKind::NoMessageFound) => {}
            Err(error) => return Err(BackendError::new(format!("cannot read a value: {error}"))),
        }
    }
    Ok(())
}

/// The last page of a listing also takes the keys written since it began (after `from`): a key written again while the server lists
/// can be missing from the listing altogether, and with history 1 it would vanish. `Some`: not everything was looked at (the page is
/// full, or [`CATCH_UP`] messages were), so there is more, after that sequence.
async fn written_since(stream: &Stream, subject: &str, from: u64, take: usize, full: bool, keep: &dyn Fn(&Msg) -> bool, listed: &mut Vec<Msg>) -> Result<Option<u64>, BackendError> {
    let mut walker = Walker::new(stream, Some(subject), from.saturating_add(1));
    let mut seen = from;
    let one_key = !subject.contains(['*', '>']);
    // Bounded: a bucket that is written all the time has a newer message at every ask.
    for _ in 0..CATCH_UP {
        // One key, once listed, leaves nothing that could have been left out, however often it is written.
        if one_key && !listed.is_empty() {
            return Ok(None);
        }
        let Some(raw) = walker.next().await? else { return Ok(None) };
        let sequence = raw.sequence;
        let entry = Msg::stored(raw, full);
        if keep(&entry) && !listed.iter().any(|known| known.subject == entry.subject) {
            if listed.len() >= take {
                return Ok(Some(seen));
            }
            listed.push(entry);
        }
        seen = sequence;
    }
    Ok(walker.next().await?.map(|_| seen))
}

/// What a page of keys still needs once its entries are listed.
struct KeysPage<'a> {
    stream: &'a Stream,
    subject: &'a str,
    /// What was written after this since the listing began is looked at on the last page.
    after: u64,
    take: usize,
    full: bool,
    keep: &'a dyn Fn(&Msg) -> bool,
}

impl KeysPage<'_> {
    /// The values of the entries, and the keys the listing could have missed: `(entries, more, reached)` as a [`Page`] has them.
    async fn finish(&self, listed: Vec<Msg>, mut more: bool, mut reached: u64) -> Result<(Vec<Msg>, bool, u64), BackendError> {
        let (mut listed, over_budget, gone) = with_values(self.stream, listed, self.full).await?;
        if over_budget {
            more = true;
            reached = listed.last().map_or(reached, |entry| entry.seq);
        }
        // The next page starts after `upto`: an entry read here must not be later than that, or keys would be skipped.
        let mut upto = if more { reached } else { u64::MAX };
        if !more {
            if let Some(seen) = written_since(self.stream, self.subject, self.after, self.take, self.full, self.keep, &mut listed).await? {
                (more, upto, reached) = (true, seen, seen);
            }
        }
        read_again(self.stream, gone, self.full, upto, self.keep, &mut listed).await?;
        listed.sort_by_key(|entry| entry.seq);
        Ok((listed, more, reached))
    }
}

/// Of the entries for one key only the newest, in the order of the sequences as before: a listing under way when a key with history
/// is written again can hold both.
fn newest_of_each_subject(listed: &mut Vec<Msg>) {
    let mut seen = std::collections::HashSet::with_capacity(listed.len());
    let older: Vec<bool> = listed.iter().rev().map(|entry| !seen.insert(entry.subject.as_str())).collect();
    let mut older = older.into_iter().rev();
    listed.retain(|_| older.next() == Some(false));
}

/// The keys of a bucket whose retention removes messages, read without a consumer: the whole of it is walked for the last message
/// of each key, of which only what a listing needs is kept (the values of the page are read by [`with_values`], as for any bucket).
/// Such a bucket is not one the Key-Value API makes, so it is small or it is paged at this cost.
async fn walk_keys(stream: &Stream, subject: Option<&str>, first: u64, after: u64, take: usize, keep: &dyn Fn(&Msg) -> bool) -> Result<(Vec<Msg>, bool), BackendError> {
    let mut walker = Walker::new(stream, subject, first.max(1));
    let mut latest = std::collections::HashMap::new();
    let mut looked = 0u64;
    while let Some(raw) = walker.next().await? {
        looked += 1;
        if looked > MAX_SCAN {
            return Err(BackendError::new(format!("this bucket removes messages by retention and holds more than {MAX_SCAN}: list it with a filter")));
        }
        let mut entry = Msg::stored(raw, false);
        entry.data = Vec::new();
        latest.insert(entry.subject.clone(), entry);
    }
    let mut entries: Vec<Msg> = latest.into_values().filter(|entry| entry.seq > after && keep(entry)).collect();
    entries.sort_by_key(|entry| entry.seq);
    let more = entries.len() > take;
    entries.truncate(take);
    Ok((entries, more))
}

/// What the subjects of a mirrored bucket start with: those of the bucket it copies, or of the first one when that is a mirror
/// too. A message it holds says it, so no other stream has to be asked about (an account may not ask). `None`: it holds none.
async fn mirrored_prefix(stream: &Stream, first: u64) -> Result<Option<String>, BackendError> {
    let held = next_stored(stream, "$KV.>", first.max(1)).await?;
    Ok(held.and_then(|message| message.subject.split('.').nth(1).map(|bucket| format!("$KV.{bucket}."))))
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
    let info = stream.cached_info();
    let state = info.state.clone();
    let (first, last) = (state.first_sequence, state.last_sequence);
    let prefix = match read.bucket {
        Some(bucket) => {
            let mirrored = if info.config.mirror.is_some() { mirrored_prefix(&stream, first).await? } else { None };
            Some(mirrored.unwrap_or_else(|| format!("$KV.{bucket}.")))
        }
        None => None,
    };
    let filter = match &prefix {
        Some(prefix) => Some(format!("{prefix}{}", read.filter.unwrap_or(">"))),
        None => read.filter.map(str::to_owned),
    };
    let filter = filter.as_deref();
    // Only a stream that keeps its messages by its limits is safe to read through a consumer.
    let walk = info.config.retention != RetentionPolicy::Limits;
    let prefix = prefix.unwrap_or_default();
    let page = |messages: Vec<Msg>, more: bool, reached: u64| Page { messages, more, stream_messages: state.messages, reached, prefix: prefix.clone() };
    let max_bytes = FETCH_BYTES.max(connection.client.max_payload() + MESSAGE_ROOM);
    if state.messages == 0 {
        return Ok(page(Vec::new(), false, 0));
    }
    let take = if read.full { 1 } else { read.take.max(1) };
    // A start after the newest message has nothing to read (the server would not say so itself).
    if matches!(&read.start, Start::Time(start) if *start > state.last_timestamp) {
        return Ok(page(Vec::new(), false, 0));
    }
    let all = |_: &Msg| true;
    let cleanup = Cleanup::new(&connection.violations);
    match read.start {
        Start::Last => {
            let newest = read.before.is_none();
            let end = read.before.map_or(last, |before| before.saturating_sub(1).min(last));
            if end < first {
                return Ok(page(Vec::new(), false, 0));
            }
            let mut plan = Pull { limit: take + 1, tail: true, until: (!newest).then_some(end), after: 0, pending: 0, batch: FETCH_BATCH, scan: u64::MAX, keep: &all, full: read.full, max_bytes };
            if walk {
                let found = walk_back(&stream, filter, first, end, take, read.full).await?;
                // The walk goes on until it holds more than the page, in rows or in bytes, unless the stream has no more.
                let stopped_at_bytes = found.iter().map(Msg::cost).sum::<usize>() > PAGE_BYTES && found.front().is_some_and(|message| message.seq > first.max(1));
                let more = found.len() > take || stopped_at_bytes;
                let mut keeper = Keeper::new(&plan);
                for message in found {
                    keeper.push(message);
                }
                let more = more || keeper.left_out;
                let mut kept: Vec<Msg> = keeper.kept.into();
                kept.drain(..kept.len().saturating_sub(take));
                return Ok(page(kept, more, 0));
            }
            // A start that holds at most a page: none at first.
            let mut near = end.saturating_add(1);
            let mut search = Search { stream: &stream, filter, first, end, count_above: !newest && end < last, take, cleanup: &cleanup };
            loop {
                let window = window_by_count(&search, near).await?;
                plan.pending = window.pending;
                // A fetch past the end of the span brings no more than the span itself holds.
                plan.batch = window.within.saturating_add(1);
                let found = pull_messages(&window.consumer, &plan).await;
                window.guard.finish(&cleanup).await;
                let found = found?;
                let mut kept = found.kept;
                if kept.len() > take {
                    kept.drain(..kept.len() - take);
                    return Ok(page(kept, true, 0));
                }
                if found.left_out || window.start <= first.max(1) {
                    return Ok(page(kept, found.left_out, 0));
                }
                // Fewer than were counted (removed since, or written past `end` and counted): count what is above from now on and
                // look further back, so a page with no row never says there is more.
                search.count_above = !newest;
                near = window.start;
            }
        }
        ref start => {
            // A listing of the last message of every subject (a bucket's keys) reads their headers only, which say what each one is
            // and how big; the values are then fetched for the page. Reading every value to skip it would cost the bucket per page.
            let keys = matches!(start, Start::LastPerSubject);
            let live_only = read.live_only;
            let keep = move |message: &Msg| !live_only || crate::kv::operation_of(message) == "PUT";
            let keys_page = KeysPage { stream: &stream, subject: filter.unwrap_or(">"), after: last.max(read.after), take, full: read.full, keep: &keep };
            if keys && walk {
                let (listed, more) = walk_keys(&stream, filter, first, read.after, take, &keep).await?;
                let reached = listed.last().map_or(0, |entry| entry.seq);
                let (listed, more, reached) = keys_page.finish(listed, more, reached).await?;
                return Ok(page(listed, more, reached));
            }
            let scan = read.scan_cap.unwrap_or(if keys { MAX_KEY_SCAN } else { MAX_SCAN });
            let mut plan = Pull { limit: take, tail: false, until: None, after: read.after, pending: 0, batch: FETCH_BATCH, scan, keep: &keep, full: read.full, max_bytes };
            let found = if walk {
                let from = match start {
                    Start::Seq(seq) => (*seq).max(first),
                    Start::Time(time) => sequence_at(&stream, *time, first, last).await?,
                    _ => first,
                };
                walk_messages(&stream, filter, from.max(1), &plan).await?
            } else {
                let (consumer, pending, guard) = open_consumer(&stream, filter, policy_of(start), keys).await?;
                plan.pending = pending;
                let found = pull_messages(&consumer, &plan).await;
                guard.finish(&cleanup).await;
                found?
            };
            let mut listed = found.kept;
            // One more than the page is asked for: its presence is what says there is a next page.
            let more = listed.len() > take || !found.reached_end;
            if keys {
                newest_of_each_subject(&mut listed);
            }
            listed.truncate(take);
            let reached = listed.last().map_or(found.last_seq, |entry| entry.seq);
            if keys {
                let (listed, more, reached) = keys_page.finish(listed, more, reached).await?;
                return Ok(page(listed, more, reached));
            }
            Ok(page(listed, more, reached))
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
        // Digits alone are the milliseconds as text.
        Value::String(text) => match text.trim().parse::<i64>() {
            Ok(millis) => parse_time(&Value::from(millis)),
            Err(_) => OffsetDateTime::parse(text.trim(), &time::format_description::well_known::Rfc3339)
                .map_err(|_| bad_request(format!("`time` must be RFC 3339 (2024-05-01T12:00:00Z) or unix milliseconds, got `{text}`"))),
        },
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
    let page = read(connection, &Read { stream, filter, bucket: None, start: start.clone(), before, after: 0, live_only: false, full, scan_cap: None, take: page_rows(request.limit) as usize }).await?;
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
        assert_eq!(parse_time(&serde_json::json!(" 1714564800000 ")).unwrap(), a);
        assert!(parse_time(&serde_json::json!("yesterday")).is_err());
        assert!(parse_time(&serde_json::json!(true)).is_err());
        assert!(parse_time(&serde_json::json!(1.5)).is_err());
    }

    #[test]
    fn only_a_pull_out_of_bytes_ends_a_fetch_quietly() {
        let status = |code: u16, description: &str| -> Box<dyn std::error::Error + Send + Sync> {
            Box::new(std::io::Error::other(format!("error while processing messages from the stream: {code}, {:?}", Some(description))))
        };
        assert!(fetch_is_full(&*status(409, "Message Size Exceeds MaxBytes")));
        for other in ["Consumer Deleted", "Leadership Change", "Exceeded MaxRequestBatch of 1", "Exceeded MaxRequestMaxBytes of 1", "Exceeded MaxWaiting", "Server Shutdown", "Consumer is push based"] {
            assert!(!fetch_is_full(&*status(409, other)), "{other}");
        }
        assert!(!fetch_is_full(&*status(503, "Message Size Exceeds MaxBytes")));
    }

    #[test]
    fn a_short_fetch_ends_the_read_only_when_the_consumer_has_no_more() {
        // Nothing pending: the end.
        assert_eq!(after_short_fetch(0, 5, 5, 0, 0).unwrap(), None);
        assert_eq!(after_short_fetch(3, 8, 8, 0, 2).unwrap(), None);
        // Pending: again, counting the fetches in a row that brought nothing, up to the third.
        assert_eq!(after_short_fetch(3, 8, 8, 4, 2).unwrap(), Some(0));
        assert_eq!(after_short_fetch(0, 8, 8, 4, 0).unwrap(), Some(1));
        assert_eq!(after_short_fetch(0, 8, 8, 4, 1).unwrap(), Some(2));
        let stalled = after_short_fetch(0, 8, 8, 4, 2).unwrap_err();
        assert!(stalled.retryable && stalled.message.contains("delivers none"), "{}", stalled.message);
        // More was sent than arrived, whatever is pending.
        assert!(after_short_fetch(1, 8, 9, 0, 0).unwrap_err().message.contains("did not arrive"));
    }

    /// A stream on the live server, its subjects `<name>.>`, holding `count` messages of `size` bytes: for what the readers do that a
    /// page does not show.
    fn live_stream(retention: RetentionPolicy, count: usize, size: usize) -> (async_nats::jetstream::Context, Stream, String) {
        let host = std::env::var("TABLEX_TEST_NATS_HOST").unwrap_or_else(|_| "127.0.0.1".into());
        crate::RUNTIME.block_on(async {
            let client = async_nats::connect(format!("{host}:63000")).await.unwrap();
            let context = async_nats::jetstream::new(client.clone());
            let name = format!("txlive_walk_{}", nuid::next());
            let config = async_nats::jetstream::stream::Config {
                name: name.clone(),
                subjects: vec![format!("{name}.>")],
                storage: async_nats::jetstream::stream::StorageType::Memory,
                retention,
                ..Default::default()
            };
            context.create_stream(config).await.unwrap();
            let body = bytes::Bytes::from(vec![b'x'; size]);
            for n in 0..count {
                client.publish(format!("{name}.k{n}"), body.clone()).await.unwrap();
            }
            client.flush().await.unwrap();
            let stream = loop {
                let stream = context.get_stream(&name).await.unwrap();
                if stream.cached_info().state.messages == count as u64 {
                    break stream;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            };
            (context, stream, name)
        })
    }

    fn delete(context: &async_nats::jetstream::Context, name: &str) {
        crate::RUNTIME.block_on(async { context.delete_stream(name).await.unwrap() });
    }

    #[test]
    #[ignore = "needs a live NATS server on port 63000"]
    fn a_walk_back_holds_no_more_than_a_page_of_bytes() {
        let (context, stream, name) = live_stream(RetentionPolicy::WorkQueue, 1_500, 70 << 10);
        let found = crate::RUNTIME.block_on(walk_back(&stream, None, 1, 1_500, 1_000, false)).unwrap();
        let bytes: usize = found.iter().map(Msg::cost).sum();
        assert!(bytes <= PAGE_BYTES + (65 << 10), "{} messages, {bytes} bytes", found.len());
        // The newest ones, in order, and enough of them to fill the page.
        let got: Vec<u64> = found.iter().map(|message| message.seq).collect();
        assert_eq!(got, (1_501 - got.len() as u64..=1_500).collect::<Vec<_>>());
        assert!(bytes > PAGE_BYTES, "{bytes}");
        delete(&context, &name);
    }

    #[test]
    #[ignore = "needs a live NATS server on port 63000"]
    fn a_walked_listing_keeps_no_value() {
        let (context, stream, name) = live_stream(RetentionPolicy::WorkQueue, 20, 70 << 10);
        let (listed, more) = crate::RUNTIME.block_on(walk_keys(&stream, None, 1, 0, 100, &|_| true)).unwrap();
        assert_eq!((listed.len(), more), (20, false));
        assert!(listed.iter().all(|entry| entry.data.is_empty() && entry.size == 70 << 10), "a value is kept for every key");
        delete(&context, &name);
    }

    #[test]
    #[ignore = "needs a live NATS server on port 63000"]
    fn the_last_match_is_never_at_or_after_the_end() {
        let (context, stream, name) = live_stream(RetentionPolicy::Limits, 30, 1);
        // What the range held was removed since, and the next match is past its end.
        let found = crate::RUNTIME.block_on(last_match(&stream, Some(&format!("{name}.k20")), 5, 10)).unwrap();
        assert!(found < 10, "{found}");
        assert_eq!(crate::RUNTIME.block_on(last_match(&stream, None, 5, 10)).unwrap(), 9);
        delete(&context, &name);
    }

    #[test]
    fn nothing_after_an_ask_that_found_nothing_is_taken() {
        let message = |sequence: u64| StreamMessage {
            subject: "a".into(),
            sequence,
            headers: Default::default(),
            payload: Default::default(),
            time: OffsetDateTime::UNIX_EPOCH,
        };
        let sequences = |ready: &VecDeque<StreamMessage>| ready.iter().map(|message| message.sequence).collect::<Vec<_>>();
        let mut ready = VecDeque::new();
        assert!(!take_in_order(&mut ready, vec![Some(message(5)), Some(message(5)), Some(message(8))]));
        assert_eq!(sequences(&ready), [5, 8]);
        // 9 was found by a later ask: written meanwhile, and maybe not the first that was.
        let mut ready = VecDeque::new();
        assert!(take_in_order(&mut ready, vec![Some(message(5)), None, Some(message(9))]));
        assert_eq!(sequences(&ready), [5]);
    }

    #[test]
    fn of_two_entries_for_a_key_the_newer_one_stays() {
        let entry = |seq: u64, subject: &str| Msg { seq, subject: subject.into(), time_us: 0, headers: None, data: Vec::new(), size: 0 };
        let mut listed = vec![entry(1, "a"), entry(2, "b"), entry(3, "a"), entry(4, "c"), entry(5, "b")];
        newest_of_each_subject(&mut listed);
        assert_eq!(listed.iter().map(|entry| (entry.seq, entry.subject.as_str())).collect::<Vec<_>>(), [(3, "a"), (4, "c"), (5, "b")]);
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
