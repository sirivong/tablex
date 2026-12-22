//! The live subscription tab of a NATS connection: the messages of the subjects it subscribes to, as they arrive.
//!
//! **Costs.** The tab polls its own session in a loop (`nats.subscribe`, a long poll the driver answers as soon as a message is buffered,
//! or after half a second): one request at a time, parked on a worker thread, so an idle tab costs a wake-up every half second and no
//! repaint. A poll's messages are turned into rows on the worker, pushed into the bounded [`Log`] in one step, and the tab repaints once
//! for them. The list is a `uniform_list`: only the rows in view are built, a row has no entity or timer of its own.
//!
//! The log keeps the newest [`MAX_ROWS`] messages; one that goes is counted, never silently lost (the driver counts what its own
//! buffer dropped). Pause freezes what the list shows (new messages are kept and counted); Clear empties it.

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::Arc;

use gpui::{Entity, Subscription, UniformListScrollHandle, WeakEntity};
use gpui_component::input::{InputEvent, InputState};

use super::super::*;
use super::model::Grid;
use super::session::{release, with_api, Slot, Source};
use crate::sql_account::catalog::ReadError;

/// The most messages kept.
pub(super) const MAX_ROWS: usize = 5_000;
const ROW_HEIGHT: f32 = 24.0;
const TIME_WIDTH: f32 = 96.0;
const SUBJECT_WIDTH: f32 = 220.0;
const PATTERN_WIDTH: f32 = 150.0;
const LEFT_WIDTH: f32 = 250.0;
const DETAIL_WIDTH: f32 = 360.0;
/// How long a poll waits for a message, and the most it takes.
const POLL_WAIT_MS: u64 = 500;
const POLL_ROWS: u64 = 500;

/// One message of the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Row {
    pub seq: u64,
    pub time: String,
    pub subject: String,
    pub pattern: String,
    pub reply: Option<String>,
    pub headers: Option<String>,
    pub format: String,
    pub data: String,
    pub truncated: bool,
    /// One line of the data for the list.
    pub preview: String,
}

/// What one poll gave: rows, and the messages the driver's buffer dropped since the session began.
pub(super) struct Polled {
    pub rows: Vec<Row>,
    pub dropped: u64,
}

fn preview_of(data: &str) -> String {
    let mut line: String = data.chars().take(200).map(|ch| if ch.is_control() { ' ' } else { ch }).collect();
    if data.chars().count() > 200 {
        line.push('\u{2026}');
    }
    line
}

pub(super) fn rows_of(grid: &Grid) -> Polled {
    let rows = (0..grid.rows.len())
        .filter_map(|row| {
            let data = grid.text(row, "data").unwrap_or_default().to_owned();
            let cell = |name: &str| grid.index(name).filter(|column| !grid.nulls[row][*column]).and_then(|_| grid.text(row, name)).map(str::to_owned);
            Some(Row {
                seq: grid.number(row, "seq")?,
                time: grid.text(row, "received").unwrap_or_default().to_owned(),
                subject: grid.text(row, "subject")?.to_owned(),
                pattern: grid.text(row, "pattern").unwrap_or_default().to_owned(),
                reply: cell("reply"),
                headers: cell("headers"),
                format: grid.text(row, "format").unwrap_or_default().to_owned(),
                truncated: grid.text(row, "truncated") == Some("true"),
                preview: preview_of(&data),
                data,
            })
        })
        .collect::<Vec<_>>();
    let dropped = rows.len().checked_sub(1).and_then(|last| grid.number(last, "dropped")).unwrap_or(0);
    Polled { rows, dropped }
}

fn contains_ci(text: &str, needle_lower: &str) -> bool {
    needle_lower.is_empty() || text.to_lowercase().contains(needle_lower)
}

/// The messages the tab holds: bounded, filterable, pausable. A filter keeps the `seq` of each match as messages arrive, so a repaint
/// never scans the log.
#[derive(Default)]
pub(super) struct Log {
    rows: VecDeque<Row>,
    dropped_here: u64,
    dropped_driver: u64,
    dropped_before_clear: u64,
    last_seq: u64,
    paused_at: Option<u64>,
    filter: String,
    matches: VecDeque<u64>,
}

impl Log {
    fn matches_filter(&self, row: &Row) -> bool {
        contains_ci(&row.subject, &self.filter) || contains_ci(&row.pattern, &self.filter) || contains_ci(&row.data, &self.filter)
    }

    pub(super) fn push_all(&mut self, rows: Vec<Row>, driver_dropped: u64) {
        self.dropped_driver = self.dropped_driver.max(driver_dropped);
        for row in rows {
            if !self.filter.is_empty() && self.matches_filter(&row) {
                self.matches.push_back(row.seq);
            }
            self.last_seq = self.last_seq.max(row.seq);
            self.rows.push_back(row);
            while self.rows.len() > MAX_ROWS {
                if let Some(oldest) = self.rows.pop_front() {
                    self.dropped_here += 1;
                    if self.matches.front() == Some(&oldest.seq) {
                        self.matches.pop_front();
                    }
                }
            }
        }
    }

    pub(super) fn len(&self) -> usize {
        self.rows.len()
    }

    pub(super) fn dropped(&self) -> u64 {
        self.dropped_here + self.dropped_driver.saturating_sub(self.dropped_before_clear)
    }

    pub(super) fn clear(&mut self) {
        self.rows.clear();
        self.matches.clear();
        self.dropped_here = 0;
        self.dropped_before_clear = self.dropped_driver;
        if self.paused_at.is_some() {
            self.paused_at = Some(self.last_seq + 1);
        }
    }

    pub(super) fn is_paused(&self) -> bool {
        self.paused_at.is_some()
    }

    pub(super) fn pause(&mut self) {
        self.paused_at = Some(self.last_seq + 1);
    }

    pub(super) fn resume(&mut self) {
        self.paused_at = None;
    }

    pub(super) fn set_filter(&mut self, text: &str) {
        self.filter = text.trim().to_lowercase();
        self.matches = if self.filter.is_empty() { VecDeque::new() } else { self.rows.iter().filter(|row| self.matches_filter(row)).map(|row| row.seq).collect() };
    }

    /// The messages that arrived while paused.
    pub(super) fn held_back(&self) -> usize {
        self.paused_at.map_or(0, |at| self.rows.iter().rev().take_while(|row| row.seq >= at).count())
    }

    /// The rows the list shows: the log up to the pause, through the filter.
    fn shown_end(&self) -> usize {
        self.rows.len() - self.held_back()
    }

    pub(super) fn shown(&self) -> usize {
        if self.filter.is_empty() {
            self.shown_end()
        } else {
            let end = self.paused_at.unwrap_or(u64::MAX);
            self.matches.iter().take_while(|seq| **seq < end).count()
        }
    }

    pub(super) fn row(&self, index: usize) -> Option<&Row> {
        if self.filter.is_empty() {
            return self.rows.get(index).filter(|_| index < self.shown_end());
        }
        let seq = *self.matches.get(index)?;
        self.by_seq(seq)
    }

    pub(super) fn by_seq(&self, seq: u64) -> Option<&Row> {
        let first = self.rows.front()?.seq;
        // Sequences run up by one per message, so a row is where its distance from the first says (a drop of the driver leaves gaps: search).
        let guess = usize::try_from(seq.checked_sub(first)?).ok()?;
        match self.rows.get(guess) {
            Some(row) if row.seq == seq => Some(row),
            _ => self.rows.iter().find(|row| row.seq == seq),
        }
    }
}

/// A subscription of the tab: a subject, and the queue group it joins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct Subscription_ {
    pub(in crate::app) subject: String,
    pub(in crate::app) queue: Option<String>,
}

impl Subscription_ {
    /// How the driver names it (`subject`, or `subject\0queue`).
    fn key(&self) -> String {
        match &self.queue {
            Some(queue) => format!("{}\u{0}{queue}", self.subject),
            None => self.subject.clone(),
        }
    }

    fn label(&self) -> String {
        match &self.queue {
            Some(queue) => format!("{} \u{00B7} {queue}", self.subject),
            None => self.subject.clone(),
        }
    }

    fn payload(&self) -> serde_json::Value {
        match &self.queue {
            Some(queue) => serde_json::json!({"subject": self.subject, "queue": queue}),
            None => serde_json::json!(self.subject),
        }
    }
}

pub(in crate::app) struct SubscribeView {
    root: WeakEntity<AppRoot>,
    tab_id: u64,
    connection: String,
    subject_input: Entity<InputState>,
    queue_input: Entity<InputState>,
    filter_input: Entity<InputState>,
    subscriptions: Vec<Subscription_>,
    /// Unsubscribes the next poll sends once.
    unsubscribe: Vec<String>,
    log: Log,
    selected: Option<u64>,
    scroll: UniformListScrollHandle,
    session: Slot,
    /// Counts the sessions let go of: the answer of a poll made on one is not applied.
    released: u64,
    polling: bool,
    error: Option<String>,
    /// Why the last subscription was not added (a queue group on a read-only connection); polling goes on.
    refused: Option<String>,
    disconnected: bool,
    follow: bool,
    _subscriptions: Vec<Subscription>,
}

impl SubscribeView {
    pub(super) fn new(root: WeakEntity<AppRoot>, tab_id: u64, connection: String, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let subject_input = cx.new(|cx| InputState::new(window, cx).placeholder(t!("nats.subscribe_subject_placeholder")));
        let queue_input = cx.new(|cx| InputState::new(window, cx).placeholder(t!("nats.subscribe_queue_placeholder")));
        let filter_input = cx.new(|cx| InputState::new(window, cx).placeholder(t!("nats.subscribe_filter_placeholder")));
        let subscriptions = vec![
            cx.subscribe_in(&subject_input, window, |this: &mut Self, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.subscribe(window, cx);
                }
            }),
            cx.subscribe_in(&queue_input, window, |this: &mut Self, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.subscribe(window, cx);
                }
            }),
            cx.subscribe(&filter_input, |this: &mut Self, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let text = input.read(cx).value().to_string();
                    this.log.set_filter(&text);
                    cx.notify();
                }
            }),
        ];
        Self {
            root,
            tab_id,
            connection,
            subject_input,
            queue_input,
            filter_input,
            subscriptions: Vec::new(),
            unsubscribe: Vec::new(),
            log: Log::default(),
            selected: None,
            scroll: UniformListScrollHandle::new(),
            session: Slot::default(),
            released: 0,
            polling: false,
            error: None,
            refused: None,
            disconnected: false,
            follow: true,
            _subscriptions: subscriptions,
        }
    }

    pub(in crate::app) fn connection(&self) -> &str {
        &self.connection
    }

    fn source(&self, cx: &gpui::App) -> Result<Source, String> {
        self.root.read_with(cx, |root, _| root.nats_source(&self.connection)).unwrap_or_else(|_| Err(t!("nats.window_closing").into_owned()))
    }

    /// Adds the subscription the inputs hold; the next poll applies it.
    fn subscribe(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.disconnected {
            return;
        }
        let subject = self.subject_input.read(cx).value().trim().to_owned();
        let queue = Some(self.queue_input.read(cx).value().trim().to_owned()).filter(|queue| !queue.is_empty());
        if subject.is_empty() {
            return;
        }
        if subject.contains(char::is_whitespace) || queue.as_deref().is_some_and(|queue| queue.contains(char::is_whitespace)) {
            self.error = Some(t!("nats.subscribe_no_spaces").into_owned());
            return cx.notify();
        }
        let subscription = Subscription_ { subject, queue };
        // A queue group hands each message to one member: joining one takes messages from the workers that serve it, which is a change
        // the connection's rules apply to. The app decides (it may ask), and comes back with `add_subscription`.
        if subscription.queue.is_some() {
            self.refused = None;
            let (root, view) = (self.root.clone(), cx.entity());
            window.defer(cx, move |window, cx| {
                let _ = root.update(cx, |root, cx| root.nats_queue_subscribe(view, subscription, window, cx));
            });
            return cx.notify();
        }
        self.subject_input.update(cx, |input, cx| input.set_value("", window, cx));
        self.add_subscription(subscription, None, cx);
    }

    /// Joins the subscription (the next poll applies it). `source` is handed over when the app calls: it cannot be asked for then.
    pub(in crate::app) fn add_subscription(&mut self, subscription: Subscription_, source: Option<Result<Source, String>>, cx: &mut Context<Self>) {
        if !self.subscriptions.contains(&subscription) {
            self.subscriptions.push(subscription);
        }
        self.error = None;
        self.refused = None;
        self.poll(source, cx);
        cx.notify();
    }

    /// Says why a subscription was not added.
    pub(in crate::app) fn refuse(&mut self, reason: String, cx: &mut Context<Self>) {
        self.refused = Some(reason);
        cx.notify();
    }

    fn unsubscribe_from(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.subscriptions.len() {
            let removed = self.subscriptions.remove(index);
            self.unsubscribe.push(removed.key());
            self.poll(None, cx);
            cx.notify();
        }
    }

    fn poll(&mut self, source: Option<Result<Source, String>>, cx: &mut Context<Self>) {
        let wants = !self.disconnected && self.error.is_none() && (!self.subscriptions.is_empty() || !self.unsubscribe.is_empty());
        if self.polling || !wants {
            return;
        }
        self.polling = true;
        let source = source.unwrap_or_else(|| self.source(cx));
        let payload = serde_json::json!({
            "subscribe": self.subscriptions.iter().map(Subscription_::payload).collect::<Vec<_>>(),
            "unsubscribe": std::mem::take(&mut self.unsubscribe),
            "wait_ms": POLL_WAIT_MS,
        });
        let slot = Arc::clone(&self.session);
        let released = self.released;
        cx.spawn(async move |this, cx| {
            let work = cx.background_executor().spawn(async move {
                smol::unblock(move || with_api(&slot, source, |api| api.query("nats.subscribe", None, payload, POLL_ROWS)).map(|reply| rows_of(&Grid::of(&reply.batch)))).await
            });
            let result = work.await;
            let _ = this.update(cx, |this, cx| this.polled(released, result, cx));
        })
        .detach();
    }

    fn polled(&mut self, released: u64, result: Result<Polled, ReadError>, cx: &mut Context<Self>) {
        if released != self.released {
            return;
        }
        self.polling = false;
        match result {
            Ok(polled) => {
                self.error = None;
                if !polled.rows.is_empty() || polled.dropped > 0 {
                    self.log.push_all(polled.rows, polled.dropped);
                    if self.selected.is_none() && !self.log.is_paused() {
                        self.follow = true;
                    }
                    cx.notify();
                }
                self.poll(None, cx);
            }
            Err(error) => {
                self.error = Some(error.to_string());
                cx.notify();
            }
        }
    }

    fn retry(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        self.poll(None, cx);
        cx.notify();
    }

    pub(in crate::app) fn connection_released(&mut self, cx: &mut Context<Self>) {
        self.disconnected = true;
        release(&mut self.session);
        self.released += 1;
        self.polling = false;
        self.error = Some(t!("nats.connection_closed").into_owned());
        cx.notify();
    }

    pub(in crate::app) fn connection_reopened(&mut self, source: Result<Source, String>, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.disconnected) {
            return;
        }
        self.error = None;
        self.poll(Some(source), cx);
        cx.notify();
    }

    fn select(&mut self, seq: u64, cx: &mut Context<Self>) {
        self.selected = if self.selected == Some(seq) { None } else { Some(seq) };
        cx.notify();
    }

    fn toggle_pause(&mut self, cx: &mut Context<Self>) {
        if self.log.is_paused() {
            self.log.resume();
            self.follow = self.selected.is_none();
        } else {
            self.log.pause();
        }
        cx.notify();
    }

    fn clear(&mut self, cx: &mut Context<Self>) {
        self.log.clear();
        self.selected = None;
        cx.notify();
    }

    /// Subscribes to `subject` as the Subscribe button does (the sweep types it).
    #[cfg(all(test, feature = "bench"))]
    pub(in crate::app) fn subscribe_for_sweep(&mut self, subject: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.subject_input.update(cx, |input, cx| input.set_value(subject.to_owned(), window, cx));
        self.subscribe(window, cx);
    }

    #[cfg(all(test, feature = "bench"))]
    pub(in crate::app) fn select_for_sweep(&mut self, seq: u64, cx: &mut Context<Self>) {
        self.select(seq, cx);
    }

    #[cfg(test)]
    pub(in crate::app) fn snapshot(&self) -> SubscribeSnapshot {
        SubscribeSnapshot {
            subscriptions: self.subscriptions.iter().map(Subscription_::label).collect(),
            shown: (0..self.log.shown()).filter_map(|index| self.log.row(index)).map(|row| (row.seq, row.subject.clone(), row.preview.clone())).collect(),
            held_back: self.log.held_back(),
            dropped: self.log.dropped(),
            paused: self.log.is_paused(),
            error: self.error.clone(),
            held: self.log.len(),
        }
    }
}

#[cfg(test)]
#[derive(Debug, Clone)]
pub(in crate::app) struct SubscribeSnapshot {
    pub(in crate::app) subscriptions: Vec<String>,
    pub(in crate::app) shown: Vec<(u64, String, String)>,
    pub(in crate::app) held_back: usize,
    pub(in crate::app) dropped: u64,
    pub(in crate::app) paused: bool,
    pub(in crate::app) error: Option<String>,
    pub(in crate::app) held: usize,
}

impl Drop for SubscribeView {
    /// Closing the tab ends its session (off the UI thread), which ends its subscriptions on the server.
    fn drop(&mut self) {
        release(&mut self.session);
    }
}

impl SubscribeView {
    fn message_row(&self, index: usize, row: &Row, cx: &mut Context<Self>) -> impl IntoElement {
        let seq = row.seq;
        let selected = self.selected == Some(seq);
        div()
            .id(("nats-sub-row", index))
            .debug_selector(move || format!("nats-sub-row-{index}"))
            .h(px(ROW_HEIGHT))
            .px(px(10.0))
            .flex()
            .items_center()
            .gap(px(8.0))
            .cursor_pointer()
            .text_size(px(12.0))
            .when(selected, |this| this.bg(theme::selected()))
            .on_click(cx.listener(move |this, _, _, cx| this.select(seq, cx)))
            .child(div().w(px(TIME_WIDTH)).flex_shrink_0().text_color(theme::text_muted()).child(row.time.get(11..).unwrap_or(&row.time).to_owned()))
            .child(div().w(px(SUBJECT_WIDTH)).flex_shrink_0().truncate().child(row.subject.clone()))
            .child(div().w(px(PATTERN_WIDTH)).flex_shrink_0().truncate().text_color(theme::text_muted()).child(row.pattern.clone()))
            .child(div().flex_1().min_w_0().truncate().child(row.preview.clone()))
    }

    fn chip(&self, index: usize, subscription: &Subscription_, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_id = self.tab_id;
        div()
            .debug_selector(move || format!("nats-sub-chip-{index}"))
            .flex()
            .items_center()
            .gap(px(4.0))
            .px(px(8.0))
            .py(px(2.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(theme::border())
            .child(div().truncate().child(subscription.label()))
            .child(
                Button::new(("nats-sub-remove", tab_id as usize * 1000 + index))
                    .debug_selector(move || format!("nats-sub-remove-{index}"))
                    .icon(Icon::empty().path("icons/close.svg").size(px(10.0)))
                    .ghost()
                    .compact()
                    .on_click(cx.listener(move |this, _, _, cx| this.unsubscribe_from(index, cx))),
            )
    }
}

impl Render for SubscribeView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_id = self.tab_id;
        let rows = self.log.shown();
        if std::mem::take(&mut self.follow) && rows > 0 {
            self.scroll.scroll_to_item(rows - 1, gpui::ScrollStrategy::Bottom);
        }
        let paused = self.log.is_paused();
        let held_back = self.log.held_back();
        let dropped = self.log.dropped();
        let chips: Vec<AnyElement> = self.subscriptions.iter().enumerate().map(|(index, subscription)| self.chip(index, subscription, cx).into_any_element()).collect();
        let subtitle = t!("nats.subscribe_subtitle", subscriptions = self.subscriptions.len(), messages = self.log.len()).into_owned();
        let selected = self.selected.and_then(|seq| self.log.by_seq(seq)).cloned();
        let list = if rows == 0 {
            let text = if self.subscriptions.is_empty() { t!("nats.no_subscriptions") } else { t!("nats.waiting") };
            div().flex_1().flex().items_center().justify_center().debug_selector(|| "nats-sub-empty".into()).text_size(px(12.0)).text_color(theme::text_muted()).child(text).into_any_element()
        } else {
            div()
                .debug_selector(|| "nats-sub-list".into())
                .relative()
                .flex_1()
                .min_h_0()
                .child(
                    uniform_list(
                        ("nats-sub-rows", tab_id),
                        rows,
                        cx.processor(move |this, range: Range<usize>, _window, cx| {
                            // The row is built from the log's own text (a message holds up to 64 KiB of data, which a frame never copies).
                            range.filter_map(|index| this.log.row(index).map(|row| this.message_row(index, row, cx))).collect::<Vec<_>>()
                        }),
                    )
                    .size_full()
                    .track_scroll(&self.scroll),
                )
                .child(Scrollbar::vertical(&self.scroll))
                .into_any_element()
        };
        let detail = selected.map(|row| {
            let body = crate::redis::json_pretty(&row.data).filter(|_| row.format == "json").unwrap_or_else(|| row.data.clone());
            let copy = body.clone();
            div()
                .debug_selector(|| "nats-sub-detail".into())
                .w(px(DETAIL_WIDTH))
                .flex_shrink_0()
                .h_full()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .p(px(10.0))
                .border_l_1()
                .border_color(theme::border())
                .child(div().text_size(px(13.0)).truncate().child(row.subject.clone()))
                .child(div().text_size(px(11.5)).text_color(theme::text_muted()).child(format!("#{} \u{00B7} {}", row.seq, row.time)))
                .children(row.reply.clone().map(|reply| div().text_size(px(11.5)).child(t!("nats.reply_to", subject = reply).into_owned())))
                .children(row.headers.clone().map(|headers| div().text_size(px(11.5)).child(headers)))
                .children(row.truncated.then(|| div().text_size(px(11.5)).text_color(theme::warning()).child(t!("nats.payload_cut"))))
                .child(div().id("nats-sub-detail-body").debug_selector(|| "nats-sub-detail-body".into()).flex_1().min_h_0().overflow_y_scroll().text_size(px(12.0)).child(body))
                .child(
                    Button::new(("nats-sub-copy", tab_id))
                        .label(t!("nats.copy_value"))
                        .compact()
                        .on_click(cx.listener(move |_, _, _, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string(copy.clone())))),
                )
        });
        div()
            .id(("nats-subscribe-view", tab_id))
            .debug_selector(|| "nats-subscribe-view".into())
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme::background())
            .text_size(px(12.0))
            .text_color(theme::text())
            .child(
                div()
                    .h(px(44.0))
                    .flex_shrink_0()
                    .px(px(12.0))
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .bg(theme::chrome())
                    .border_b_1()
                    .border_color(theme::border())
                    .child(Icon::empty().path("icons/nats.svg").size(px(16.0)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(div().debug_selector(|| "nats-sub-title".into()).truncate().text_size(px(13.0)).child(t!("nats.subscribe")))
                            .child(div().debug_selector(|| "nats-sub-subtitle".into()).truncate().text_size(px(11.0)).text_color(theme::text_muted()).child(subtitle)),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .child(
                        div()
                            .w(px(LEFT_WIDTH))
                            .flex_shrink_0()
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .p(px(12.0))
                            .border_r_1()
                            .border_color(theme::border())
                            .child(div().debug_selector(|| "nats-sub-subject-input".into()).child(Input::new(&self.subject_input).small().disabled(self.disconnected)))
                            .child(div().debug_selector(|| "nats-sub-queue-input".into()).child(Input::new(&self.queue_input).small().disabled(self.disconnected)))
                            .child(
                                Button::new(("nats-sub-subscribe", tab_id))
                                    .debug_selector(|| "nats-sub-subscribe".into())
                                    .label(t!("nats.subscribe"))
                                    .compact()
                                    .disabled(self.disconnected)
                                    .on_click(cx.listener(|this, _, window, cx| this.subscribe(window, cx))),
                            )
                            .child(div().debug_selector(|| "nats-sub-chips".into()).flex().flex_col().items_start().gap(px(4.0)).children(chips)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .h(px(40.0))
                                    .flex_shrink_0()
                                    .px(px(12.0))
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .border_b_1()
                                    .border_color(theme::border())
                                    .child(div().debug_selector(|| "nats-sub-filter".into()).w(px(220.0)).child(Input::new(&self.filter_input).small()))
                                    .child(
                                        Button::new(("nats-sub-pause", tab_id))
                                            .debug_selector(|| "nats-sub-pause".into())
                                            .label(if paused { t!("nats.resume") } else { t!("nats.pause") })
                                            .compact()
                                            .on_click(cx.listener(|this, _, _, cx| this.toggle_pause(cx))),
                                    )
                                    .child(
                                        Button::new(("nats-sub-clear", tab_id))
                                            .debug_selector(|| "nats-sub-clear".into())
                                            .label(t!("nats.clear"))
                                            .compact()
                                            .on_click(cx.listener(|this, _, _, cx| this.clear(cx))),
                                    )
                                    .child(div().flex_1())
                                    .children((paused && held_back > 0).then(|| div().debug_selector(|| "nats-sub-held".into()).text_color(theme::warning()).child(t!("nats.held_back", count = held_back))))
                                    .children((dropped > 0).then(|| div().debug_selector(|| "nats-sub-dropped".into()).text_color(theme::warning()).child(t!("nats.dropped", count = dropped)))),
                            )
                            .children(self.error.clone().map(|error| {
                                div()
                                    .debug_selector(|| "nats-sub-error".into())
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .px(px(12.0))
                                    .py(px(4.0))
                                    .text_color(theme::danger())
                                    .child(div().flex_1().min_w_0().truncate().child(error))
                                    .child(Button::new(("nats-sub-retry", tab_id)).debug_selector(|| "nats-sub-retry".into()).label(t!("nats.retry")).compact().on_click(cx.listener(|this, _, _, cx| this.retry(cx))))
                            }))
                            .children(self.refused.clone().map(|reason| {
                                div().debug_selector(|| "nats-sub-refused".into()).px(px(12.0)).py(px(4.0)).text_color(theme::danger()).child(reason)
                            }))
                            .child(list),
                    )
                    .children(detail),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(seq: u64, subject: &str, data: &str) -> Row {
        Row { seq, time: "2024-01-01 00:00:00.000".into(), subject: subject.into(), pattern: "a.*".into(), reply: None, headers: None, format: "text".into(), data: data.into(), truncated: false, preview: preview_of(data) }
    }

    #[test]
    fn the_log_keeps_the_newest_and_counts_what_went() {
        let mut log = Log::default();
        log.push_all((1..=MAX_ROWS as u64 + 10).map(|n| row(n, "a.b", "x")).collect(), 3);
        assert_eq!((log.len(), log.dropped()), (MAX_ROWS, 10 + 3));
        assert_eq!(log.row(0).unwrap().seq, 11);
        log.clear();
        assert_eq!((log.len(), log.dropped()), (0, 0), "a clear starts the count again");
        log.push_all(vec![row(MAX_ROWS as u64 + 11, "a.b", "x")], 5);
        assert_eq!(log.dropped(), 2, "the driver's drops after the clear");
    }

    #[test]
    fn pause_freezes_the_list_and_counts_what_arrives() {
        let mut log = Log::default();
        log.push_all(vec![row(1, "a.b", "one"), row(2, "a.b", "two")], 0);
        log.pause();
        log.push_all(vec![row(3, "a.b", "three")], 0);
        assert_eq!((log.shown(), log.held_back(), log.len()), (2, 1, 3));
        assert!(log.row(2).is_none());
        log.resume();
        assert_eq!((log.shown(), log.held_back()), (3, 0));
    }

    #[test]
    fn a_filter_keeps_its_matches_as_messages_arrive() {
        let mut log = Log::default();
        log.push_all(vec![row(1, "orders.new", "x"), row(2, "users.new", "y")], 0);
        log.set_filter("ORDERS");
        assert_eq!((log.shown(), log.row(0).unwrap().seq), (1, 1));
        log.push_all(vec![row(3, "users.old", "has orders inside")], 0);
        assert_eq!(log.shown(), 2);
        log.set_filter("");
        assert_eq!(log.shown(), 3);
    }

    #[test]
    fn a_row_is_found_by_its_sequence_even_across_a_gap() {
        let mut log = Log::default();
        log.push_all(vec![row(5, "a", "x"), row(6, "a", "y"), row(9, "a", "z")], 0);
        assert_eq!(log.by_seq(6).unwrap().data, "y");
        assert_eq!(log.by_seq(9).unwrap().data, "z");
        assert!(log.by_seq(7).is_none() && log.by_seq(1).is_none());
    }

    #[test]
    fn a_preview_is_one_short_line() {
        assert_eq!(preview_of("a\nb\tc"), "a b c");
        assert_eq!(preview_of(&"x".repeat(300)).chars().count(), 201);
    }
}
