//! The live subscription tab of a NATS connection: the messages of the subjects it subscribes to, as they arrive.
//!
//! **Costs.** The tab polls its own session in a loop (`nats.subscribe`, a long poll the driver answers as soon as a message is buffered,
//! or after half a second): one request at a time, parked on a worker thread, so an idle tab costs a wake-up every half second and no
//! repaint. A poll's messages are turned into rows on the worker, pushed into the bounded [`Log`] in one step, and the tab repaints once
//! for them. The list is a `uniform_list`: only the rows in view are built, a row has no entity or timer of its own.
//!
//! The log is the Pub/Sub tab's (`redis_pubsub::MessageLog`): it keeps the newest [`MAX_ROWS`] messages and about [`MAX_BYTES`] of
//! them; one that goes is counted, never silently lost (the driver counts what its own buffer dropped). Pause freezes what the list
//! shows (new messages are kept and counted); Clear empties it.

use std::ops::Range;
use std::sync::Arc;

use gpui::{Entity, SharedString, Subscription, UniformListScrollHandle, WeakEntity};
use gpui_component::input::{InputEvent, InputState};

use super::super::*;
use super::super::redis_pubsub::{contains_ci, LogMessage, MessageLog, MAX_BYTES};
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
    pub seq: i64,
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
                seq: i64::try_from(grid.number(row, "seq")?).ok()?,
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

impl LogMessage for Row {
    fn seq(&self) -> i64 {
        self.seq
    }

    fn set_seq(&mut self, seq: i64) {
        self.seq = seq;
    }

    fn size(&self) -> usize {
        let text = |text: &Option<String>| text.as_ref().map_or(0, String::len);
        self.time.len() + self.subject.len() + self.pattern.len() + text(&self.reply) + text(&self.headers) + self.data.len() + self.preview.len()
    }

    fn matches(&self, needle_lower: &[u8]) -> bool {
        [&self.subject, &self.pattern, &self.data].into_iter().any(|text| contains_ci(text.as_bytes(), needle_lower))
    }
}

/// The messages the tab holds: the Pub/Sub tab's log (bounded in rows and bytes, filterable, pausable), with fewer rows.
type Log = MessageLog<Row>;

fn new_log() -> Log {
    Log::with_limits(MAX_ROWS, MAX_BYTES)
}

/// The message the detail panel shows, made once when it is selected: a frame copies and parses nothing.
struct Selected {
    seq: i64,
    subject: SharedString,
    /// `#seq · time`.
    heading: SharedString,
    reply: Option<SharedString>,
    headers: Option<SharedString>,
    truncated: bool,
    /// The data, pretty-printed when it is JSON.
    body: SharedString,
}

impl Selected {
    fn of(row: &Row) -> Self {
        let body = crate::value_view::json_pretty(&row.data).filter(|_| row.format == "json").unwrap_or_else(|| row.data.clone());
        Self {
            seq: row.seq,
            subject: row.subject.clone().into(),
            heading: format!("#{} \u{00B7} {}", row.seq, row.time).into(),
            reply: row.reply.as_ref().map(|reply| t!("nats.reply_to", subject = reply.as_str()).into_owned().into()),
            headers: row.headers.clone().map(SharedString::from),
            truncated: row.truncated,
            body: body.into(),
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
    /// The queue groups whose session was lost: shown, and not joined again until the connection's rules have been asked again.
    held: Vec<Subscription_>,
    /// Unsubscribes the next poll sends once.
    unsubscribe: Vec<String>,
    log: Log,
    selected: Option<Selected>,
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
            held: Vec::new(),
            unsubscribe: Vec::new(),
            log: new_log(),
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
        if self.error.take().is_some() {
            self.rejoin(window, cx);
            // A held queue group is among those: it is not asked about a second time.
            if self.held.contains(&subscription) {
                self.refused = None;
                return cx.notify();
            }
        }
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

    /// Asks the app to join the held queue groups again, as their Subscribe did: a read-only connection refuses, one that
    /// confirms asks. After this update: the app updates the tab.
    fn rejoin(&self, window: &mut Window, cx: &mut Context<Self>) {
        for subscription in self.held.clone() {
            let (root, view) = (self.root.clone(), cx.entity());
            window.defer(cx, move |window, cx| {
                let _ = root.update(cx, |root, cx| root.nats_queue_subscribe(view, subscription, window, cx));
            });
        }
    }

    /// How many sessions the tab has let go of: a question asked before the last one is not acted on.
    pub(in crate::app) fn released(&self) -> u64 {
        self.released
    }

    /// The session went: the queue groups it had joined are not joined again on their own.
    fn hold_queue_groups(&mut self) {
        self.held = self.subscriptions.iter().filter(|subscription| subscription.queue.is_some()).cloned().collect();
    }

    /// Joins the subscription (the next poll applies it). `source` is handed over when the app calls: it cannot be asked for then.
    pub(in crate::app) fn add_subscription(&mut self, subscription: Subscription_, source: Option<Result<Source, String>>, cx: &mut Context<Self>) {
        if self.disconnected {
            return;
        }
        self.held.retain(|held| *held != subscription);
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
            self.held.retain(|held| *held != removed);
            self.unsubscribe.push(removed.key());
            self.poll(None, cx);
            cx.notify();
        }
    }

    fn poll(&mut self, source: Option<Result<Source, String>>, cx: &mut Context<Self>) {
        let wants = !self.disconnected && self.error.is_none() && (self.subscriptions.len() > self.held.len() || !self.unsubscribe.is_empty());
        if self.polling || !wants {
            return;
        }
        self.polling = true;
        let source = source.unwrap_or_else(|| self.source(cx));
        let payload = serde_json::json!({
            "subscribe": self.subscriptions.iter().filter(|subscription| !self.held.contains(subscription)).map(Subscription_::payload).collect::<Vec<_>>(),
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
                    self.log.push_all(polled.rows, i64::try_from(polled.dropped).unwrap_or(i64::MAX));
                    // Follows the newest only while the list is at its end: a list scrolled up stays where it was put.
                    if self.selected.is_none() && !self.log.is_paused() && self.scroll.is_scrolled_to_end() != Some(false) {
                        self.follow = true;
                    }
                    cx.notify();
                }
                self.poll(None, cx);
            }
            Err(error) => {
                if matches!(error, ReadError::Denied(_)) && self.drop_refused(&error.to_string()) {
                    // The session is as it was: the other subscriptions go on.
                    self.poll(None, cx);
                } else {
                    // The failed request took the session with it.
                    if !matches!(error, ReadError::Denied(_)) {
                        self.log.new_session();
                        self.hold_queue_groups();
                    }
                    self.error = Some(error.to_string());
                }
                cx.notify();
            }
        }
    }

    /// The server refused a subscription (its message names the subject between backticks): it leaves the list, with the message,
    /// so that nothing asks for it again. `false` when the message names none of them.
    fn drop_refused(&mut self, message: &str) -> bool {
        let Some(subject) = message.rsplit('`').nth(1) else { return false };
        let (refused, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut self.subscriptions).into_iter().partition(|subscription| subscription.subject == subject);
        self.subscriptions = kept;
        if refused.is_empty() {
            return false;
        }
        self.held.retain(|held| held.subject != subject);
        // The driver ended the one it was told of; another group on the same subject is ended with it.
        self.unsubscribe.extend(refused.iter().map(Subscription_::key));
        self.refused = Some(message.to_owned());
        true
    }

    fn retry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.error = None;
        self.rejoin(window, cx);
        self.poll(None, cx);
        cx.notify();
    }

    pub(in crate::app) fn connection_released(&mut self, cx: &mut Context<Self>) {
        self.disconnected = true;
        release(&mut self.session);
        self.released += 1;
        self.polling = false;
        self.log.new_session();
        self.hold_queue_groups();
        self.error = Some(t!("nats.connection_closed").into_owned());
        cx.notify();
    }

    /// Reads again. The queue groups to ask the connection's rules about are the app's to join (see `nats_queue_subscribe`).
    pub(in crate::app) fn connection_reopened(&mut self, source: Result<Source, String>, cx: &mut Context<Self>) -> Vec<Subscription_> {
        if !std::mem::take(&mut self.disconnected) {
            return Vec::new();
        }
        self.error = None;
        self.poll(Some(source), cx);
        cx.notify();
        self.held.clone()
    }

    fn select(&mut self, seq: i64, cx: &mut Context<Self>) {
        let shown = self.selected.as_ref().is_some_and(|selected| selected.seq == seq);
        self.selected = if shown { None } else { self.log.by_seq(seq).map(Selected::of) };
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
    pub(in crate::app) fn select_for_sweep(&mut self, seq: i64, cx: &mut Context<Self>) {
        self.select(seq, cx);
    }

    #[cfg(test)]
    pub(in crate::app) fn snapshot(&self) -> SubscribeSnapshot {
        SubscribeSnapshot {
            subscriptions: self.subscriptions.iter().map(Subscription_::label).collect(),
            shown: (0..self.log.rows()).filter_map(|index| self.log.row(index)).map(|row| (row.seq, row.subject.clone(), row.preview.clone())).collect(),
            held_back: self.log.held_back(),
            dropped: self.log.dropped(),
            paused: self.log.is_paused(),
            error: self.error.clone(),
            held: self.log.len(),
            selected_data: self.selected.as_ref().map(|selected| selected.body.to_string()),
        }
    }
}

#[cfg(test)]
#[derive(Debug, Clone)]
pub(in crate::app) struct SubscribeSnapshot {
    pub(in crate::app) subscriptions: Vec<String>,
    pub(in crate::app) shown: Vec<(i64, String, String)>,
    pub(in crate::app) held_back: usize,
    pub(in crate::app) dropped: u64,
    pub(in crate::app) paused: bool,
    pub(in crate::app) error: Option<String>,
    pub(in crate::app) held: usize,
    pub(in crate::app) selected_data: Option<String>,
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
        let selected = self.selected.as_ref().is_some_and(|selected| selected.seq == seq);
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
        let held = self.held.contains(subscription);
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
            .child(div().truncate().when(held, |this| this.text_color(theme::text_faint())).child(subscription.label()))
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
        let rows = self.log.rows();
        if std::mem::take(&mut self.follow) && rows > 0 {
            self.scroll.scroll_to_item(rows - 1, gpui::ScrollStrategy::Bottom);
        }
        let paused = self.log.is_paused();
        let held_back = self.log.held_back();
        let dropped = self.log.dropped();
        let chips: Vec<AnyElement> = self.subscriptions.iter().enumerate().map(|(index, subscription)| self.chip(index, subscription, cx).into_any_element()).collect();
        let subtitle = t!("nats.subscribe_subtitle", subscriptions = self.subscriptions.len(), messages = self.log.len()).into_owned();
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
        let detail = self.selected.as_ref().map(|selected| {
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
                .child(div().text_size(px(13.0)).truncate().child(selected.subject.clone()))
                .child(div().text_size(px(11.5)).text_color(theme::text_muted()).child(selected.heading.clone()))
                .children(selected.reply.clone().map(|reply| div().text_size(px(11.5)).child(reply)))
                .children(selected.headers.clone().map(|headers| div().text_size(px(11.5)).child(headers)))
                .children(selected.truncated.then(|| div().text_size(px(11.5)).text_color(theme::warning()).child(t!("nats.payload_cut"))))
                .child(div().id("nats-sub-detail-body").debug_selector(|| "nats-sub-detail-body".into()).flex_1().min_h_0().overflow_y_scroll().text_size(px(12.0)).child(selected.body.clone()))
                .child(
                    Button::new(("nats-sub-copy", tab_id))
                        .debug_selector(|| "nats-sub-copy".into())
                        .label(t!("nats.copy_value"))
                        .compact()
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(selected) = &this.selected {
                                cx.write_to_clipboard(gpui::ClipboardItem::new_string(selected.body.to_string()));
                            }
                        })),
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
                                    .child(Button::new(("nats-sub-retry", tab_id)).debug_selector(|| "nats-sub-retry".into()).label(t!("nats.retry")).compact().on_click(cx.listener(|this, _, window, cx| this.retry(window, cx))))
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

    fn row(seq: i64, subject: &str, data: &str) -> Row {
        Row { seq, time: "2024-01-01 00:00:00.000".into(), subject: subject.into(), pattern: "a.*".into(), reply: None, headers: None, format: "text".into(), data: data.into(), truncated: false, preview: preview_of(data) }
    }

    #[test]
    fn the_log_is_bounded_in_bytes_as_well_as_rows() {
        let mut log = new_log();
        let data = "x".repeat(64 * 1024);
        log.push_all((1..=1000).map(|n| row(n, "a.b", &data)).collect(), 0);
        assert!(log.len() * data.len() <= MAX_BYTES && log.len() > 400, "{}", log.len());
        assert_eq!(log.dropped(), 1000 - log.len() as u64);
        let mut log = new_log();
        log.push_all((1..=MAX_ROWS as i64 + 10).map(|n| row(n, "a.b", "x")).collect(), 0);
        assert_eq!(log.len(), MAX_ROWS);
    }

    #[test]
    fn the_filter_looks_in_the_subject_the_pattern_and_the_data() {
        let mut log = new_log();
        log.push_all(vec![row(1, "orders.new", "x"), row(2, "users.new", "y"), row(3, "users.old", "has Orders inside")], 0);
        log.set_filter("ORDERS");
        assert_eq!(log.rows(), 2);
        log.set_filter("a.*");
        assert_eq!(log.rows(), 3);
    }

    #[test]
    fn a_preview_is_one_short_line() {
        assert_eq!(preview_of("a\nb\tc"), "a b c");
        assert_eq!(preview_of(&"x".repeat(300)).chars().count(), 201);
    }
}
