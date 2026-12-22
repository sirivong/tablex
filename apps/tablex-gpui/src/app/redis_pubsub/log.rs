//! The messages a Pub/Sub tab holds, as a window without a window: bounded, filterable, pausable.
//!
//! The log keeps the newest [`MAX_MESSAGES`] messages and about [`MAX_BYTES`] of them; a message that goes is counted, never silently
//! lost. Pause freezes what the table shows (new messages are kept and counted); Resume shows them. A text filter keeps the `seq` of
//! each message that matches, updated as messages arrive, so a repaint never scans the log.
//!
//! The log numbers the messages itself: a session's own `seq` starts at 1 again after a Retry or a reconnect, while the log stays.
//!
//! The NATS subscription tab keeps its messages in one too (with its own caps): see [`LogMessage`].

use std::collections::VecDeque;

use super::super::redis_session::PubMessage;

/// The most messages kept.
pub(super) const MAX_MESSAGES: usize = 10_000;
/// About how many bytes of messages are kept.
pub(in crate::app) const MAX_BYTES: usize = 32 << 20;
/// What a message costs besides its text.
const OVERHEAD: usize = 160;

/// What the log needs of a message.
pub(in crate::app) trait LogMessage {
    /// Its number: larger for a later message.
    fn seq(&self) -> i64;
    /// The log gives each message it takes its own number.
    fn set_seq(&mut self, seq: i64);
    /// About how many bytes of text it holds.
    fn size(&self) -> usize;
    /// Whether one of its texts holds `needle_lower` (see [`contains_ci`]).
    fn matches(&self, needle_lower: &[u8]) -> bool;
}

impl LogMessage for PubMessage {
    fn seq(&self) -> i64 {
        self.seq
    }

    fn set_seq(&mut self, seq: i64) {
        self.seq = seq;
    }

    fn size(&self) -> usize {
        self.payload.len() + self.preview.len() + self.channel.len() + self.pattern.as_ref().map_or(0, String::len)
    }

    fn matches(&self, needle_lower: &[u8]) -> bool {
        contains_ci(self.channel.as_bytes(), needle_lower)
            || self.pattern.as_ref().is_some_and(|pattern| contains_ci(pattern.as_bytes(), needle_lower))
            || contains_ci(&self.payload, needle_lower)
    }
}

fn cost(message: &impl LogMessage) -> usize {
    OVERHEAD + message.size()
}

/// `text` contains `needle_lower` (already lowercase), ignoring case. An ASCII needle is compared in place; one with other letters
/// (Vietnamese) needs the text lowercased, which only a text that has such letters can match.
pub(in crate::app) fn contains_ci(text: &[u8], needle_lower: &[u8]) -> bool {
    if needle_lower.is_ascii() {
        return needle_lower.is_empty() || text.windows(needle_lower.len()).any(|window| window.eq_ignore_ascii_case(needle_lower));
    }
    !text.is_ascii() && String::from_utf8_lossy(text).to_lowercase().contains(&*String::from_utf8_lossy(needle_lower))
}

pub(in crate::app) struct MessageLog<M = PubMessage> {
    /// Oldest first; `seq` increases along it.
    messages: VecDeque<M>,
    bytes: usize,
    max_messages: usize,
    max_bytes: usize,
    /// Messages this log let go of to stay within its caps.
    dropped_here: u64,
    /// What the driver says it dropped, and what it had dropped when the list was last cleared.
    dropped_driver: i64,
    dropped_before_clear: i64,
    /// The newest `seq` seen.
    last_seq: i64,
    /// Pause: the first `seq` that is not shown yet.
    paused_at: Option<i64>,
    /// The filter, lowercase; empty: none.
    filter: String,
    /// With a filter: the `seq` of each message that matches, oldest first.
    matches: VecDeque<i64>,
}

impl Default for MessageLog<PubMessage> {
    fn default() -> Self {
        Self::with_limits(MAX_MESSAGES, MAX_BYTES)
    }
}

impl<M: LogMessage> MessageLog<M> {
    pub(in crate::app) fn with_limits(max_messages: usize, max_bytes: usize) -> Self {
        Self { messages: VecDeque::new(), bytes: 0, max_messages, max_bytes, dropped_here: 0, dropped_driver: 0, dropped_before_clear: 0, last_seq: 0, paused_at: None, filter: String::new(), matches: VecDeque::new() }
    }

    fn matches_filter(&self, message: &M) -> bool {
        message.matches(self.filter.as_bytes())
    }

    /// Adds the messages of one poll, and notes the driver's total of dropped ones.
    pub(in crate::app) fn push_all(&mut self, messages: Vec<M>, driver_dropped: i64) {
        self.dropped_driver = self.dropped_driver.max(driver_dropped);
        for mut message in messages {
            self.last_seq += 1;
            message.set_seq(self.last_seq);
            if !self.filter.is_empty() && self.matches_filter(&message) {
                self.matches.push_back(message.seq());
            }
            self.bytes += cost(&message);
            self.messages.push_back(message);
            // The newest message always stays, however large.
            while self.messages.len() > 1 && (self.messages.len() > self.max_messages || self.bytes > self.max_bytes) {
                if let Some(oldest) = self.messages.pop_front() {
                    self.bytes -= cost(&oldest);
                    self.dropped_here += 1;
                    if self.matches.front() == Some(&oldest.seq()) {
                        self.matches.pop_front();
                    }
                }
            }
        }
    }

    /// Messages held, shown or not.
    pub(in crate::app) fn len(&self) -> usize {
        self.messages.len()
    }

    /// Messages lost to the caps (here and in the driver) since the list was cleared.
    pub(in crate::app) fn dropped(&self) -> u64 {
        self.dropped_here + u64::try_from((self.dropped_driver - self.dropped_before_clear).max(0)).unwrap_or(0)
    }

    /// The next messages come from a new session, whose driver counts what it drops from zero again.
    pub(in crate::app) fn new_session(&mut self) {
        self.dropped_here += u64::try_from((self.dropped_driver - self.dropped_before_clear).max(0)).unwrap_or(0);
        self.dropped_driver = 0;
        self.dropped_before_clear = 0;
    }

    pub(in crate::app) fn clear(&mut self) {
        self.messages.clear();
        self.matches.clear();
        self.bytes = 0;
        self.dropped_here = 0;
        self.dropped_before_clear = self.dropped_driver;
        if self.paused_at.is_some() {
            self.paused_at = Some(self.last_seq + 1);
        }
    }

    pub(in crate::app) fn is_paused(&self) -> bool {
        self.paused_at.is_some()
    }

    /// Freezes what the rows show: messages that arrive from now on are held back.
    pub(in crate::app) fn pause(&mut self) {
        self.paused_at = Some(self.last_seq + 1);
    }

    pub(in crate::app) fn resume(&mut self) {
        self.paused_at = None;
    }

    /// Messages held back by Pause.
    pub(in crate::app) fn held_back(&self) -> usize {
        self.paused_at.map_or(0, |at| self.messages.len() - self.messages.partition_point(|message| message.seq() < at))
    }

    /// Changes the filter (what the rows show, not what is held).
    pub(in crate::app) fn set_filter(&mut self, text: &str) {
        let text = text.trim().to_lowercase();
        if text == self.filter {
            return;
        }
        self.filter = text;
        self.matches = if self.filter.is_empty() { VecDeque::new() } else { self.messages.iter().filter(|message| self.matches_filter(message)).map(|message| message.seq()).collect() };
    }

    /// How many rows the table shows.
    pub(in crate::app) fn rows(&self) -> usize {
        match (self.filter.is_empty(), self.paused_at) {
            (true, None) => self.messages.len(),
            (true, Some(at)) => self.messages.partition_point(|message| message.seq() < at),
            (false, None) => self.matches.len(),
            (false, Some(at)) => self.matches.partition_point(|seq| *seq < at),
        }
    }

    /// The message of row `row`, oldest first.
    pub(in crate::app) fn row(&self, row: usize) -> Option<&M> {
        if self.filter.is_empty() {
            self.messages.get(row)
        } else {
            self.by_seq(*self.matches.get(row)?)
        }
    }

    /// The message with this `seq`, while it is still held.
    pub(in crate::app) fn by_seq(&self, seq: i64) -> Option<&M> {
        let at = self.messages.binary_search_by_key(&seq, LogMessage::seq).ok()?;
        self.messages.get(at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(seq: i64, channel: &str, payload: &str) -> PubMessage {
        PubMessage { seq, received_ms: 0, pattern: None, channel: channel.into(), preview: payload.into(), payload: payload.as_bytes().to_vec(), truncated: false }
    }

    fn rows(log: &MessageLog) -> Vec<i64> {
        (0..log.rows()).map(|row| log.row(row).unwrap().seq).collect()
    }

    #[test]
    fn the_log_keeps_the_newest_messages_and_counts_what_it_lets_go_of() {
        let mut log = MessageLog::with_limits(3, usize::MAX);
        log.push_all((1..=5).map(|n| message(n, "c", "x")).collect(), 0);
        assert_eq!(rows(&log), [3, 4, 5]);
        assert_eq!(log.dropped(), 2);
        // The driver's drops count too, once.
        log.push_all(vec![message(9, "c", "x")], 4);
        log.push_all(vec![message(10, "c", "x")], 4);
        assert_eq!(log.dropped(), 2 + 2 + 4, "two more here and the driver's four");
    }

    #[test]
    fn a_filter_ignores_the_case_of_vietnamese_letters_as_of_ascii_ones() {
        assert!(contains_ci("Đơn hàng MỚI".as_bytes(), "đơn".as_bytes()));
        assert!(contains_ci("Đơn hàng MỚI".as_bytes(), "mới".as_bytes()));
        assert!(contains_ci("Đơn HÀNG".as_bytes(), b"ng") && !contains_ci(b"don", "đơn".as_bytes()));
    }

    #[test]
    fn the_log_is_bounded_in_bytes_and_keeps_the_newest_message_whatever_its_size() {
        let mut log = MessageLog::with_limits(usize::MAX, 3 * (OVERHEAD + 100 + 100 + 1));
        for n in 1..=10 {
            log.push_all(vec![message(n, "c", &"p".repeat(100))], 0);
        }
        assert_eq!(log.len(), 3);
        let mut tiny = MessageLog::with_limits(usize::MAX, 10);
        tiny.push_all(vec![message(1, "c", &"p".repeat(500))], 0);
        assert_eq!((tiny.len(), tiny.dropped()), (1, 0));
    }

    #[test]
    fn the_default_caps_are_ten_thousand_messages_and_32_mib() {
        assert_eq!((MAX_MESSAGES, MAX_BYTES), (10_000, 32 << 20));
        let mut log = MessageLog::default();
        log.push_all((1..=10_050).map(|n| message(n, "c", "x")).collect(), 0);
        assert_eq!((log.len(), log.dropped()), (10_000, 50));
    }

    #[test]
    fn a_new_session_numbers_from_one_again_and_the_log_goes_on() {
        let mut log = MessageLog::default();
        log.push_all(vec![message(1, "c", "old one"), message(2, "c", "old two")], 5);
        log.pause();
        log.new_session();
        log.push_all(vec![message(1, "c", "new one")], 3);
        assert_eq!(rows(&log), [1, 2], "the pause holds the new message back");
        assert_eq!(log.held_back(), 1);
        log.resume();
        assert_eq!(rows(&log), [1, 2, 3]);
        assert_eq!(log.by_seq(3).unwrap().payload, b"new one");
        assert_eq!(log.dropped(), 5 + 3, "what each session's driver dropped");
        log.set_filter("new");
        assert_eq!(rows(&log), [3]);
    }

    #[test]
    fn pause_freezes_the_rows_and_resume_shows_what_came() {
        let mut log = MessageLog::default();
        log.push_all((1..=3).map(|n| message(n, "c", "x")).collect(), 0);
        log.pause();
        log.push_all((4..=6).map(|n| message(n, "c", "x")).collect(), 0);
        assert!(log.is_paused());
        assert_eq!((rows(&log), log.held_back(), log.len()), (vec![1, 2, 3], 3, 6));
        log.resume();
        assert_eq!((rows(&log), log.held_back()), (vec![1, 2, 3, 4, 5, 6], 0));
        // Pausing an empty log holds back everything that comes.
        let mut empty = MessageLog::default();
        empty.pause();
        empty.push_all(vec![message(1, "c", "x")], 0);
        assert_eq!((empty.rows(), empty.held_back()), (0, 1));
    }

    #[test]
    fn the_filter_matches_channel_pattern_and_payload_without_regard_to_case_and_follows_new_messages() {
        let mut log = MessageLog::default();
        log.push_all(vec![message(1, "news.sport", "Goal"), message(2, "news.tech", "chip"), message(3, "alerts", "GOAL!")], 0);
        log.set_filter("goal");
        assert_eq!(rows(&log), [1, 3]);
        log.set_filter("NEWS.");
        assert_eq!(rows(&log), [1, 2]);
        let mut with_pattern = message(4, "x", "y");
        with_pattern.pattern = Some("news.*".into());
        log.push_all(vec![with_pattern, message(5, "other", "z")], 0);
        assert_eq!(rows(&log), [1, 2, 4]);
        log.set_filter("");
        assert_eq!(log.rows(), 5);
        log.set_filter("nothing");
        assert_eq!(log.rows(), 0);
    }

    #[test]
    fn a_message_that_leaves_takes_its_match_with_it() {
        let mut log = MessageLog::with_limits(2, usize::MAX);
        log.set_filter("a");
        log.push_all(vec![message(1, "a", ""), message(2, "b", ""), message(3, "a", "")], 0);
        assert_eq!(rows(&log), [3]);
        assert!(log.by_seq(1).is_none());
        assert_eq!(log.by_seq(3).unwrap().seq, 3);
    }

    #[test]
    fn clear_empties_the_list_and_the_dropped_count_but_a_paused_log_stays_paused() {
        let mut log = MessageLog::with_limits(2, usize::MAX);
        log.push_all((1..=4).map(|n| message(n, "c", "x")).collect(), 3);
        assert_eq!(log.dropped(), 2 + 3);
        log.pause();
        log.clear();
        assert_eq!((log.len(), log.dropped(), log.held_back()), (0, 0, 0));
        log.push_all(vec![message(5, "c", "x")], 3);
        assert_eq!((log.rows(), log.held_back(), log.dropped()), (0, 1, 0));
        log.resume();
        assert_eq!(rows(&log), [5]);
    }
}
