//! The messages of a topic's partitions as one list, read only as far as a page needs.
//!
//! **The order.** A partition's messages keep their offset order (descending for newest first). Between partitions a message goes by
//! its *time*, which is monotone within a partition whatever the producers wrote: the largest timestamp from the start of the range up
//! to it (newest first: the smallest from the end of the range down to it), equal times by partition. A record with no timestamp
//! (-1) does not move it. So the order is total and does not depend on how much was read or on the page size. It does depend on the
//! ranges read (a record that arrives with an old time changes the place of its partition), so page `k + 1` goes on where page `k`
//! ended only over the same ranges: the caller keeps those of the first page ([`Query::fixed`]).
//!
//! **The reading** is a k-way merge. A partition is fetched only when what it has not read yet could come next: everything read of it
//! is given, and its unread messages cannot be before its time, so while another partition's next message is before that time it need
//! not be read. A message is given only when it is before every unread one. When the read has to stop (the budget, a partition that
//! answers nothing), what was given so far is a true start of the list and the page says it stopped: it never has a hole.

use crate::cluster::{Fetched, FETCH_BYTES};
use crate::records::{self, Message};
use crate::wire::Control;
use bytes::Bytes;
use engine_driver_kit::BackendError;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};
use std::time::Duration;

/// Where the records come from: the cluster, or the logs of a test.
pub(crate) trait Log {
    /// One fetch of `partition` from `offset` on. A reply is whole batches: what they hold at `floor` or after is returned, so a
    /// read that starts inside a batch gets all of it.
    fn fetch(&mut self, partition: i32, offset: i64, floor: i64, max_bytes: i32) -> Result<Fetched, BackendError>;
    /// The first offset the partition still holds.
    fn earliest(&mut self, partition: i32) -> Result<i64, BackendError>;
}

/// The offsets `[from, to)` of a partition.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Range {
    pub partition: i32,
    pub from: i64,
    pub to: i64,
}

pub(crate) struct Query<'a> {
    pub newest: bool,
    /// Lowercase.
    pub filter: Option<&'a str>,
    /// Messages of the list before the page.
    pub skip: usize,
    /// Messages of the page.
    pub take: usize,
    /// The most bytes of records looked at, matching or not, past the first read of each partition (nothing is proven before every
    /// partition was read once).
    pub budget: usize,
    /// The most bytes of records the page holds.
    pub page_bytes: usize,
    /// The most bytes of fetches kept for records waiting their turn. Past it only the next few of a partition are kept, and the
    /// rest are fetched again when due.
    pub hold_bytes: usize,
    /// The most places in the queues of all partitions together (a partition has at least one).
    pub places: usize,
    /// The ranges are those an earlier page read: records that retention removed from them since end the read, as going on without
    /// them would skip messages.
    pub fixed: bool,
}

/// Why a read ended before the page was full.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stop {
    /// [`Query::budget`] was spent.
    Budget,
    /// The page would be larger than [`Query::page_bytes`].
    PageBytes,
    /// The broker returned nothing of this partition before the end of its log.
    NoData(i32),
    /// Records of this partition that are in the ranges of the earlier pages are gone.
    Removed(i32),
}

pub(crate) struct Page {
    /// In order, after `skip`.
    pub messages: Vec<Message>,
    /// The list goes on after the page.
    pub more: bool,
    pub stopped: Option<Stop>,
    /// The most bytes of records that waited their turn at once.
    #[cfg_attr(not(test), allow(dead_code))]
    pub peak_held: usize,
    /// The most records that had a place in the queues at once.
    #[cfg_attr(not(test), allow(dead_code))]
    pub peak_slots: usize,
}

/// A record waiting its turn: kept, or only where it is, to be fetched again when it is due.
enum Queued {
    Held(Message),
    Parked(i64),
}

/// What the structs of one record and of one of its headers cost beyond their bytes.
const MESSAGE_OVERHEAD: usize = std::mem::size_of::<(i64, Queued)>();
const HEADER_OVERHEAD: usize = std::mem::size_of::<(String, Option<Bytes>)>();

pub(crate) fn weigh(message: &Message) -> usize {
    MESSAGE_OVERHEAD
        + message.key.as_ref().map_or(0, Bytes::len)
        + message.value.as_ref().map_or(0, Bytes::len)
        + message.headers.iter().map(|(name, value)| HEADER_OVERHEAD + name.len() + value.as_ref().map_or(0, Bytes::len)).sum::<usize>()
}

/// Whether a message passes the filter: its key or value text holds it (case-insensitive).
fn matches(filter: Option<&str>, message: &Message) -> bool {
    let Some(filter) = filter else { return true };
    // What the cell shows, without the note a cut one ends in: that is not the message's text.
    [&message.key, &message.value].into_iter().flatten().any(|bytes| records::text(bytes).0.to_lowercase().contains(filter))
}

/// A message of the page owns its bytes: a slice of a fetch would keep the whole decompressed frame alive.
fn owned(message: Message) -> Message {
    let copy = |bytes: Bytes| Bytes::copy_from_slice(&bytes);
    Message {
        key: message.key.map(copy),
        value: message.value.map(copy),
        headers: message.headers.into_iter().map(|(name, value)| (name, value.map(copy))).collect(),
        ..message
    }
}

/// The place of a time of a partition in the order: smaller comes first.
fn rank(newest: bool, time: i64, partition: i32) -> (i64, i32) {
    // `!` reverses the order of an integer without overflowing at the smallest one.
    if newest {
        (!time, !partition)
    } else {
        (time, partition)
    }
}

/// The smallest a fetch asks for: a broker returns at least one whole batch whatever it is asked.
const MIN_FETCH: i32 = 16 * 1024;
/// The most one step backwards in a partition aims to read; with many partitions a step aims at less, its share of the budget.
const CHUNK_BYTES: u64 = FETCH_BYTES as u64;
/// The offsets the first step backwards covers at most, before anything says how large the messages are.
const FIRST_SPAN: usize = 32;
/// What a fetch costs the budget besides its records, so one that only moves the position (control batches, compacted offsets) is
/// not free.
const FETCH_COST: usize = 4 * 1024;
/// The least bytes of records copied out of a fetch that is not kept.
const SPARE_BYTES: usize = 16 * 1024;
/// How often a fetch that returns nothing before the end of the range is asked again.
const EMPTY_TRIES: u32 = 3;
const EMPTY_PAUSE: Duration = Duration::from_millis(100);

/// What is left of one partition.
struct Cursor {
    partition: i32,
    /// `[from, to)` is not read yet.
    from: i64,
    to: i64,
    /// Read and not given, the next one first, each with its time. The kept ones come before the parked ones.
    queue: VecDeque<(i64, Queued)>,
    /// What the queue keeps in memory.
    held: usize,
    /// The queue's records are copies, freed one by one; else they are slices of a fetch, freed together.
    copied: bool,
    /// The first record of the step that found no place in the queue, with its time: the partition is read from there again.
    cut: Option<(i64, i64)>,
    /// Newest first: a queue was cut once, so its records are dense here and later steps stay within the places.
    dense: bool,
    /// The time of the last message read: no unread one is before it in the order.
    time: i64,
    /// Newest first: the offsets the next step covers.
    span: i64,
    /// What the next fetch asks for.
    max_bytes: i32,
    /// The log start moved past a position once already.
    moved: bool,
    /// A step was taken.
    started: bool,
    /// Newest first: what is below `to` was removed, so the list cannot go past this partition's last record.
    removed: bool,
}

struct Reader<'a, L> {
    log: &'a mut L,
    newest: bool,
    fixed: bool,
    filter: Option<&'a str>,
    budget: usize,
    control: &'a Control<'a>,
    /// What a step backwards aims to weigh, so a topic of many partitions and large messages gets to all of them.
    step_bytes: u64,
    /// The average weight of a record of the last step.
    record_bytes: Option<u64>,
    /// The step is a partition's first: it costs no budget.
    free: bool,
    hold_bytes: usize,
    /// What one partition may have copied out when its fetch is not kept: its part of [`Query::hold_bytes`].
    share: usize,
    /// The records a partition may queue in this step: what the page still needs, and one that says the list goes on.
    room: usize,
    /// What may still be fetched again for parked records.
    reread_left: usize,
    /// What the queues keep in memory, and the most they did.
    held: usize,
    peak_held: usize,
    slots: usize,
    peak_slots: usize,
}

impl<L: Log> Reader<'_, L> {
    /// One fetch at `position` that got further, or says why the partition cannot be read on. The position may move up past records
    /// that retention removed (`cursor.from` with it when reading backwards).
    fn fetch(&mut self, cursor: &mut Cursor, position: &mut i64, floor: i64) -> Result<Result<Fetched, Stop>, BackendError> {
        let mut empty = 0;
        loop {
            self.control.check()?;
            self.charge(FETCH_COST);
            match self.log.fetch(cursor.partition, *position, floor, cursor.max_bytes) {
                Ok(fetched) if fetched.log_start > *position => {
                    // Retention removed what was there.
                    *position = fetched.log_start;
                    return Ok(self.lost(cursor, fetched.log_start).map(|()| Fetched { messages: Vec::new(), log_start: fetched.log_start, next: fetched.log_start }));
                }
                Ok(fetched) if fetched.next > *position => return Ok(Ok(fetched)),
                Ok(_) => {
                    empty += 1;
                    if empty > EMPTY_TRIES {
                        return Ok(Err(Stop::NoData(cursor.partition)));
                    }
                    std::thread::sleep(EMPTY_PAUSE);
                }
                // Retention moved the start of the log since it was read: go on from where it is now.
                Err(error) if error.code.as_deref() == Some("kafka.offset_out_of_range") && !cursor.moved => {
                    cursor.moved = true;
                    let earliest = self.log.earliest(cursor.partition)?;
                    *position = earliest.max(position.saturating_add(1));
                    let next = *position;
                    return Ok(self.lost(cursor, earliest).map(|()| Fetched { messages: Vec::new(), log_start: earliest, next }));
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// The log of the partition now starts at `start`. Where that removed records of ranges kept from an earlier page, the list
    /// cannot go past them: forward that is here, newest first it is once the partition's records above them are given.
    fn lost(&mut self, cursor: &mut Cursor, start: i64) -> Result<(), Stop> {
        if self.fixed && start > cursor.from {
            if !self.newest {
                return Err(Stop::Removed(cursor.partition));
            }
            cursor.removed = true;
        }
        if self.newest {
            cursor.from = cursor.from.max(start);
        }
        Ok(())
    }

    /// About what the queued records are on the wire: what the next fetch of a partition whose queue was cut is for.
    fn queued_bytes(cursor: &Cursor) -> i32 {
        let bytes = cursor.queue.iter().map(|(_, queued)| match queued {
            Queued::Held(message) => weigh(message) - MESSAGE_OVERHEAD,
            Queued::Parked(_) => 0,
        });
        i32::try_from(bytes.sum::<usize>()).unwrap_or(FETCH_BYTES).clamp(MIN_FETCH, FETCH_BYTES)
    }

    fn charge(&mut self, bytes: usize) {
        if !self.free {
            self.budget = self.budget.saturating_sub(bytes);
        }
    }

    /// Looks at one record: it moves the time of its partition on and is queued when it matches.
    fn take(&mut self, cursor: &mut Cursor, message: Message) {
        // -1 is no time at all: newest first it would put the whole partition last.
        if message.timestamp >= 0 {
            cursor.time = if self.newest { cursor.time.min(message.timestamp) } else { cursor.time.max(message.timestamp) };
        }
        if matches(self.filter, &message) {
            if cursor.queue.len() < self.room {
                cursor.queue.push_back((cursor.time, Queued::Held(message)));
            } else if cursor.cut.is_none() {
                cursor.cut = Some((message.offset, cursor.time));
            }
        }
    }

    /// The records just queued are slices of the fetch, which stays in memory with them (`weight`). Past [`Query::hold_bytes`] the
    /// next few are copied out and the rest parked, so the fetch is freed.
    fn hold(&mut self, cursor: &mut Cursor, weight: usize) {
        self.slots += cursor.queue.len();
        self.peak_slots = self.peak_slots.max(self.slots);
        if cursor.queue.is_empty() {
            return;
        }
        cursor.copied = self.held.saturating_add(weight) > self.hold_bytes;
        if cursor.copied {
            let mut spare = self.share;
            for (_, queued) in &mut cursor.queue {
                let Queued::Held(message) = queued else { continue };
                let weight = weigh(message);
                if weight <= spare {
                    spare -= weight;
                    cursor.held += weight;
                    *message = owned(message.clone());
                } else {
                    spare = 0;
                    *queued = Queued::Parked(message.offset);
                }
            }
        } else {
            cursor.held = weight;
        }
        self.held += cursor.held;
        self.peak_held = self.peak_held.max(self.held);
    }

    /// A record left the queue. A copy is freed with it; a slice of a fetch only when the queue is empty, and the fetch with it.
    fn given(&mut self, cursor: &mut Cursor, weight: usize) {
        self.slots -= 1;
        let freed = if cursor.queue.is_empty() {
            cursor.held
        } else if cursor.copied {
            weight.min(cursor.held)
        } else {
            0
        };
        self.held -= freed;
        cursor.held -= freed;
    }

    /// The record due next was parked: fetches it again, with the parked ones after it that the memory still has room for. They were
    /// charged to the budget when first read; what is fetched again has a limit of its own, as a broker returns a whole batch.
    fn reread(&mut self, cursor: &mut Cursor) -> Result<Option<Stop>, BackendError> {
        let Some(&(_, Queued::Parked(offset))) = cursor.queue.front() else { return Ok(None) };
        if self.reread_left == 0 {
            return Ok(Some(Stop::Budget));
        }
        // Newest first the offsets below come with the batch; all of the partition's parked ones are at `to` or after.
        let floor = if self.newest { cursor.to } else { offset };
        let mut empty = 0;
        let records = loop {
            self.control.check()?;
            match self.log.fetch(cursor.partition, offset, floor, MIN_FETCH) {
                Ok(fetched) if fetched.log_start > offset => return Ok(Some(Stop::Removed(cursor.partition))),
                Ok(fetched) if fetched.next > offset => break fetched.messages,
                Ok(_) => {
                    empty += 1;
                    if empty > EMPTY_TRIES {
                        return Ok(Some(Stop::NoData(cursor.partition)));
                    }
                    std::thread::sleep(EMPTY_PAUSE);
                }
                Err(error) if error.code.as_deref() == Some("kafka.offset_out_of_range") => return Ok(Some(Stop::Removed(cursor.partition))),
                Err(error) => return Err(error),
            }
        };
        self.reread_left = self.reread_left.saturating_sub(FETCH_COST + records.iter().map(weigh).sum::<usize>());
        let (mut spare, mut due) = (self.hold_bytes.saturating_sub(self.held).max(self.share), true);
        for (_, queued) in &mut cursor.queue {
            let Queued::Parked(offset) = *queued else { break };
            let Ok(at) = records.binary_search_by_key(&offset, |message| message.offset) else { break };
            let weight = weigh(&records[at]);
            if !due && weight > spare {
                break;
            }
            due = false;
            spare = spare.saturating_sub(weight);
            cursor.held += weight;
            self.held += weight;
            *queued = Queued::Held(owned(records[at].clone()));
        }
        self.peak_held = self.peak_held.max(self.held);
        // Compaction removed it since it was read.
        if due {
            cursor.queue.pop_front();
            self.given(cursor, 0);
        }
        Ok(None)
    }

    /// One fetch forward.
    fn forward(&mut self, cursor: &mut Cursor) -> Result<Option<Stop>, BackendError> {
        self.free = !std::mem::replace(&mut cursor.started, true);
        let mut position = cursor.from;
        let fetched = match self.fetch(cursor, &mut position, cursor.from)? {
            Ok(fetched) => fetched,
            Err(stop) => return Ok(Some(stop)),
        };
        let mut read = 0;
        for message in fetched.messages {
            if message.offset >= cursor.to {
                break;
            }
            let weight = weigh(&message);
            self.charge(weight);
            read += weight;
            self.take(cursor, message);
        }
        let queued = Self::queued_bytes(cursor);
        self.hold(cursor, read);
        cursor.from = fetched.next.min(cursor.to);
        if let Some((offset, time)) = cursor.cut.take() {
            // The queue took what it had places for: the next fetch is for as much again, not for twice what was read.
            (cursor.from, cursor.time, cursor.max_bytes) = (offset, time, queued);
        } else {
            cursor.max_bytes = cursor.max_bytes.saturating_mul(2).min(FETCH_BYTES);
        }
        Ok(None)
    }

    /// One step backwards: the last `span` offsets that are not read, fetched forwards to the end of the step, which is only then in
    /// order. A step that yields little is followed by one that covers more, so sparse offsets (a compacted topic) take few steps.
    fn backward(&mut self, cursor: &mut Cursor) -> Result<Option<Stop>, BackendError> {
        let end = cursor.to;
        self.free = !std::mem::replace(&mut cursor.started, true);
        if let (true, Some(record)) = (self.free, self.record_bytes) {
            cursor.span = cursor.span.min(i64::try_from(self.step_bytes / record.max(1)).unwrap_or(i64::MAX).max(1));
        }
        let start = end.saturating_sub(cursor.span).max(cursor.from);
        let (mut position, mut low) = (start, start);
        let mut found: Vec<Message> = Vec::new();
        let mut bytes = 0u64;
        while position < end {
            if !self.free && self.budget == 0 {
                return Ok(Some(Stop::Budget));
            }
            let floor = cursor.from;
            let fetched = match self.fetch(cursor, &mut position, floor)? {
                Ok(fetched) => fetched,
                Err(stop) => return Ok(Some(stop)),
            };
            for message in fetched.messages {
                if message.offset >= end {
                    break;
                }
                if found.last().is_some_and(|last| message.offset <= last.offset) {
                    continue;
                }
                // What the batch of `start` holds below it came with the fetch: it is part of this step.
                low = low.min(message.offset);
                let weight = weigh(&message);
                bytes += weight as u64;
                self.charge(weight);
                found.push(message);
            }
            position = fetched.next;
        }
        if !found.is_empty() {
            self.record_bytes = Some(bytes / found.len() as u64);
        }
        for message in found.into_iter().rev() {
            self.take(cursor, message);
        }
        let queued = Self::queued_bytes(cursor);
        self.hold(cursor, usize::try_from(bytes).unwrap_or(usize::MAX));
        cursor.to = low.max(cursor.from);
        let covered = u64::try_from(end.saturating_sub(cursor.to)).unwrap_or(0).max(1);
        let span = u64::try_from(cursor.span).unwrap_or(1);
        let next = match self.step_bytes.saturating_mul(covered).checked_div(bytes) {
            Some(fits) => fits.clamp(1, span.saturating_mul(8)),
            None => span.saturating_mul(8),
        };
        cursor.span = i64::try_from(next).unwrap_or(i64::MAX);
        let expected = (bytes / covered).saturating_mul(next).min(CHUNK_BYTES);
        cursor.max_bytes = i32::try_from(expected).unwrap_or(FETCH_BYTES).clamp(MIN_FETCH, FETCH_BYTES);
        if let Some((offset, time)) = cursor.cut.take() {
            (cursor.to, cursor.time, cursor.dense) = (offset.saturating_add(1), time, true);
        }
        if cursor.dense {
            // No more offsets than there are places for records, and a fetch for what they weigh on the wire.
            cursor.span = cursor.span.min(i64::try_from(self.room).unwrap_or(i64::MAX));
            cursor.max_bytes = queued;
        }
        Ok(None)
    }
}

/// The page `query` of the list the `ranges` make. The messages before the page are read and counted, not kept.
pub(crate) fn read(log: &mut impl Log, ranges: &[Range], query: &Query<'_>, control: &Control<'_>) -> Result<Page, BackendError> {
    let newest = query.newest;
    let wanted = query.skip.saturating_add(query.take);
    let ranges = ranges.iter().filter(|range| range.from < range.to);
    let partitions = ranges.clone().count().max(1);
    let share = wanted.saturating_add(1).div_ceil(partitions);
    let mut cursors: Vec<Cursor> = ranges
        .map(|range| Cursor {
            partition: range.partition,
            from: range.from,
            to: range.to,
            queue: VecDeque::new(),
            held: 0,
            copied: false,
            cut: None,
            dense: false,
            time: if newest { i64::MAX } else { i64::MIN },
            span: i64::try_from(share.min(FIRST_SPAN)).unwrap_or(1),
            max_bytes: i32::try_from(share.saturating_mul(512)).unwrap_or(FETCH_BYTES).clamp(MIN_FETCH, FETCH_BYTES),
            moved: false,
            started: false,
            removed: false,
        })
        .collect();
    // The smallest is the partition whose next message, read or not, comes first in the order.
    let mut heap: BinaryHeap<Reverse<((i64, i32), usize)>> =
        cursors.iter().enumerate().map(|(at, cursor)| Reverse((rank(newest, cursor.time, cursor.partition), at))).collect();
    let mut reader = Reader {
        log,
        newest,
        fixed: query.fixed,
        filter: query.filter,
        budget: query.budget,
        control,
        step_bytes: ((query.budget / 4 / partitions) as u64).clamp(1, CHUNK_BYTES),
        record_bytes: None,
        free: false,
        hold_bytes: query.hold_bytes,
        share: (query.hold_bytes / partitions).max(SPARE_BYTES),
        room: 0,
        reread_left: query.budget,
        held: 0,
        peak_held: 0,
        slots: 0,
        peak_slots: 0,
    };
    let slots = (query.places / partitions).max(1);
    let mut page = Page { messages: Vec::new(), more: false, stopped: None, peak_held: 0, peak_slots: 0 };
    let (mut given, mut page_bytes) = (0usize, 0usize);
    while let Some(Reverse((_, at))) = heap.pop() {
        control.check()?;
        let cursor = &mut cursors[at];
        match cursor.queue.front() {
            // A row of the page that was parked is fetched first; one before the page only has to be counted.
            Some((_, Queued::Parked(_))) if given >= query.skip && given < wanted => {
                if let Some(stop) = reader.reread(cursor)? {
                    page.stopped = Some(stop);
                    break;
                }
            }
            // It is before every other partition's next one, read or not: that is its place.
            Some(_) => {
                if given >= wanted {
                    page.more = true;
                    break;
                }
                let mut weight = 0;
                if let Some((_, Queued::Held(message))) = cursor.queue.pop_front() {
                    weight = weigh(&message);
                    if given >= query.skip {
                        page_bytes += weight;
                        if page_bytes > query.page_bytes {
                            page.stopped = Some(Stop::PageBytes);
                            break;
                        }
                        page.messages.push(owned(message));
                    }
                }
                reader.given(cursor, weight);
                given += 1;
                // One that is read and waiting is enough to know the list goes on.
                if given == wanted && cursors.iter().any(|cursor| !cursor.queue.is_empty()) {
                    page.more = true;
                    break;
                }
            }
            // Only one whose older records were removed is still here with nothing left.
            None if cursor.from >= cursor.to => {
                page.stopped = Some(Stop::Removed(cursor.partition));
                break;
            }
            None => {
                if reader.budget == 0 && cursor.started {
                    page.stopped = Some(Stop::Budget);
                    break;
                }
                reader.room = (wanted - given).saturating_add(1).min(slots);
                let stop = if newest { reader.backward(cursor)? } else { reader.forward(cursor)? };
                if stop.is_some() {
                    page.stopped = stop;
                    break;
                }
            }
        }
        let cursor = &cursors[at];
        let next = cursor.queue.front().map(|(time, _)| *time).or_else(|| (cursor.from < cursor.to || cursor.removed).then_some(cursor.time));
        if let Some(time) = next {
            heap.push(Reverse((rank(newest, time, cursor.partition), at)));
        }
    }
    (page.peak_held, page.peak_slots) = (reader.peak_held, reader.peak_slots);
    Ok(page)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const MIB: usize = 1024 * 1024;
    const PLACES: usize = 256 * 1024;

    #[derive(Clone)]
    struct Stored {
        offset: i64,
        time: i64,
        value: Bytes,
    }

    #[derive(Default)]
    struct Partition {
        batches: Vec<Vec<Stored>>,
        log_start: i64,
        high: i64,
    }

    /// Logs that answer as a broker does: whole batches from the one holding the offset, at least one whatever the size.
    #[derive(Default)]
    struct Logs {
        partitions: BTreeMap<i32, Partition>,
        fetches: usize,
        /// Replies with nothing in them a partition gives before it answers.
        empty: BTreeMap<i32, u32>,
        /// The bytes of the values the fetches returned.
        served: usize,
        /// What happens to the log after the first fetch of partition 0: these records are compacted away, and the log starts here.
        compacted: Vec<i64>,
        trimmed: Option<i64>,
    }

    fn out_of_range() -> BackendError {
        BackendError::with_code("kafka.offset_out_of_range", "out of range")
    }

    impl Log for Logs {
        fn fetch(&mut self, partition: i32, offset: i64, floor: i64, max_bytes: i32) -> Result<Fetched, BackendError> {
            self.fetches += 1;
            if self.fetches > 1 && partition == 0 {
                let log = self.partitions.get_mut(&0).unwrap();
                for batch in &mut log.batches {
                    batch.retain(|record| !self.compacted.contains(&record.offset));
                }
                if let Some(start) = self.trimmed {
                    log.log_start = start;
                }
            }
            let log = &self.partitions[&partition];
            if offset < log.log_start || offset > log.high {
                return Err(out_of_range());
            }
            if let Some(left) = self.empty.get_mut(&partition).filter(|left| **left > 0) {
                *left -= 1;
                return Ok(Fetched { messages: Vec::new(), log_start: log.log_start, next: offset });
            }
            let first = log.batches.partition_point(|batch| batch.last().expect("a batch holds a record").offset < offset);
            let (mut messages, mut size, mut next) = (Vec::new(), 0, offset);
            for batch in &log.batches[first..] {
                size += batch.iter().map(|record| record.value.len()).sum::<usize>();
                if next > offset && size > max_bytes as usize {
                    break;
                }
                next = batch.last().expect("a batch holds a record").offset + 1;
                self.served += batch.iter().filter(|record| record.offset >= floor).map(|record| record.value.len()).sum::<usize>();
                messages.extend(batch.iter().filter(|record| record.offset >= floor).map(|record| Message {
                    partition,
                    offset: record.offset,
                    timestamp: record.time,
                    key: None,
                    value: Some(record.value.clone()),
                    headers: Vec::new(),
                }));
            }
            Ok(Fetched { messages, log_start: log.log_start, next })
        }

        fn earliest(&mut self, partition: i32) -> Result<i64, BackendError> {
            Ok(self.partitions[&partition].log_start)
        }
    }

    impl Logs {
        /// `records` of partition `partition` in batches of `batch`.
        fn with(mut self, partition: i32, records: Vec<Stored>, batch: usize) -> Self {
            let high = records.last().map_or(0, |record| record.offset + 1);
            let batches = records.chunks(batch).map(<[Stored]>::to_vec).collect();
            self.partitions.insert(partition, Partition { batches, log_start: 0, high });
            self
        }

        fn ranges(&self) -> Vec<Range> {
            self.partitions.iter().map(|(partition, log)| Range { partition: *partition, from: log.log_start, to: log.high }).collect()
        }

        /// The list by brute force: every record of the ranges with its time, sorted.
        fn expected(&self, ranges: &[Range], newest: bool, filter: Option<&str>) -> Vec<(i32, i64)> {
            let mut all = Vec::new();
            for range in ranges {
                let log = &self.partitions[&range.partition];
                let mut records: Vec<&Stored> =
                    log.batches.iter().flatten().filter(|record| record.offset >= range.from.max(log.log_start) && record.offset < range.to).collect();
                if newest {
                    records.reverse();
                }
                let mut time = if newest { i64::MAX } else { i64::MIN };
                for record in records {
                    if record.time >= 0 {
                        time = if newest { time.min(record.time) } else { time.max(record.time) };
                    }
                    if filter.is_none_or(|filter| String::from_utf8_lossy(&record.value).contains(filter)) {
                        all.push((time, range.partition, record.offset));
                    }
                }
            }
            all.sort_unstable();
            if newest {
                all.reverse();
            }
            all.into_iter().map(|(_, partition, offset)| (partition, offset)).collect()
        }
    }

    fn query(newest: bool, filter: Option<&str>, skip: usize, take: usize) -> Query<'_> {
        Query { newest, filter, skip, take, budget: 256 * MIB, page_bytes: 256 * MIB, hold_bytes: 256 * MIB, places: PLACES, fixed: false }
    }

    fn run(logs: &mut Logs, ranges: &[Range], query: &Query<'_>) -> Page {
        let never = || false;
        let control = Control { cancelled: &never, timeout: Duration::from_secs(5) };
        read(logs, ranges, query, &control).unwrap()
    }

    fn places(page: &Page) -> Vec<(i32, i64)> {
        page.messages.iter().map(|message| (message.partition, message.offset)).collect()
    }

    /// Every page of `size`, one after the other, until none follows or a read stops early.
    fn paged(logs: &mut Logs, ranges: &[Range], newest: bool, filter: Option<&str>, size: usize, budget: usize) -> (Vec<(i32, i64)>, Option<Stop>) {
        paged_within(logs, ranges, size, Query { budget, ..query(newest, filter, 0, size) })
    }

    fn paged_within(logs: &mut Logs, ranges: &[Range], size: usize, limits: Query<'_>) -> (Vec<(i32, i64)>, Option<Stop>) {
        let mut all = Vec::new();
        loop {
            let page = run(logs, ranges, &Query { skip: all.len(), take: size, ..limits });
            all.extend(places(&page));
            if page.stopped.is_some() {
                return (all, page.stopped);
            }
            if !page.more {
                return (all, None);
            }
            assert_eq!(page.messages.len(), size, "a page that says more follows is full");
        }
    }

    struct Random(u64);

    impl Random {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
    }

    /// A topic with offset gaps, times that go back and forth and tie, batches of any size, and values large enough that a fetch
    /// returns a few batches, not the log.
    fn random_logs(random: &mut Random) -> Logs {
        let mut logs = Logs::default();
        for partition in 0..1 + random.below(6) as i32 {
            let mut offset = 0;
            let records = (0..random.below(150))
                .map(|_| {
                    offset += if random.below(10) == 0 { 1 + random.below(500) as i64 } else { 1 };
                    let size = if random.below(4) == 0 { random.below(9_000) as usize } else { random.below(40) as usize };
                    let tag = if random.below(5) == 0 { "needle" } else { "hay" };
                    let time = if random.below(20) == 0 { -1 } else { random.below(40) as i64 };
                    Stored { offset, time, value: Bytes::from(format!("{tag}{}", "x".repeat(size))) }
                })
                .collect();
            logs = logs.with(partition, records, 1 + random.below(9) as usize);
        }
        logs
    }

    #[test]
    fn every_page_size_pages_the_same_list_once_and_in_order() {
        let mut random = Random(0x9e37_79b9_7f4a_7c15);
        for round in 0..60 {
            let mut logs = random_logs(&mut random);
            let mut ranges = logs.ranges();
            // Some rounds start inside the log, as FROM OFFSET and FROM TIMESTAMP do.
            if round % 3 == 0 {
                for range in &mut ranges {
                    range.from = random.below(range.to as u64 + 1) as i64;
                }
            }
            for newest in [false, true] {
                for filter in [None, Some("needle")] {
                    let expected = logs.expected(&ranges, newest, filter);
                    // Every other round keeps nothing but the next few of a partition and fetches the rest again; two rounds of four
                    // have so few places that the queues are cut and the partitions read on from there.
                    let hold_bytes = if round % 2 == 0 { 0 } else { 256 * MIB };
                    let places = if round % 4 < 2 { 1 + random.below(40) as usize } else { PLACES };
                    // One row a page over a queue of one place takes a fetch for every row before it: too slow to page.
                    for size in [1, 3, 7, 50, 2000].into_iter().filter(|&size| size > 3 || places == PLACES) {
                        let limits = Query { hold_bytes, places, ..query(newest, filter, 0, size) };
                        let (all, stopped) = paged_within(&mut logs, &ranges, size, limits);
                        assert_eq!(stopped, None);
                        assert_eq!(all, expected, "round {round}, newest {newest}, filter {filter:?}, pages of {size}");
                    }
                    for partition in logs.partitions.keys() {
                        let offsets: Vec<i64> = expected.iter().filter(|(p, _)| p == partition).map(|(_, offset)| *offset).collect();
                        assert!(offsets.windows(2).all(|pair| (pair[0] < pair[1]) != newest), "a partition keeps its offset order");
                    }
                }
            }
        }
    }

    #[test]
    fn out_of_order_times_neither_repeat_nor_lose_a_message() {
        let records = [(0, 100), (1, 50), (2, 10)].map(|(offset, time)| Stored { offset, time, value: Bytes::from_static(b"v") }).to_vec();
        let mut logs = Logs::default().with(0, records, 1);
        let ranges = logs.ranges();
        assert_eq!(paged(&mut logs, &ranges, false, None, 1, MIB).0, [(0, 0), (0, 1), (0, 2)]);
        assert_eq!(paged(&mut logs, &ranges, true, None, 1, MIB).0, [(0, 2), (0, 1), (0, 0)]);
    }

    #[test]
    fn a_record_with_no_time_does_not_put_its_partition_last() {
        let records = |times: &[i64]| times.iter().enumerate().map(|(offset, &time)| Stored { offset: offset as i64, time, value: Bytes::from_static(b"v") }).collect();
        let mut logs = Logs::default().with(0, records(&[10, -1, 30]), 1).with(1, records(&[5, 20]), 1);
        let ranges = logs.ranges();
        // The record with no time goes with the one given before it.
        assert_eq!(paged(&mut logs, &ranges, true, None, 2, MIB).0, [(0, 2), (0, 1), (1, 1), (0, 0), (1, 0)]);
    }

    #[test]
    fn a_spent_budget_gives_a_proven_start_of_the_list_and_says_so() {
        let mut random = Random(0x0123_4567_89ab_cdef);
        let mut stops = 0;
        for _ in 0..80 {
            let mut logs = random_logs(&mut random);
            let ranges = logs.ranges();
            let budget = 1 + random.below(300_000) as usize;
            for newest in [false, true] {
                for filter in [None, Some("needle")] {
                    let expected = logs.expected(&ranges, newest, filter);
                    let (all, stopped) = paged(&mut logs, &ranges, newest, filter, 7, budget);
                    assert!(expected.starts_with(&all), "newest {newest}: what was given is the start of the list, with no hole");
                    match stopped {
                        Some(stop) => assert_eq!(stop, Stop::Budget),
                        None => assert_eq!(all, expected),
                    }
                    stops += usize::from(stopped.is_some());
                }
            }
        }
        assert!(stops > 20, "the budgets cut some reads: {stops}");
    }

    #[test]
    fn a_page_holds_at_most_its_bytes_and_says_so() {
        let records = (0..10).map(|offset| Stored { offset, time: offset, value: Bytes::from(vec![b'x'; 1000]) }).collect();
        let mut logs = Logs::default().with(0, records, 2);
        let ranges = logs.ranges();
        let page = run(&mut logs, &ranges, &Query { page_bytes: 3500, ..query(false, None, 4, 5) });
        assert_eq!((places(&page), page.stopped), (vec![(0, 4), (0, 5), (0, 6)], Some(Stop::PageBytes)));
    }

    #[test]
    fn newest_first_reaches_the_last_message_of_large_ones() {
        // 1000 messages that are too many for the budget, a page of 200 that is not: what is read starts at the end.
        let value = Bytes::from(vec![b'x'; 100 * 1024]);
        let records = (0..1000).map(|offset| Stored { offset, time: offset, value: value.clone() }).collect();
        let mut logs = Logs::default().with(0, records, 1);
        let ranges = logs.ranges();
        let page = run(&mut logs, &ranges, &Query { budget: 26 * MIB, ..query(true, None, 0, 200) });
        assert_eq!(page.stopped, None);
        assert!(page.more);
        assert_eq!(places(&page), (800..1000).rev().map(|offset| (0, offset)).collect::<Vec<_>>());
    }

    #[test]
    fn large_messages_of_many_partitions_are_all_reached_within_the_budget() {
        // 100 partitions of 20 messages: a first step of several per partition would spend the budget before the last one.
        let value = Bytes::from(vec![b'x'; 100 * 1024]);
        let mut logs = Logs::default();
        for partition in 0..100 {
            let records = (0..20).map(|offset| Stored { offset, time: offset * 100 + i64::from(partition), value: value.clone() }).collect();
            logs = logs.with(partition, records, 1);
        }
        let ranges = logs.ranges();
        for newest in [false, true] {
            // The page and one message of each partition ahead of it: about 300 of the 2000.
            let page = run(&mut logs, &ranges, &Query { budget: 34 * MIB, ..query(newest, None, 0, 200) });
            assert_eq!(page.stopped, None, "newest {newest}");
            assert_eq!(places(&page), logs.expected(&ranges, newest, None)[..200]);
        }
    }

    #[test]
    fn a_wide_topic_of_large_batches_gives_a_page_and_keeps_little_of_it_in_memory() {
        // 256 partitions of 100 KiB records, and a budget that the first read of each uses up.
        let value = Bytes::from(vec![b'x'; 100 * 1024]);
        let mut logs = Logs::default();
        for partition in 0..256 {
            let records = (0..4).map(|offset| Stored { offset, time: offset * 1000 + i64::from(partition), value: value.clone() }).collect();
            logs = logs.with(partition, records, 1);
        }
        let ranges = logs.ranges();
        for newest in [false, true] {
            let hold = 4 * MIB;
            let page = run(&mut logs, &ranges, &Query { budget: 256 * 100 * 1024, hold_bytes: hold, ..query(newest, None, 0, 200) });
            assert_eq!((page.stopped, page.more), (None, true), "newest {newest}");
            assert_eq!(places(&page), logs.expected(&ranges, newest, None)[..200], "newest {newest}");
            assert!(page.peak_held <= 2 * hold + 256 * SPARE_BYTES, "newest {newest}: {} held", page.peak_held);
            // The rows past the first read of each partition are proven too.
            let page = run(&mut logs, &ranges, &Query { hold_bytes: hold, ..query(newest, None, 250, 100) });
            assert_eq!(places(&page), logs.expected(&ranges, newest, None)[250..350], "newest {newest}");
        }
    }

    /// `partitions` partitions of one batch of `records` records of `size` bytes each.
    fn one_batch_each(partitions: i32, records: i64, size: usize) -> Logs {
        let value = Bytes::from(vec![b'x'; size]);
        let mut logs = Logs::default();
        for partition in 0..partitions {
            let records = (0..records).map(|offset| Stored { offset, time: offset * 1000 + i64::from(partition), value: value.clone() }).collect::<Vec<_>>();
            let batch = records.len().max(1);
            logs = logs.with(partition, records, batch);
        }
        logs
    }

    #[test]
    fn a_partition_queues_no_more_records_than_the_page_can_still_use() {
        // 64 partitions of 5000 small records, one batch each: queued whole they would be 320 000 places.
        let mut logs = one_batch_each(64, 5000, 8);
        let ranges = logs.ranges();
        for newest in [false, true] {
            for hold in [0, 256 * MIB] {
                let page = run(&mut logs, &ranges, &Query { hold_bytes: hold, ..query(newest, None, 0, 200) });
                assert_eq!(places(&page), logs.expected(&ranges, newest, None)[..200]);
                assert!(page.peak_slots <= 64 * 201, "newest {newest}: {} places", page.peak_slots);
            }
            // A deep page takes some 1400 rows of each partition: with 100 places each, it is held to them and reads on from where
            // the queues were cut. Each partition is one batch here, so every time is the whole batch again, and the budget says so.
            let page = run(&mut logs, &ranges, &Query { places: 64 * 100, budget: 2048 * MIB, ..query(newest, None, 90_000, 200) });
            assert_eq!(places(&page), logs.expected(&ranges, newest, None)[90_000..90_200], "newest {newest}");
            assert!(page.peak_slots <= 64 * 100, "newest {newest}: {} places", page.peak_slots);
        }
    }

    #[test]
    fn a_partition_whose_queue_was_cut_is_not_read_far_past_what_it_can_queue() {
        // Partition 0 holds what comes first in the order, 100 000 records; 63 others hold ten each that come after it.
        let value = Bytes::from(vec![b'x'; 100]);
        for newest in [false, true] {
            let mut logs = Logs::default();
            for partition in 0..64 {
                let (count, first) = match (partition, newest) {
                    (0, false) => (100_000, 0),
                    (0, true) => (100_000, 1_000_000),
                    (_, false) => (10, 2_000_000),
                    (_, true) => (10, 0),
                };
                let records = (0..count).map(|offset| Stored { offset, time: first + offset, value: value.clone() }).collect();
                logs = logs.with(partition, records, 100);
            }
            let ranges = logs.ranges();
            // A deep page of one partition with 1000 places each.
            let page = run(&mut logs, &ranges, &Query { places: 64 * 1000, ..query(newest, None, 50_000, 200) });
            assert_eq!(places(&page), logs.expected(&ranges, newest, None)[50_000..50_200], "newest {newest}");
            let needed = 50_201 * value.len();
            assert!(logs.served <= 2 * needed, "newest {newest}: {} bytes fetched for {needed}", logs.served);
        }
    }

    #[test]
    fn a_fetch_made_again_keeps_what_the_memory_has_room_for() {
        // 64 batches of 100 records of 20 KiB: one record a time would be nearly a fetch for each of 1000 rows.
        let mut logs = one_batch_each(64, 100, 20 * 1024);
        let ranges = logs.ranges();
        for newest in [false, true] {
            logs.fetches = 0;
            let page = run(&mut logs, &ranges, &Query { hold_bytes: 8 * MIB, ..query(newest, None, 0, 1000) });
            assert_eq!(page.stopped, None, "newest {newest}");
            assert_eq!(places(&page), logs.expected(&ranges, newest, None)[..1000], "newest {newest}");
            assert!(logs.fetches <= 300, "newest {newest}: {} fetches", logs.fetches);
        }
    }

    #[test]
    fn what_is_fetched_again_has_a_limit() {
        // One batch of 20 MiB and no memory to keep any of it: every row is the batch again.
        let mut logs = one_batch_each(1, 1000, 20 * 1024);
        let ranges = logs.ranges();
        let page = run(&mut logs, &ranges, &Query { budget: 100 * MIB, hold_bytes: 0, ..query(false, None, 0, 500) });
        assert_eq!(page.stopped, Some(Stop::Budget));
        assert!(!page.messages.is_empty() && logs.expected(&ranges, false, None).starts_with(&places(&page)));
        assert!(logs.fetches <= 10, "{} fetches of 20 MiB against 100 MiB", logs.fetches);
    }

    #[test]
    fn a_parked_record_compacted_away_leaves_no_gap_behind_it() {
        // Two of the queued records go between the first read and the second: the page then needs more than the queue had.
        for (newest, gone, expected) in [(false, vec![1, 2], [0, 3, 4, 5, 6]), (true, vec![18, 17], [19, 16, 15, 14, 13])] {
            let mut logs = one_batch_each(1, 20, 20 * 1024);
            let ranges = logs.ranges();
            logs.compacted = gone;
            let page = run(&mut logs, &ranges, &Query { hold_bytes: 0, ..query(newest, None, 0, 5) });
            assert_eq!(places(&page), expected.map(|offset| (0, offset)), "newest {newest}");
            assert_eq!((page.stopped, page.more), (None, true));
        }
    }

    #[test]
    fn a_parked_record_that_retention_removed_ends_the_read() {
        let mut logs = one_batch_each(1, 20, 20 * 1024);
        let ranges = logs.ranges();
        logs.trimmed = Some(10);
        let page = run(&mut logs, &ranges, &Query { hold_bytes: 0, ..query(false, None, 0, 5) });
        assert_eq!((page.stopped, page.messages.len()), (Some(Stop::Removed(0)), 0));
    }

    /// A log of control batches: every fetch moves on one offset and holds nothing.
    struct Markers(usize);

    impl Log for Markers {
        fn fetch(&mut self, _: i32, offset: i64, _: i64, _: i32) -> Result<Fetched, BackendError> {
            self.0 += 1;
            Ok(Fetched { messages: Vec::new(), log_start: 0, next: offset + 1 })
        }

        fn earliest(&mut self, _: i32) -> Result<i64, BackendError> {
            Ok(0)
        }
    }

    #[test]
    fn fetches_that_only_move_on_spend_the_budget_too() {
        let never = || false;
        let control = Control { cancelled: &never, timeout: Duration::from_secs(5) };
        let ranges = [Range { partition: 0, from: 0, to: 1 << 40 }];
        for newest in [false, true] {
            let mut log = Markers(0);
            let page = read(&mut log, &ranges, &Query { budget: MIB, ..query(newest, None, 0, 10) }, &control).unwrap();
            assert_eq!(page.stopped, Some(Stop::Budget), "newest {newest}");
            assert!(log.0 <= MIB / FETCH_COST + 64, "newest {newest}: {} fetches", log.0);
        }
    }

    #[test]
    fn small_records_weigh_their_structs() {
        let message = Message { partition: 0, offset: 0, timestamp: 0, key: None, value: None, headers: vec![(String::new(), None); 10] };
        assert!(weigh(&message) >= std::mem::size_of::<Message>() + 10 * std::mem::size_of::<(String, Option<Bytes>)>());
    }

    #[test]
    fn the_last_partitions_of_a_wide_topic_are_read() {
        let mut logs = Logs::default();
        for partition in 0..100 {
            let records = if partition < 95 {
                Vec::new()
            } else {
                (0..10).map(|offset| Stored { offset, time: offset, value: Bytes::from_static(b"v") }).collect()
            };
            logs = logs.with(partition, records, 3);
        }
        let ranges = logs.ranges();
        for newest in [false, true] {
            let page = run(&mut logs, &ranges, &query(newest, None, 0, 200));
            assert_eq!((page.more, page.stopped, page.messages.len()), (false, None, 50));
        }
    }

    #[test]
    fn a_compacted_partition_takes_few_fetches_however_far_apart_its_records_are() {
        let records: Vec<Stored> = (1..=50).map(|n| Stored { offset: n * 200_000, time: n, value: Bytes::from_static(b"v") }).collect();
        let mut logs = Logs::default().with(0, records, 1);
        let ranges = logs.ranges();
        for newest in [false, true] {
            logs.fetches = 0;
            let page = run(&mut logs, &ranges, &query(newest, None, 0, 200));
            assert_eq!((page.messages.len(), page.more, page.stopped), (50, false, None));
            assert!(logs.fetches <= 40, "newest {newest}: {} fetches over 10 million offsets", logs.fetches);
        }
    }

    #[test]
    fn a_fetch_with_nothing_is_asked_again_and_then_the_read_says_it_stopped() {
        let records: Vec<Stored> = (0..20).map(|offset| Stored { offset, time: offset, value: Bytes::from_static(b"v") }).collect();
        let mut logs = Logs::default().with(0, records.clone(), 2).with(1, records, 2);
        let ranges = logs.ranges();
        for newest in [false, true] {
            let expected = logs.expected(&ranges, newest, None);
            logs.empty.insert(1, EMPTY_TRIES);
            let page = run(&mut logs, &ranges, &query(newest, None, 0, 100));
            assert_eq!((places(&page), page.stopped), (expected.clone(), None), "a reply or two with nothing is not the end");
            logs.empty.insert(1, EMPTY_TRIES + 1);
            let page = run(&mut logs, &ranges, &query(newest, None, 0, 100));
            assert_eq!(page.stopped, Some(Stop::NoData(1)));
            assert!(expected.starts_with(&places(&page)), "newest {newest}");
        }
    }

    #[test]
    fn a_log_start_that_moved_is_read_on_from_where_it_is_now() {
        let records: Vec<Stored> = (0..100).map(|offset| Stored { offset, time: offset % 7, value: Bytes::from_static(b"v") }).collect();
        for (newest, size) in [(false, 3), (true, 3), (true, 500)] {
            let mut logs = Logs::default().with(0, records.clone(), 1);
            let ranges = logs.ranges();
            // Retention removed the first 40 after the offsets were listed.
            let log = logs.partitions.get_mut(&0).unwrap();
            log.batches.drain(..40);
            log.log_start = 40;
            let expected = logs.expected(&ranges, newest, None);
            assert_eq!(expected.len(), 60);
            assert_eq!(paged(&mut logs, &ranges, newest, None, size, MIB), (expected, None), "newest {newest}");
        }
    }

    #[test]
    fn a_filter_reads_the_message_not_the_note_of_a_cut_cell() {
        let message = |value: Vec<u8>| Message { partition: 0, offset: 0, timestamp: 0, key: None, value: Some(Bytes::from(value)), headers: Vec::new() };
        let long = message(vec![b'x'; records::CELL_LIMIT + 1]);
        assert!(matches(Some("xxx"), &long));
        assert!(!matches(Some("bytes"), &long) && !matches(Some("cut at"), &long));
        // Binary is found by the base64 the cell shows.
        assert!(matches(Some("//4a"), &message(vec![0xff, 0xfe, 0])));
    }

    #[test]
    fn ranges_of_an_earlier_page_stop_where_retention_removed_from_them() {
        let records: Vec<Stored> = (0..100).map(|offset| Stored { offset, time: offset, value: Bytes::from_static(b"v") }).collect();
        for newest in [false, true] {
            let mut logs = Logs::default().with(0, records.clone(), 1).with(1, records.clone(), 1);
            let ranges = logs.ranges();
            let expected = logs.expected(&ranges, newest, None);
            let log = logs.partitions.get_mut(&0).unwrap();
            log.batches.drain(..40);
            log.log_start = 40;
            let fixed = |skip, take| Query { fixed: true, ..query(newest, None, skip, take) };
            let page = run(&mut logs, &ranges, &fixed(0, 500));
            assert_eq!(page.stopped, Some(Stop::Removed(0)), "newest {newest}");
            // Newest first what is above the removed records is as it was; oldest first the removed ones came first.
            assert!(expected.starts_with(&places(&page)), "newest {newest}");
            assert_eq!(places(&page).is_empty(), !newest);
            // A page that does not reach them is whole.
            if newest {
                let page = run(&mut logs, &ranges, &fixed(10, 20));
                assert_eq!((places(&page), page.stopped), (expected[10..30].to_vec(), None));
            }
        }
    }

    #[test]
    fn a_kept_message_owns_its_bytes_so_the_frame_it_came_from_can_be_freed() {
        let frame = Bytes::from(vec![7u8; 1 << 20]);
        let (first, second) = (frame.slice(10..20), frame.slice(100..130));
        let kept = owned(Message { partition: 0, offset: 0, timestamp: 0, key: Some(first.clone()), value: Some(second.clone()), headers: vec![("h".into(), Some(first.clone()))] });
        let (key, value) = (kept.key.unwrap(), kept.value.unwrap());
        assert_eq!((&key[..], &value[..]), (&first[..], &second[..]));
        // Not slices of the frame: other storage, equal in content.
        let inside = |bytes: &Bytes| frame.as_ptr() <= bytes.as_ptr() && bytes.as_ptr() < frame.as_ptr().wrapping_add(frame.len());
        assert!(!inside(&key) && !inside(&value) && !inside(kept.headers[0].1.as_ref().unwrap()));
    }
}
