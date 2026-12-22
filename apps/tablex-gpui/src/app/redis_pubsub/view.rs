//! The Pub/Sub tab: its entity, what its controls do, and how it looks.
//!
//! **Costs.** The tab polls its session in a loop (see `redis_session`): one request at a time, parked on a worker thread while the driver
//! waits for a message, so an idle tab costs a wake-up every half second and no repaint. A poll's messages are made ready to draw on the
//! worker (their one-line previews), pushed into the bounded [`MessageLog`] in one step, and the tab repaints once for them, however many.
//! The list is a `uniform_list`: only the rows in view are built, a row has no entity or timer of its own, and the log's filter keeps its
//! matches as messages arrive, so a repaint never scans the log.
//!
//! Publishing goes through a second session of its own, so a publish never waits for a poll.

use std::ops::Range;
use std::sync::Arc;

use engine_driver_api::Capability;
use gpui::{ClipboardItem, Entity, SharedString, Subscription, UniformListScrollHandle, WeakEntity};
use gpui_component::dialog::DialogFooter;
use gpui_component::input::{Input, InputEvent, InputState, Textarea, TextareaState};

use super::super::redis_session::{release, with_session, PanelDriver, PanelGate, PollReply, PollRequest, PubMessage, SessionSource, Slot, PANEL_DRIVER_VERSION};
use super::super::*;
use super::log::{MessageLog, MAX_MESSAGES};
use crate::sql_account::catalog::ReadError;

const ROW_HEIGHT: f32 = 24.0;
const LEFT_WIDTH: f32 = 250.0;
const TIME_WIDTH: f32 = 96.0;
const CHANNEL_WIDTH: f32 = 170.0;
const PATTERN_WIDTH: f32 = 120.0;

/// `1700000000123` as `22:13:20.123` in the local time zone.
fn local_time(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map(|time| time.with_timezone(&chrono::Local).format("%H:%M:%S%.3f").to_string()).unwrap_or_default()
}

/// A payload as the detail pane shows it: a JSON object or array pretty-printed, other text as it is, bytes that are not text escaped
/// like a grid cell.
fn detail_text(payload: &[u8]) -> String {
    match std::str::from_utf8(payload) {
        Ok(text) => crate::value_view::json_pretty(text).unwrap_or_else(|| text.to_owned()),
        Err(_) => crate::redis::display_key(payload),
    }
}

/// `10000` as `10 000`.
fn grouped(number: usize) -> String {
    let digits = number.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            grouped.push(' ');
        }
        grouped.push(digit);
    }
    grouped
}

/// A publish waiting for the user's answer in the dialog.
#[derive(Clone)]
struct PendingPublish {
    /// The sessions let go of when it was asked: a later count means the connection went meanwhile.
    released: u64,
    channel: String,
    message: String,
    subject: String,
    acked: bool,
}

pub(in crate::app) struct PubSubView {
    root: WeakEntity<AppRoot>,
    tab_id: u64,
    connection: String,
    channel_input: Entity<InputState>,
    pattern_input: Entity<InputState>,
    filter_input: Entity<InputState>,
    publish_channel: Entity<InputState>,
    publish_message: Entity<TextareaState>,
    /// What the tab is subscribed to (or wants to be, once the next poll applies it).
    channels: Vec<String>,
    patterns: Vec<String>,
    /// Unsubscribes the next poll sends once.
    unsubscribe: Vec<String>,
    punsubscribe: Vec<String>,
    log: MessageLog,
    /// The selected message's `seq`.
    selected: Option<i64>,
    scroll: UniformListScrollHandle,
    /// The session the poll loop reads through, and the one a publish goes through.
    poll_slot: Slot,
    command_slot: Slot,
    /// Counts the times the sessions were let go of: the answer of a request made on one is not applied.
    released: u64,
    polling: bool,
    /// Why the last poll failed: the loop stops until Retry.
    error: Option<String>,
    /// The connection was closed under the tab.
    disconnected: bool,
    driver: PanelDriver,
    publishing: bool,
    /// What the last publish did, and whether it failed.
    publish_notice: Option<(String, bool)>,
    pending: Option<PendingPublish>,
    /// The settings a publish asks of the connection, kept until they change (the render asks every frame).
    gate: Option<PanelGate>,
    /// The list scrolls to its newest message at the next frame.
    follow: bool,
    _subscriptions: Vec<Subscription>,
}

impl PubSubView {
    pub(super) fn new(root: WeakEntity<AppRoot>, tab_id: u64, connection: String, driver: PanelDriver, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let channel_input = cx.new(|cx| InputState::new(window, cx).placeholder(t!("redis.channel_placeholder")));
        let pattern_input = cx.new(|cx| InputState::new(window, cx).placeholder(t!("redis.pattern_placeholder")));
        let filter_input = cx.new(|cx| InputState::new(window, cx).placeholder(t!("redis.filter_placeholder")));
        let publish_channel = cx.new(|cx| InputState::new(window, cx).placeholder(t!("redis.channel_placeholder")));
        let publish_message = cx.new(|cx| TextareaState::new(window, cx).auto_grow(1, 4).soft_wrap(true).placeholder(t!("redis.message_placeholder")));
        let subscriptions = vec![
            cx.subscribe_in(&channel_input, window, |this: &mut Self, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.subscribe(false, window, cx);
                }
            }),
            cx.subscribe_in(&pattern_input, window, |this: &mut Self, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.subscribe(true, window, cx);
                }
            }),
            cx.subscribe(&filter_input, |this: &mut Self, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let text = input.read(cx).value().to_string();
                    this.log.set_filter(&text);
                    cx.notify();
                }
            }),
            cx.subscribe_in(&publish_message, window, |this: &mut Self, _, event: &InputEvent, window, cx| {
                // Cmd+Enter arrives as the secondary enter binding.
                if matches!(event, InputEvent::PressEnter { secondary: true, .. }) {
                    this.publish(window, cx);
                }
            }),
        ];
        Self {
            root,
            tab_id,
            connection,
            channel_input,
            pattern_input,
            filter_input,
            publish_channel,
            publish_message,
            channels: Vec::new(),
            patterns: Vec::new(),
            unsubscribe: Vec::new(),
            punsubscribe: Vec::new(),
            log: MessageLog::default(),
            selected: None,
            scroll: UniformListScrollHandle::new(),
            poll_slot: Slot::default(),
            command_slot: Slot::default(),
            released: 0,
            polling: false,
            error: None,
            disconnected: false,
            driver,
            publishing: false,
            publish_notice: None,
            pending: None,
            gate: None,
            follow: true,
            _subscriptions: subscriptions,
        }
    }

    /// Where a session comes from, asked of the app (not while the app is being updated: a reopen is handed its source instead).
    fn source(&self, capability: Capability, cx: &gpui::App) -> Result<SessionSource, String> {
        self.root.read_with(cx, |root, _| root.redis_panel_source(&self.connection, capability)).unwrap_or_else(|_| Err(t!("redis.window_closing").into_owned()))
    }

    // ---- subscribing -----------------------------------------------------------------------------------------

    fn can_subscribe(&self) -> bool {
        self.driver == PanelDriver::Ready && !self.disconnected
    }

    /// Why Subscribe is off, for its tooltip.
    fn subscribe_block(&self) -> Option<String> {
        if self.driver == PanelDriver::TooOld {
            Some(t!("redis.needs_driver", version = PANEL_DRIVER_VERSION).into_owned())
        } else if self.disconnected {
            Some(t!("redis.connection_closed").into_owned())
        } else {
            None
        }
    }

    /// Whether the loop has anything to ask the server: a subscription, or an unsubscribe not sent yet.
    fn wants_polling(&self) -> bool {
        self.can_subscribe() && self.error.is_none() && (!self.channels.is_empty() || !self.patterns.is_empty() || !self.unsubscribe.is_empty() || !self.punsubscribe.is_empty())
    }

    /// Subscribe / Subscribe Pattern: adds what the input holds. The next poll applies it (within half a second).
    fn subscribe(&mut self, pattern: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_subscribe() {
            return;
        }
        let input = if pattern { self.pattern_input.clone() } else { self.channel_input.clone() };
        let name = input.read(cx).value().trim().to_owned();
        if name.is_empty() {
            return;
        }
        let list = if pattern { &mut self.patterns } else { &mut self.channels };
        if !list.contains(&name) {
            list.push(name);
        }
        input.update(cx, |input, cx| input.set_value("", window, cx));
        self.error = None;
        self.poll(None, cx);
        cx.notify();
    }

    /// The × of a subscription.
    fn unsubscribe_from(&mut self, name: &str, pattern: bool, cx: &mut Context<Self>) {
        let (list, queue) = if pattern { (&mut self.patterns, &mut self.punsubscribe) } else { (&mut self.channels, &mut self.unsubscribe) };
        let Some(at) = list.iter().position(|subscribed| subscribed == name) else { return };
        list.remove(at);
        queue.push(name.to_owned());
        self.poll(None, cx);
        cx.notify();
    }

    // ---- polling ---------------------------------------------------------------------------------------------

    /// Starts the poll loop if it has something to do and is not running. `source` is handed over by the app when it cannot be asked.
    fn poll(&mut self, source: Option<Result<SessionSource, String>>, cx: &mut Context<Self>) {
        if self.polling || !self.wants_polling() {
            return;
        }
        self.polling = true;
        let source = source.unwrap_or_else(|| self.source(Capability::QueryRedisPubsub, cx));
        let request = PollRequest { subscribe: self.channels.clone(), psubscribe: self.patterns.clone(), unsubscribe: std::mem::take(&mut self.unsubscribe), punsubscribe: std::mem::take(&mut self.punsubscribe) };
        let slot = Arc::clone(&self.poll_slot);
        let released = self.released;
        cx.spawn(async move |this, cx| {
            let work = cx.background_executor().spawn(async move { smol::unblock(move || with_session(&slot, source, |session| session.pubsub_poll(&request))).await });
            let result = work.await;
            let _ = this.update(cx, |this, cx| this.polled(released, result, cx));
        })
        .detach();
    }

    fn polled(&mut self, released: u64, result: Result<PollReply, ReadError>, cx: &mut Context<Self>) {
        if released != self.released {
            return;
        }
        self.polling = false;
        match result {
            Ok(reply) => {
                self.error = None;
                if !reply.messages.is_empty() {
                    self.log.push_all(reply.messages, reply.dropped);
                    self.follow_newest(cx);
                    // One repaint for the whole poll.
                    cx.notify();
                }
                self.poll(None, cx);
            }
            Err(error) => {
                // The failed request took the session with it.
                self.log.new_session();
                self.error = Some(error.to_string());
                cx.notify();
            }
        }
    }

    /// The Retry button: the subscriptions go to a new session in full.
    fn retry(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        self.poll(None, cx);
        cx.notify();
    }

    /// Scrolls to the newest message while nothing is selected and the list is not paused.
    fn follow_newest(&mut self, cx: &mut Context<Self>) {
        if self.selected.is_some() || self.log.is_paused() {
            return;
        }
        self.follow = true;
        cx.notify();
    }

    /// The connection closed: the tab lets go of its sessions (which ends its subscriptions) and says so. What it shows stays.
    pub(in crate::app) fn connection_released(&mut self, cx: &mut Context<Self>) {
        self.disconnected = true;
        release(&mut self.poll_slot);
        release(&mut self.command_slot);
        self.released += 1;
        self.polling = false;
        self.publishing = false;
        self.log.new_session();
        self.error = Some(t!("redis.connection_closed").into_owned());
        cx.notify();
    }

    /// The connection is open again: the subscriptions go to a new session.
    pub(in crate::app) fn connection_reopened(&mut self, source: Result<SessionSource, String>, driver: PanelDriver, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.disconnected) {
            return;
        }
        self.driver = driver;
        self.error = None;
        self.poll(Some(source), cx);
        cx.notify();
    }

    // ---- the list --------------------------------------------------------------------------------------------

    fn select(&mut self, seq: i64, cx: &mut Context<Self>) {
        self.selected = if self.selected == Some(seq) { None } else { Some(seq) };
        cx.notify();
    }

    fn toggle_pause(&mut self, cx: &mut Context<Self>) {
        if self.log.is_paused() {
            self.log.resume();
            self.follow_newest(cx);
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

    fn selected_message(&self) -> Option<&PubMessage> {
        self.selected.and_then(|seq| self.log.by_seq(seq))
    }

    // ---- publishing ------------------------------------------------------------------------------------------

    fn note_publish(&mut self, text: String, failed: bool, cx: &mut Context<Self>) {
        self.publish_notice = Some((text, failed));
        cx.notify();
    }

    /// The Publish button and secondary-enter: asks on a connection that wants it, refuses on a read-only one.
    fn publish(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let channel = self.publish_channel.read(cx).value().trim().to_owned();
        let message = self.publish_message.read(cx).value().to_string();
        let gate = self.root.read_with(cx, |root, _| root.redis_panel_gate(&self.connection, tstatic!("redis.publishing_is"))).ok();
        let Some(gate) = gate else { return };
        let refusal = if let Some(message) = gate.read_only.clone() {
            Some(message)
        } else if self.disconnected {
            Some(t!("redis.connection_closed").into_owned())
        } else if self.publishing {
            Some(t!("redis.an_action_is_running").into_owned())
        } else if channel.is_empty() {
            Some(t!("redis.publish_needs_a_channel").into_owned())
        } else {
            None
        };
        if let Some(refusal) = refusal {
            return self.note_publish(refusal, true, cx);
        }
        if !gate.needs_ack {
            return self.run_publish(channel, message, cx);
        }
        self.pending = Some(PendingPublish { released: self.released, channel, message, subject: gate.subject, acked: false });
        let view = cx.entity();
        window.open_dialog(cx, move |dialog, _, cx| {
            let Some(pending) = view.read(cx).pending.clone() else { return dialog };
            let (ack_view, run_view, close_view, cancel_view) = (view.clone(), view.clone(), view.clone(), view.clone());
            let body = div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(div().debug_selector(|| "redis-pubsub-confirm-summary".into()).text_size(px(12.5)).child(t!("redis.publish_to", channel = pending.channel, subject = pending.subject).into_owned()))
                .child(
                    div()
                        .debug_selector(|| "redis-pubsub-confirm-message".into())
                        .px(px(8.0))
                        .py(px(6.0))
                        .rounded(px(4.0))
                        .border_1()
                        .border_color(theme::border())
                        .bg(theme::chrome())
                        .max_h(px(120.0))
                        .overflow_hidden()
                        .text_size(px(12.0))
                        .child(super::super::redis_session::preview_of(pending.message.as_bytes())),
                )
                .child(
                    div().debug_selector(|| "redis-pubsub-confirm-ack".into()).child(
                        Checkbox::new("redis-pubsub-confirm-ack-box")
                            .checked(pending.acked)
                            .label(t!("redis.run_it_on", subject = pending.subject).into_owned())
                            .on_click(move |checked: &bool, _, cx| {
                                let checked = *checked;
                                ack_view.update(cx, |this, cx| {
                                    if let Some(pending) = this.pending.as_mut() {
                                        pending.acked = checked;
                                    }
                                    cx.notify();
                                });
                            }),
                    ),
                );
            dialog
                .w(px(520.0))
                .title(t!("redis.publish_q"))
                .child(body)
                .on_close(move |_, _, cx| {
                    close_view.update(cx, |this, _| this.pending = None);
                })
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("redis-pubsub-confirm-cancel")
                                .label(t!("process_list.cancel"))
                                .compact()
                                .ghost()
                                .debug_selector(|| "redis-pubsub-confirm-cancel".into())
                                .on_click(move |_, window, cx| {
                                    // `close_dialog` does not call `on_close`: the question is answered here.
                                    cancel_view.update(cx, |this, _| this.pending = None);
                                    window.close_dialog(cx);
                                }),
                        )
                        .child(
                            Button::new("redis-pubsub-confirm-run")
                                .label(t!("redis.publish"))
                                .compact()
                                .primary()
                                .disabled(!pending.acked)
                                .debug_selector(|| "redis-pubsub-confirm-run".into())
                                .on_click(move |_, window, cx| {
                                    run_view.update(cx, |this, cx| this.run_confirmed(cx));
                                    window.close_dialog(cx);
                                }),
                        ),
                )
        });
        cx.notify();
    }

    /// The dialog's button: publishes what the dialog showed, once the connection's gate still lets it.
    fn run_confirmed(&mut self, cx: &mut Context<Self>) {
        let Some(pending) = self.pending.take() else { return };
        // The connection may have become read-only while the dialog was open.
        let gate = self.root.read_with(cx, |root, _| root.redis_panel_gate(&self.connection, tstatic!("redis.publishing_is"))).ok();
        let blocked = match gate {
            _ if self.disconnected || pending.released != self.released => Some(t!("redis.connection_closed").into_owned()),
            None => Some(t!("redis.window_closing").into_owned()),
            Some(gate) if gate.read_only.is_some() => gate.read_only,
            Some(gate) if gate.needs_ack && !pending.acked => Some(t!("redis.confirm_the_connection_first").into_owned()),
            Some(_) => None,
        };
        match blocked {
            Some(message) => self.note_publish(message, true, cx),
            None => self.run_publish(pending.channel, pending.message, cx),
        }
    }

    fn run_publish(&mut self, channel: String, message: String, cx: &mut Context<Self>) {
        self.publishing = true;
        self.publish_notice = None;
        cx.notify();
        let (slot, source, released) = (Arc::clone(&self.command_slot), self.source(Capability::QueryRedisCommand, cx), self.released);
        cx.spawn(async move |this, cx| {
            let work = cx.background_executor().spawn(async move { smol::unblock(move || with_session(&slot, source, |session| session.publish(&channel, &message))).await });
            let result = work.await;
            let _ = this.update(cx, |this, cx| this.published(released, result, cx));
        })
        .detach();
    }

    fn published(&mut self, released: u64, result: Result<i64, ReadError>, cx: &mut Context<Self>) {
        if released != self.released {
            return;
        }
        self.publishing = false;
        match result {
            Ok(receivers) => self.note_publish(t!("redis.published", n = receivers).into_owned(), false, cx),
            Err(error) => self.note_publish(t!("redis.publish_failed", error = error).into_owned(), true, cx),
        }
    }

    /// Reads the gate again when what it comes from changed (settings, the connection's profile).
    fn keep_gate_current(&mut self, cx: &gpui::App) {
        let connection = &self.connection;
        let gate = self.root.read_with(cx, |root, _| match &self.gate {
            Some(gate) if root.redis_panel_gate_current(gate) => None,
            _ => Some(root.redis_panel_gate(connection, tstatic!("redis.publishing_is"))),
        });
        if let Ok(Some(gate)) = gate {
            self.gate = Some(gate);
        }
    }

    #[cfg(test)]
    pub(in crate::app) fn snapshot(&self, _: &gpui::App) -> Snapshot {
        Snapshot {
            channels: self.channels.clone(),
            patterns: self.patterns.clone(),
            rows: (0..self.log.rows()).filter_map(|row| self.log.row(row)).map(|message| (message.seq, message.channel.clone(), message.pattern.clone(), message.preview.clone())).collect(),
            held_back: self.log.held_back(),
            dropped: self.log.dropped(),
            paused: self.log.is_paused(),
            selected: self.selected,
            polling: self.polling,
            error: self.error.clone(),
            publish_notice: self.publish_notice.clone(),
            needs_driver: self.driver == PanelDriver::TooOld,
            held: self.log.len(),
        }
    }

    // ---- drawing ---------------------------------------------------------------------------------------------

    fn chip(&self, name: &str, pattern: bool, index: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let kind = if pattern { "pattern" } else { "channel" };
        let owned = name.to_owned();
        div()
            .debug_selector(move || format!("redis-pubsub-chip-{kind}-{index}"))
            .h(px(24.0))
            .max_w_full()
            .px(px(8.0))
            .flex()
            .items_center()
            .gap(px(4.0))
            .rounded(px(4.0))
            .border_1()
            .border_color(theme::border())
            .bg(theme::surface())
            .text_size(px(12.0))
            .child(div().min_w_0().truncate().child(name.to_owned()))
            .child(
                Button::new((if pattern { "redis-pubsub-unsub-pattern" } else { "redis-pubsub-unsub-channel" }, index))
                    .debug_selector(move || format!("redis-pubsub-unsub-{kind}-{index}"))
                    .icon(Icon::empty().path("icons/close.svg").size(px(10.0)))
                    .tooltip(t!("redis.unsubscribe"))
                    .xsmall()
                    .ghost()
                    .on_click(cx.listener(move |this, _, _, cx| this.unsubscribe_from(&owned, pattern, cx))),
            )
    }

    fn message_row(&self, row: usize, message: &PubMessage, cx: &mut Context<Self>) -> impl IntoElement {
        let seq = message.seq;
        let selected = self.selected == Some(seq);
        div()
            .id(("redis-pubsub-row", row))
            .debug_selector(move || format!("redis-pubsub-row-{row}"))
            .h(px(ROW_HEIGHT))
            .w_full()
            .px(px(12.0))
            .flex()
            .items_center()
            .gap(px(8.0))
            .border_b_1()
            .border_color(theme::divider())
            .cursor_pointer()
            .text_size(px(12.0))
            .bg(if selected { theme::selected() } else { theme::background() })
            .hover(|style| style.bg(theme::hover()))
            .on_click(cx.listener(move |this, _, _, cx| this.select(seq, cx)))
            .child(div().w(px(TIME_WIDTH)).flex_shrink_0().text_color(theme::text_muted()).child(local_time(message.received_ms)))
            .child(div().w(px(CHANNEL_WIDTH)).flex_shrink_0().truncate().child(message.channel.clone()))
            .child(div().w(px(PATTERN_WIDTH)).flex_shrink_0().truncate().text_color(theme::text_muted()).child(message.pattern.clone().unwrap_or_default()))
            .child(div().flex_1().min_w_0().truncate().child(message.preview.clone()))
    }
}

/// What the tests read of a tab.
#[cfg(test)]
#[derive(Debug, Clone)]
pub(in crate::app) struct Snapshot {
    pub(in crate::app) channels: Vec<String>,
    pub(in crate::app) patterns: Vec<String>,
    /// `(seq, channel, pattern, preview)` of each row the list shows.
    pub(in crate::app) rows: Vec<(i64, String, Option<String>, String)>,
    pub(in crate::app) held_back: usize,
    pub(in crate::app) dropped: u64,
    pub(in crate::app) paused: bool,
    pub(in crate::app) selected: Option<i64>,
    pub(in crate::app) polling: bool,
    pub(in crate::app) error: Option<String>,
    pub(in crate::app) publish_notice: Option<(String, bool)>,
    pub(in crate::app) needs_driver: bool,
    /// Messages the log holds, shown or not.
    pub(in crate::app) held: usize,
}

impl Drop for PubSubView {
    /// Closing the tab ends its sessions (off the UI thread), which ends its subscriptions on the server, and its loop with it.
    fn drop(&mut self) {
        release(&mut self.poll_slot);
        release(&mut self.command_slot);
    }
}

impl Render for PubSubView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let _ = window;
        let tab_id = self.tab_id;
        self.keep_gate_current(cx);
        let read_only = self.gate.as_ref().and_then(|gate| gate.read_only.clone());
        let rows = self.log.rows();
        let too_old = self.driver == PanelDriver::TooOld;
        let subscribed = !self.channels.is_empty() || !self.patterns.is_empty();
        if std::mem::take(&mut self.follow) && rows > 0 {
            self.scroll.scroll_to_item(rows - 1, gpui::ScrollStrategy::Bottom);
        }
        let paused = self.log.is_paused();
        let held_back = self.log.held_back();
        let dropped = self.log.dropped();
        let channels: Vec<_> = self.channels.iter().enumerate().map(|(index, name)| self.chip(name, false, index, cx).into_any_element()).collect();
        let patterns: Vec<_> = self.patterns.iter().enumerate().map(|(index, name)| self.chip(name, true, index, cx).into_any_element()).collect();
        let subtitle = if too_old {
            t!("redis.needs_driver", version = PANEL_DRIVER_VERSION).into_owned()
        } else {
            t!("redis.pubsub_subtitle", channels = self.channels.len(), patterns = self.patterns.len(), messages = self.log.len()).into_owned()
        };
        let error = self.error.clone();
        let publish_notice = self.publish_notice.clone();
        let selected = self.selected_message().cloned();
        let empty_text = if subscribed { t!("redis.waiting") } else { t!("redis.no_subscriptions") };
        let list = if rows == 0 {
            div().flex_1().flex().items_center().justify_center().debug_selector(|| "redis-pubsub-empty".into()).text_size(px(12.0)).text_color(theme::text_muted()).child(empty_text).into_any_element()
        } else {
            div()
                .debug_selector(|| "redis-pubsub-list".into())
                .relative()
                .flex_1()
                .min_h_0()
                .child(
                    uniform_list(
                        ("redis-pubsub-rows", tab_id),
                        rows,
                        cx.processor(move |this, range: Range<usize>, _window, cx| {
                            range
                                .filter_map(|row| {
                                    let message = this.log.row(row)?;
                                    Some(this.message_row(row, message, cx))
                                })
                                .collect::<Vec<_>>()
                        }),
                    )
                    .size_full()
                    .track_scroll(&self.scroll),
                )
                .child(Scrollbar::vertical(&self.scroll))
                .into_any_element()
        };
        let publish_disabled = self.publishing || read_only.is_some();
        div()
            .id(("redis-pubsub-view", tab_id))
            .debug_selector(|| "redis-pubsub-view".into())
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme::background())
            .text_size(px(12.0))
            .text_color(theme::text())
            .child(
                div()
                    .h(px(48.0))
                    .flex_shrink_0()
                    .px(px(12.0))
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .bg(theme::chrome())
                    .border_b_1()
                    .border_color(theme::border())
                    .child(Icon::empty().path("icons/arrow-left-right.svg").size(px(16.0)).text_color(theme::accent()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(div().debug_selector(|| "redis-pubsub-title".into()).truncate().text_size(px(13.0)).child(t!("redis.pubsub")))
                            .child(div().debug_selector(|| "redis-pubsub-subtitle".into()).truncate().text_size(px(11.0)).text_color(theme::text_muted()).child(subtitle)),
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
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(4.0))
                                    .child(div().debug_selector(|| "redis-pubsub-channel-input".into()).child(Input::new(&self.channel_input).small().disabled(!self.can_subscribe())))
                                    .child(
                                        Button::new(("redis-pubsub-subscribe", tab_id))
                                            .debug_selector(|| "redis-pubsub-subscribe".into())
                                            .label(t!("redis.subscribe"))
                                            .compact()
                                            .when_some(self.subscribe_block(), |button, reason| button.tooltip(reason))
                                            .disabled(!self.can_subscribe())
                                            .on_click(cx.listener(|this, _, window, cx| this.subscribe(false, window, cx))),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(4.0))
                                    .child(div().debug_selector(|| "redis-pubsub-pattern-input".into()).child(Input::new(&self.pattern_input).small().disabled(!self.can_subscribe())))
                                    .child(
                                        Button::new(("redis-pubsub-psubscribe", tab_id))
                                            .debug_selector(|| "redis-pubsub-psubscribe".into())
                                            .label(t!("redis.psubscribe"))
                                            .compact()
                                            .when_some(self.subscribe_block(), |button, reason| button.tooltip(reason))
                                            .disabled(!self.can_subscribe())
                                            .on_click(cx.listener(|this, _, window, cx| this.subscribe(true, window, cx))),
                                    ),
                            )
                            .child(div().debug_selector(|| "redis-pubsub-chips".into()).flex().flex_col().items_start().gap(px(4.0)).children(channels).children(patterns))
                            .when(too_old, |this| {
                                this.child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(6.0))
                                        .child(div().debug_selector(|| "redis-pubsub-needs-driver".into()).text_size(px(11.5)).text_color(theme::text_muted()).child(t!("redis.needs_driver", version = PANEL_DRIVER_VERSION)))
                                        .child(
                                            Button::new(("redis-pubsub-open-drivers", tab_id))
                                                .debug_selector(|| "redis-pubsub-open-drivers".into())
                                                .label(t!("redis.open_driver_manager"))
                                                .compact()
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    let _ = this.root.update(cx, |root, cx| root.open_driver_manager(cx));
                                                })),
                                        ),
                                )
                            }),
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
                                    .gap(px(10.0))
                                    .border_b_1()
                                    .border_color(theme::border())
                                    .child(
                                        Button::new(("redis-pubsub-pause", tab_id))
                                            .debug_selector(|| "redis-pubsub-pause".into())
                                            .label(if paused { t!("redis.resume") } else { t!("redis.pause") })
                                            .compact()
                                            .on_click(cx.listener(|this, _, _, cx| this.toggle_pause(cx))),
                                    )
                                    .child(
                                        Button::new(("redis-pubsub-clear", tab_id))
                                            .debug_selector(|| "redis-pubsub-clear".into())
                                            .label(t!("redis.clear"))
                                            .compact()
                                            .ghost()
                                            .on_click(cx.listener(|this, _, _, cx| this.clear(cx))),
                                    )
                                    .child(div().debug_selector(|| "redis-pubsub-filter".into()).flex_1().min_w_0().child(Input::new(&self.filter_input).small()))
                                    .child(
                                        div()
                                            .debug_selector(|| "redis-pubsub-count".into())
                                            .text_size(px(11.0))
                                            .text_color(theme::text_muted())
                                            .child(if held_back > 0 { t!("redis.held_back", n = held_back).into_owned() } else { t!("redis.messages_count", n = rows).into_owned() }),
                                    ),
                            )
                            .children(error.map(|text| {
                                div()
                                    .debug_selector(|| "redis-pubsub-error".into())
                                    .flex_shrink_0()
                                    .px(px(12.0))
                                    .py(px(6.0))
                                    .flex()
                                    .items_center()
                                    .gap(px(10.0))
                                    .border_b_1()
                                    .border_color(theme::border())
                                    .text_size(px(11.5))
                                    .text_color(theme::danger())
                                    .child(div().flex_1().min_w_0().child(text))
                                    .child(
                                        Button::new(("redis-pubsub-retry", tab_id))
                                            .debug_selector(|| "redis-pubsub-retry".into())
                                            .label(t!("redis.retry"))
                                            .compact()
                                            .on_click(cx.listener(|this, _, _, cx| this.retry(cx))),
                                    )
                            }))
                            .child(
                                div()
                                    .h(px(ROW_HEIGHT))
                                    .flex_shrink_0()
                                    .px(px(12.0))
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .border_b_1()
                                    .border_color(theme::border())
                                    .bg(theme::grid_header())
                                    .text_size(px(11.0))
                                    .text_color(theme::text_muted())
                                    .child(div().w(px(TIME_WIDTH)).flex_shrink_0().child(t!("redis.col_time")))
                                    .child(div().w(px(CHANNEL_WIDTH)).flex_shrink_0().child(t!("redis.channel")))
                                    .child(div().w(px(PATTERN_WIDTH)).flex_shrink_0().child(t!("redis.pattern")))
                                    .child(div().flex_1().child(t!("redis.payload"))),
                            )
                            .child(list)
                            .children((dropped > 0).then(|| {
                                div()
                                    .debug_selector(|| "redis-pubsub-dropped".into())
                                    .flex_shrink_0()
                                    .px(px(12.0))
                                    .py(px(4.0))
                                    .border_t_1()
                                    .border_color(theme::border())
                                    .text_size(px(11.0))
                                    .text_color(theme::warning())
                                    .child(t!("redis.dropped", n = dropped, cap = grouped(MAX_MESSAGES)))
                            }))
                            .children(selected.map(|message| {
                                let copied = detail_text(&message.payload);
                                let shown = copied.clone();
                                div()
                                    .debug_selector(|| "redis-pubsub-detail".into())
                                    .flex_shrink_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(4.0))
                                    .px(px(12.0))
                                    .py(px(8.0))
                                    .border_t_1()
                                    .border_color(theme::border())
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(10.0))
                                            .child(
                                                div().flex_1().min_w_0().truncate().text_size(px(11.0)).text_color(theme::text_muted()).child(if message.truncated {
                                                    t!("redis.detail_line_truncated", channel = message.channel, time = local_time(message.received_ms)).into_owned()
                                                } else {
                                                    t!("redis.detail_line", channel = message.channel, time = local_time(message.received_ms)).into_owned()
                                                }),
                                            )
                                            .child(
                                                Button::new(("redis-pubsub-copy", tab_id))
                                                    .debug_selector(|| "redis-pubsub-copy".into())
                                                    .label(t!("redis.copy"))
                                                    .compact()
                                                    .ghost()
                                                    .on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(copied.clone()))),
                                            ),
                                    )
                                    .child(div().id("redis-pubsub-payload").debug_selector(|| "redis-pubsub-payload".into()).max_h(px(160.0)).overflow_y_scroll().text_size(px(12.0)).child(SharedString::from(shown)))
                            }))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(6.0))
                                    .px(px(12.0))
                                    .py(px(8.0))
                                    .border_t_1()
                                    .border_color(theme::border())
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(8.0))
                                            .child(div().debug_selector(|| "redis-pubsub-publish-channel".into()).w(px(CHANNEL_WIDTH + 30.0)).child(Input::new(&self.publish_channel).small()))
                                            .child(div().debug_selector(|| "redis-pubsub-publish-message".into()).flex_1().min_w_0().child(Textarea::new(&self.publish_message).small()))
                                            .child(
                                                Button::new(("redis-pubsub-publish", tab_id))
                                                    .debug_selector(|| "redis-pubsub-publish".into())
                                                    .label(t!("redis.publish"))
                                                    .compact()
                                                    .primary()
                                                    .disabled(publish_disabled)
                                                    .when_some(read_only.clone(), |this, reason| this.tooltip(reason))
                                                    .on_click(cx.listener(|this, _, window, cx| this.publish(window, cx))),
                                            ),
                                    )
                                    .children(read_only.map(|reason| div().debug_selector(|| "redis-pubsub-read-only".into()).text_size(px(11.5)).text_color(theme::text_muted()).child(reason)))
                                    .children(publish_notice.map(|(text, failed)| {
                                        div()
                                            .debug_selector(|| "redis-pubsub-publish-result".into())
                                            .text_size(px(11.5))
                                            .text_color(if failed { theme::danger() } else { theme::text_muted() })
                                            .child(text)
                                    })),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod detail_tests {
    #[test]
    fn a_json_payload_is_laid_out_with_its_numbers_and_keys_as_sent() {
        let shown = super::detail_text(br#"{"b":1.50,"a":12345678901234567890123}"#);
        assert!(shown.contains("1.50") && shown.contains("12345678901234567890123"), "{shown}");
        assert!(shown.find("\"b\"") < shown.find("\"a\""), "{shown}");
    }
}
