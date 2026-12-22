//! The Slowlog tab: its entity, what its controls do, and how it looks.
//!
//! The log is read on the tab's session (see `redis_session`), off the UI thread, and drawn by a `gpui-component` `DataTable`, which
//! builds only the rows in view; a row is cells of text, with no entity, listener or timer of its own. The only clock is the tab's auto
//! refresh: one task, at the interval chosen, that stops when the tab is not shown (it starts again, with a read, when the tab is) and
//! goes with the tab.
//!
//! Reset Slowlog never runs from its button. The button asks; the dialog says how many entries go, names the connection, and (on a
//! Production connection or one that confirms executions) wants the connection's explicit confirmation. A read-only connection cannot
//! reset at all; the gate is read again when the dialog's button is pressed.

use std::sync::Arc;

use engine_driver_api::Capability;
use gpui::{ClipboardItem, Entity, SharedString, Subscription, Task, WeakEntity};
use gpui_component::dialog::DialogFooter;
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::table::{Column, ColumnSort, DataTable, TableDelegate, TableEvent, TableState};
use gpui_component::IndexPath;

use super::super::redis_session::{release, with_session, PanelDriver, PanelGate, SessionSource, Slot, SlowlogEntry, SlowlogSummary, PANEL_DRIVER_VERSION};
use super::super::stuck::{retry_button, watchdog, READ_TIMEOUT};
use super::super::*;
use crate::sql_account::catalog::ReadError;

/// The auto refresh choices: label and seconds (the Process List's).
const INTERVALS: [(&str, Option<u64>); 4] = [("Off", None), ("2 s", Some(2)), ("5 s", Some(5)), ("10 s", Some(10))];
/// How many entries a read asks for.
const COUNTS: [u64; 3] = [128, 512, 1024];
/// The Duration column, the one that sorts.
const DURATION_COLUMN: usize = 2;
/// The text a Reset Slowlog dialog shows as the command it sends.
const RESET_COMMAND: &str = "SLOWLOG RESET";

/// The text of an auto-refresh choice in the interface language.
fn interval_text(label: &str) -> std::borrow::Cow<'static, str> {
    if label == "Off" { t!("process_list.interval_off") } else { label.to_owned().into() }
}

/// `1700000000000` as `2023-11-14 22:13:20` in the local time zone.
fn local_time(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map(|time| time.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S").to_string()).unwrap_or_default()
}

/// The header's first half: what the server logs.
fn threshold_text(summary: &SlowlogSummary) -> String {
    match summary.threshold_us {
        Some(us) => t!("redis.slowlog_threshold", us = us, len = summary.max_len.map_or_else(|| "?".to_owned(), |len| len.to_string())).into_owned(),
        None => t!("redis.slowlog_threshold_unknown").into_owned(),
    }
}

/// The order the table shows `entries` in: as the server sent them (newest first), or by duration.
fn order(entries: &[SlowlogEntry], sort: ColumnSort) -> Vec<usize> {
    let mut shown: Vec<usize> = (0..entries.len()).collect();
    match sort {
        ColumnSort::Ascending => shown.sort_by_key(|at| entries[*at].duration_us),
        ColumnSort::Descending => shown.sort_by_key(|at| std::cmp::Reverse(entries[*at].duration_us)),
        ColumnSort::Default => {}
    }
    shown
}

/// A Reset Slowlog waiting for the user's answer in the dialog.
#[derive(Clone)]
struct Pending {
    /// The sessions let go of when it was asked: a later count means the connection went meanwhile.
    released: u64,
    question: String,
    subject: String,
    /// The connection wants its explicit confirmation ticked.
    needs_ack: bool,
    acked: bool,
}

/// The rows the table draws: the log as read, in the order the table shows it.
struct SlowDelegate {
    rows: Arc<Vec<SlowlogEntry>>,
    shown: Vec<usize>,
    sort: ColumnSort,
    empty: SharedString,
}

const COLUMNS: [(&str, f32, bool); 6] = [("id", 70.0, true), ("time", 160.0, false), ("duration", 120.0, true), ("command", 560.0, false), ("client", 170.0, false), ("client_name", 130.0, false)];
/// The columns of a cluster's log (the node's after the id), narrower where the value is short so that they all fit the window of a
/// 1360 px app beside the sidebar; the command gets the rest.
const CLUSTER_COLUMNS: [(&str, f32, bool); 7] = [
    ("id", 60.0, true),
    ("node", 140.0, false),
    ("time", 150.0, false),
    ("duration", 115.0, true),
    ("command", 330.0, false),
    ("client", 140.0, false),
    ("client_name", 100.0, false),
];


impl SlowDelegate {
    /// The entries come from the masters of a cluster: each says which.
    fn clustered(&self) -> bool {
        self.rows.iter().any(|entry| entry.node.is_some())
    }

    /// The column at `ix`: [`COLUMNS`], with the node's after the id for a cluster.
    fn spec(&self, ix: usize) -> (&'static str, f32, bool) {
        if self.clustered() {
            CLUSTER_COLUMNS[ix]
        } else {
            COLUMNS[ix]
        }
    }

    fn duration_column(&self) -> usize {
        DURATION_COLUMN + usize::from(self.clustered())
    }
}

fn column_title(key: &str) -> std::borrow::Cow<'static, str> {
    match key {
        "id" => t!("redis.col_id"),
        "time" => t!("redis.col_time"),
        "duration" => t!("redis.col_duration_us"),
        "command" => t!("redis.col_command"),
        "client" => t!("redis.col_client"),
        "node" => t!("redis.col_node"),
        _ => t!("redis.col_client_name"),
    }
}

impl TableDelegate for SlowDelegate {
    fn columns_count(&self, _: &gpui::App) -> usize {
        COLUMNS.len() + usize::from(self.clustered())
    }

    fn rows_count(&self, _: &gpui::App) -> usize {
        self.shown.len()
    }

    fn column(&self, ix: usize, _: &gpui::App) -> Column {
        let (key, width, right) = self.spec(ix);
        let mut column = Column::new(key, column_title(key).into_owned()).width(px(width)).movable(false);
        if right {
            column = column.text_right();
        }
        if ix == self.duration_column() {
            column = column.sort(self.sort);
        }
        column
    }

    fn perform_sort(&mut self, col_ix: usize, sort: ColumnSort, _: &mut Window, _: &mut Context<TableState<Self>>) {
        if col_ix == self.duration_column() {
            self.sort = sort;
            self.shown = order(&self.rows, sort);
        }
    }

    fn render_tr(&mut self, row_ix: usize, _: &mut Window, _: &mut Context<TableState<Self>>) -> gpui::Stateful<Div> {
        let row = div().id(("slowlog-row", row_ix));
        // The table also draws filler rows past the last entry.
        if row_ix < self.shown.len() {
            row.debug_selector(move || format!("redis-slowlog-row-{row_ix}"))
        } else {
            row
        }
    }

    fn render_td(&mut self, row_ix: usize, col_ix: usize, _: &mut Window, _: &mut Context<TableState<Self>>) -> impl IntoElement {
        let Some(entry) = self.shown.get(row_ix).and_then(|at| self.rows.get(*at)) else {
            return div().into_any_element();
        };
        let text: SharedString = match self.spec(col_ix).0 {
            "id" => entry.id.to_string().into(),
            "node" => entry.node.clone().unwrap_or_default().into(),
            "time" => local_time(entry.time_ms).into(),
            "duration" => entry.duration_us.to_string().into(),
            "command" => entry.command.clone().into(),
            "client" => entry.client.clone().unwrap_or_default().into(),
            _ => entry.client_name.clone().unwrap_or_default().into(),
        };
        div().size_full().truncate().text_size(px(12.0)).text_color(theme::text()).debug_selector(move || format!("redis-slowlog-cell-{row_ix}-{col_ix}")).child(text).into_any_element()
    }

    fn render_empty(&mut self, _: &mut Window, _: &mut Context<TableState<Self>>) -> impl IntoElement {
        div().size_full().flex().items_center().justify_center().text_size(px(12.0)).text_color(theme::text_muted()).debug_selector(|| "redis-slowlog-empty".into()).child(self.empty.clone())
    }
}

pub(in crate::app) struct SlowlogView {
    root: WeakEntity<AppRoot>,
    tab_id: u64,
    connection: String,
    table: Entity<TableState<SlowDelegate>>,
    count_select: Entity<SelectState<Vec<SharedString>>>,
    interval_select: Entity<SelectState<Vec<SharedString>>>,
    /// How many entries a read asks for.
    count: u64,
    /// The log as the server last answered, newest first.
    entries: Arc<Vec<SlowlogEntry>>,
    summary: Option<SlowlogSummary>,
    /// The selected entry's id.
    selected: Option<i64>,
    session: Slot,
    /// Counts the reads given up on or replaced: the answer of an earlier one is dropped.
    generation: u64,
    /// One timer for the read in flight.
    watchdog: Option<Task<()>>,
    /// The last read was given up on (the message has a Retry).
    timed_out: bool,
    loading: bool,
    /// A read was asked for while one was running: it follows.
    refresh_queued: bool,
    /// A reset is running.
    acting: bool,
    /// Counts the times the connection closed under the tab: the answer of a reset made before is not applied.
    released: u64,
    loaded: bool,
    /// Why the last read failed (the rows stay as they were).
    error: Option<String>,
    /// What the last reset did, and whether it failed.
    notice: Option<(String, bool)>,
    interval: Option<u64>,
    /// The auto refresh clock: one task, `None` while it is off or the tab is not shown.
    timer: Option<Task<()>>,
    /// The tab was not shown when the clock last ran: it starts again at the next frame.
    paused: bool,
    pending: Option<Pending>,
    /// The connection was closed under the tab: it has no session and no clock until the connection is open again.
    disconnected: bool,
    /// The installed driver has no slowlog query.
    driver: PanelDriver,
    /// What the Reset button asks of the connection's settings, kept until they change (the render asks every frame).
    gate: Option<PanelGate>,
    _subscriptions: Vec<Subscription>,
}

impl SlowlogView {
    pub(super) fn new(root: WeakEntity<AppRoot>, tab_id: u64, connection: String, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let delegate = SlowDelegate { rows: Arc::new(Vec::new()), shown: Vec::new(), sort: ColumnSort::Default, empty: t!("redis.slowlog_reading").into() };
        let table = cx.new(|cx| TableState::new(delegate, window, cx).col_resizable(true).col_movable(false).sortable(true).row_header(false));
        let counts: Vec<SharedString> = COUNTS.iter().map(|count| SharedString::from(count.to_string())).collect();
        let count_select = cx.new(|cx| SelectState::new(counts, Some(IndexPath::default().row(0)), window, cx));
        let labels: Vec<SharedString> = INTERVALS.iter().map(|(label, _)| SharedString::from(interval_text(label).into_owned())).collect();
        let interval_select = cx.new(|cx| SelectState::new(labels, Some(IndexPath::default().row(0)), window, cx));
        let subscriptions = vec![
            cx.subscribe(&table, |this: &mut Self, table, event: &TableEvent, cx| {
                if let TableEvent::SelectRow(row) = event {
                    let at = table.read(cx).delegate().shown.get(*row).copied();
                    this.selected = at.and_then(|at| this.entries.get(at)).map(|entry| entry.id);
                    cx.notify();
                }
            }),
            cx.subscribe(&count_select, |this: &mut Self, _, event: &SelectEvent<Vec<SharedString>>, cx| {
                if let SelectEvent::Confirm(Some(label)) = event {
                    if let Ok(count) = label.parse::<u64>() {
                        this.count = count;
                        this.refresh(cx);
                    }
                }
            }),
            cx.subscribe(&interval_select, |this: &mut Self, _, event: &SelectEvent<Vec<SharedString>>, cx| {
                if let SelectEvent::Confirm(Some(label)) = event {
                    let seconds = INTERVALS.iter().find(|(text, _)| interval_text(text) == label.as_ref()).and_then(|(_, seconds)| *seconds);
                    this.set_interval(seconds, cx);
                }
            }),
        ];
        Self {
            root,
            tab_id,
            connection,
            table,
            count_select,
            interval_select,
            count: COUNTS[0],
            entries: Arc::new(Vec::new()),
            summary: None,
            selected: None,
            session: Slot::default(),
            generation: 0,
            watchdog: None,
            timed_out: false,
            loading: false,
            refresh_queued: false,
            acting: false,
            released: 0,
            loaded: false,
            error: None,
            notice: None,
            interval: None,
            timer: None,
            paused: false,
            pending: None,
            disconnected: false,
            driver: PanelDriver::Ready,
            gate: None,
            _subscriptions: subscriptions,
        }
    }

    /// Where the tab's session comes from, asked of the app (not while the app is being updated: `start` is handed it instead).
    fn source(&self, cx: &gpui::App) -> Result<SessionSource, String> {
        self.root.read_with(cx, |root, _| root.redis_panel_source(&self.connection, Capability::QueryRedisSlowlog)).unwrap_or_else(|_| Err(t!("redis.window_closing").into_owned()))
    }

    // ---- reading ---------------------------------------------------------------------------------------------

    /// The first read, with what the app made.
    pub(in crate::app) fn start(&mut self, source: Result<SessionSource, String>, driver: PanelDriver, cx: &mut Context<Self>) {
        self.driver = driver;
        self.refresh_with(source, cx);
    }

    /// The Refresh button and the clock.
    pub(in crate::app) fn refresh(&mut self, cx: &mut Context<Self>) {
        let source = self.source(cx);
        // A source is only made for an open connection.
        self.disconnected &= source.is_err();
        self.refresh_with(source, cx);
    }

    fn refresh_with(&mut self, source: Result<SessionSource, String>, cx: &mut Context<Self>) {
        if self.driver == PanelDriver::TooOld {
            self.loaded = true;
            self.apply_view(cx);
            return;
        }
        if self.loading {
            self.refresh_queued = true;
            return;
        }
        self.loading = true;
        self.timed_out = false;
        let generation = self.generation;
        self.watchdog = Some(watchdog(cx, READ_TIMEOUT, move |this: &mut Self, cx| this.read_timed_out(generation, cx)));
        cx.notify();
        let (slot, count) = (Arc::clone(&self.session), self.count);
        cx.spawn(async move |this, cx| {
            let work = cx.background_executor().spawn(async move {
                smol::unblock(move || {
                    with_session(&slot, source, |session| {
                        let summary = session.slowlog_summary()?;
                        let entries = session.slowlog_entries(count)?;
                        Ok((summary, entries))
                    })
                })
                .await
            });
            let result = work.await;
            let _ = this.update(cx, |this, cx| this.read(generation, result, cx));
        })
        .detach();
    }

    /// Lets go of the read in flight: its answer is dropped, the session it holds is left to its thread, and the next read opens a
    /// new one (Redis has no statement to cancel; the thread ends when the server or the driver gives up).
    fn abandon_read(&mut self) {
        self.generation += 1;
        release(&mut self.session);
        self.watchdog = None;
        self.loading = false;
        self.refresh_queued = false;
    }

    /// The read in flight has taken too long: the tab says so, with Retry.
    fn read_timed_out(&mut self, generation: u64, cx: &mut Context<Self>) {
        if generation != self.generation || !self.loading {
            return;
        }
        self.abandon_read();
        self.loaded = true;
        self.timed_out = true;
        self.error = Some(t!("redis.slowlog_read_timed_out", seconds = READ_TIMEOUT.as_secs()).into_owned());
        self.apply_view(cx);
    }

    /// The Refresh button: a read that has not come back is replaced by a new one (the clock's refresh waits for it instead).
    fn refresh_replacing(&mut self, cx: &mut Context<Self>) {
        if self.loading {
            self.abandon_read();
        }
        self.refresh(cx);
    }

    fn read(&mut self, generation: u64, result: Result<(SlowlogSummary, Vec<SlowlogEntry>), ReadError>, cx: &mut Context<Self>) {
        if generation != self.generation {
            return;
        }
        self.loading = false;
        self.watchdog = None;
        self.loaded = true;
        match result {
            Ok((summary, entries)) => {
                self.error = None;
                self.summary = Some(summary);
                self.entries = Arc::new(entries);
            }
            Err(error) => self.error = Some(error.to_string()),
        }
        self.apply_view(cx);
        if std::mem::take(&mut self.refresh_queued) {
            self.refresh(cx);
        }
    }

    /// The table shows what was read, in its sort order; the selection stays on its entry if that is still there.
    fn apply_view(&mut self, cx: &mut Context<Self>) {
        let rows = Arc::clone(&self.entries);
        let empty = match (self.loaded, self.error.is_some(), self.driver) {
            (_, _, PanelDriver::TooOld) => SharedString::default(),
            (false, ..) => t!("redis.slowlog_reading").into(),
            (true, true, _) if rows.is_empty() => t!("redis.slowlog_unreadable").into(),
            _ => t!("redis.slowlog_empty").into(),
        };
        let selected = self.selected;
        let at = self.table.update(cx, |table, cx| {
            let delegate = table.delegate_mut();
            delegate.shown = order(&rows, delegate.sort);
            delegate.rows = Arc::clone(&rows);
            delegate.empty = empty;
            let at = selected.and_then(|id| delegate.shown.iter().position(|row| rows[*row].id == id));
            match at {
                Some(at) if table.selected_row() != Some(at) => table.set_selected_row(at, cx),
                Some(_) => {}
                None => table.clear_selection(cx),
            }
            // A cluster's log has one more column than a server's.
            table.refresh(cx);
            cx.notify();
            at
        });
        if at.is_none() {
            self.selected = None;
        }
        cx.notify();
    }

    /// The connection closed: the tab lets go of its session, stops its clock and says so. What it shows stays as it was read.
    pub(in crate::app) fn connection_released(&mut self, cx: &mut Context<Self>) {
        self.disconnected = true;
        self.abandon_read();
        self.released += 1;
        self.acting = false;
        self.timed_out = false;
        self.timer = None;
        self.paused = false;
        self.error = Some(t!("redis.connection_closed").into_owned());
        cx.notify();
    }

    /// The connection is open again: the tab reads again, and its clock (if one was set) starts with the next frame.
    pub(in crate::app) fn connection_reopened(&mut self, source: Result<SessionSource, String>, driver: PanelDriver, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.disconnected) {
            return;
        }
        self.driver = driver;
        self.error = None;
        if self.interval.is_some() && driver == PanelDriver::Ready {
            self.paused = true;
            cx.notify();
        } else {
            self.refresh_with(source, cx);
        }
    }

    // ---- the clock -------------------------------------------------------------------------------------------

    pub(in crate::app) fn set_interval(&mut self, seconds: Option<u64>, cx: &mut Context<Self>) {
        self.interval = seconds;
        self.timer = None;
        self.paused = false;
        if let Some(seconds) = seconds {
            self.start_timer(seconds, cx);
            self.refresh(cx);
        }
        cx.notify();
    }

    fn start_timer(&mut self, seconds: u64, cx: &mut Context<Self>) {
        let every = crate::auto_refresh::interval_duration(seconds);
        self.timer = Some(cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(every).await;
            if this.update(cx, |this, cx| this.tick(cx)).is_err() {
                break;
            }
        }));
    }

    /// The clock ran: a tab that is not shown stops it (it starts again when the tab is shown).
    fn tick(&mut self, cx: &mut Context<Self>) {
        let tab_id = self.tab_id;
        if !self.root.read_with(cx, |root, _| root.redis_panel_shown(tab_id)).unwrap_or(false) {
            self.timer = None;
            self.paused = true;
            return;
        }
        // The rows must not move under a confirmation: the clock skips its read while one is waiting.
        if self.pending.is_some() {
            return;
        }
        self.refresh(cx);
    }

    /// `render` calls this first: a clock that stopped because the tab was hidden starts again, with a read.
    fn resume(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.paused) {
            return;
        }
        if let Some(seconds) = self.interval {
            cx.defer_in(window, move |this, _, cx| {
                this.start_timer(seconds, cx);
                this.refresh(cx);
            });
        }
    }

    // ---- resetting -------------------------------------------------------------------------------------------

    fn selected_entry(&self) -> Option<&SlowlogEntry> {
        self.selected.and_then(|id| self.entries.iter().find(|entry| entry.id == id))
    }

    /// Why Reset Slowlog cannot be asked for; `None`: it can.
    fn refusal(&self, read_only: &Option<String>) -> Option<String> {
        if self.driver == PanelDriver::TooOld {
            return Some(t!("redis.needs_driver", version = PANEL_DRIVER_VERSION).into_owned());
        }
        if self.disconnected {
            return Some(t!("redis.connection_closed").into_owned());
        }
        if let Some(message) = read_only {
            return Some(message.clone());
        }
        if self.acting {
            return Some(t!("redis.an_action_is_running").into_owned());
        }
        None
    }

    /// The button: asks. Nothing is sent from here.
    fn ask(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let gate = self.root.read_with(cx, |root, _| root.redis_panel_gate(&self.connection, tstatic!("redis.resetting_is"))).ok();
        let Some(gate) = gate else { return };
        if let Some(message) = self.refusal(&gate.read_only) {
            self.notice = Some((message, true));
            return cx.notify();
        }
        let shown = self.summary.map_or(self.entries.len() as i64, |summary| summary.len);
        self.pending = Some(Pending { released: self.released, question: t!("redis.slowlog_reset_q", n = shown).into_owned(), subject: gate.subject, needs_ack: gate.needs_ack, acked: false });
        self.notice = None;
        let view = cx.entity();
        window.open_dialog(cx, move |dialog, _, cx| {
            let Some(pending) = view.read(cx).pending.clone() else { return dialog };
            let ready = !pending.needs_ack || pending.acked;
            let (ack_view, run_view, close_view, cancel_view) = (view.clone(), view.clone(), view.clone(), view.clone());
            let body = div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(div().debug_selector(|| "redis-slowlog-confirm-summary".into()).text_size(px(12.5)).child(t!("redis.on_connection", subject = pending.subject).into_owned()))
                .child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(t!("redis.this_command_will_be_sent")))
                .child(
                    div()
                        .debug_selector(|| "redis-slowlog-confirm-command".into())
                        .px(px(8.0))
                        .py(px(6.0))
                        .rounded(px(4.0))
                        .border_1()
                        .border_color(theme::border())
                        .bg(theme::chrome())
                        .text_size(px(12.0))
                        .child(RESET_COMMAND),
                )
                .children(pending.needs_ack.then(|| {
                    div().debug_selector(|| "redis-slowlog-confirm-ack".into()).child(
                        Checkbox::new("redis-slowlog-confirm-ack-box")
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
                    )
                }));
            dialog
                .w(px(520.0))
                .title(pending.question)
                .child(body)
                .on_close(move |_, _, cx| {
                    close_view.update(cx, |this, _| this.pending = None);
                })
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("redis-slowlog-confirm-cancel")
                                .label(t!("process_list.cancel"))
                                .compact()
                                .ghost()
                                .debug_selector(|| "redis-slowlog-confirm-cancel".into())
                                .on_click(move |_, window, cx| {
                                    // `close_dialog` does not call `on_close`: the question is answered here.
                                    cancel_view.update(cx, |this, _| this.pending = None);
                                    window.close_dialog(cx);
                                }),
                        )
                        .child(
                            Button::new("redis-slowlog-confirm-run")
                                .label(t!("redis.slowlog_reset"))
                                .compact()
                                .danger()
                                .disabled(!ready)
                                .debug_selector(|| "redis-slowlog-confirm-run".into())
                                .on_click(move |_, window, cx| {
                                    run_view.update(cx, |this, cx| this.run_pending(cx));
                                    window.close_dialog(cx);
                                }),
                        ),
                )
        });
        cx.notify();
    }

    /// The dialog's button: resets, once the connection's gate still lets it.
    fn run_pending(&mut self, cx: &mut Context<Self>) {
        let Some(pending) = self.pending.take() else { return };
        // The connection may have become read-only, or Production, while the dialog was open.
        let gate = self.root.read_with(cx, |root, _| root.redis_panel_gate(&self.connection, tstatic!("redis.resetting_is"))).ok();
        let blocked = match gate {
            _ if self.disconnected || pending.released != self.released => Some(t!("redis.connection_closed").into_owned()),
            None => Some(t!("redis.window_closing").into_owned()),
            Some(gate) if gate.read_only.is_some() => gate.read_only,
            Some(gate) if gate.needs_ack && !pending.acked => Some(t!("redis.confirm_the_connection_first").into_owned()),
            Some(_) => None,
        };
        if let Some(message) = blocked {
            self.notice = Some((message, true));
            return cx.notify();
        }
        self.acting = true;
        self.notice = None;
        cx.notify();
        let (slot, source, released) = (Arc::clone(&self.session), self.source(cx), self.released);
        cx.spawn(async move |this, cx| {
            let work = cx.background_executor().spawn(async move { smol::unblock(move || with_session(&slot, source, |session| session.slowlog_reset())).await });
            let result = work.await;
            let _ = this.update(cx, |this, cx| this.reset_done(released, result, cx));
        })
        .detach();
    }

    fn reset_done(&mut self, released: u64, result: Result<u64, ReadError>, cx: &mut Context<Self>) {
        if released != self.released {
            return;
        }
        self.acting = false;
        self.notice = Some(match result {
            Ok(removed) => (t!("redis.slowlog_was_reset", n = removed).into_owned(), false),
            Err(error) => (t!("redis.slowlog_reset_failed", error = error).into_owned(), true),
        });
        self.refresh(cx);
    }

    /// Reads the gate again when what it comes from changed (settings, the connection's profile).
    fn keep_gate_current(&mut self, cx: &gpui::App) {
        let connection = &self.connection;
        let gate = self.root.read_with(cx, |root, _| match &self.gate {
            Some(gate) if root.redis_panel_gate_current(gate) => None,
            _ => Some(root.redis_panel_gate(connection, tstatic!("redis.resetting_is"))),
        });
        if let Ok(Some(gate)) = gate {
            self.gate = Some(gate);
        }
    }

    #[cfg(test)]
    pub(in crate::app) fn snapshot(&self, cx: &gpui::App) -> Snapshot {
        let table = self.table.read(cx);
        let delegate = table.delegate();
        let read_only = self.root.read_with(cx, |root, _| root.redis_panel_gate(&self.connection, "x").read_only).ok().flatten();
        Snapshot {
            ids: delegate.shown.iter().map(|at| self.entries[*at].id).collect(),
            cells: delegate
                .shown
                .iter()
                .map(|at| {
                    let entry = &self.entries[*at];
                    vec![entry.id.to_string(), entry.duration_us.to_string(), entry.command.clone(), entry.client.clone().unwrap_or_default(), entry.client_name.clone().unwrap_or_default()]
                })
                .collect(),
            header: self.header(),
            loading: self.loading,
            error: self.error.clone(),
            notice: self.notice.clone(),
            selected: self.selected,
            interval: self.interval,
            timer_running: self.timer.is_some(),
            count: self.count,
            reset_enabled: self.refusal(&read_only).is_none(),
            needs_driver: self.driver == PanelDriver::TooOld,
        }
    }

    /// "Logs commands slower than 10000 µs, keeps 128 · 37 entries".
    fn header(&self) -> String {
        match &self.summary {
            Some(summary) => format!("{} \u{00B7} {}", threshold_text(summary), t!("redis.slowlog_entries", n = summary.len)),
            None => String::new(),
        }
    }
}

/// What the tests read of a tab.
#[cfg(test)]
#[derive(Debug, Clone)]
pub(in crate::app) struct Snapshot {
    /// The ids of the shown entries, in the order shown.
    pub(in crate::app) ids: Vec<i64>,
    /// Id, duration, command, client and client name of each shown entry.
    pub(in crate::app) cells: Vec<Vec<String>>,
    pub(in crate::app) header: String,
    pub(in crate::app) loading: bool,
    pub(in crate::app) error: Option<String>,
    pub(in crate::app) notice: Option<(String, bool)>,
    pub(in crate::app) selected: Option<i64>,
    pub(in crate::app) interval: Option<u64>,
    pub(in crate::app) timer_running: bool,
    pub(in crate::app) count: u64,
    pub(in crate::app) reset_enabled: bool,
    pub(in crate::app) needs_driver: bool,
}

impl Drop for SlowlogView {
    /// Closing the tab ends its session (off the UI thread) and, with the task, its clock.
    fn drop(&mut self) {
        release(&mut self.session);
    }
}

impl Render for SlowlogView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.resume(window, cx);
        let tab_id = self.tab_id;
        self.keep_gate_current(cx);
        let read_only = self.gate.as_ref().and_then(|gate| gate.read_only.clone());
        let refusal = self.refusal(&read_only);
        let header = self.header();
        let too_old = self.driver == PanelDriver::TooOld;
        let message = self.error.clone().or_else(|| self.notice.clone().filter(|(_, failed)| *failed).map(|(text, _)| text));
        let info = self.notice.clone().filter(|(_, failed)| !*failed).map(|(text, _)| text);
        let selected = self.selected_entry().cloned();
        let reset = Button::new(("redis-slowlog-reset", tab_id))
            .debug_selector(|| "redis-slowlog-reset".into())
            .label(t!("redis.slowlog_reset"))
            .icon(Icon::empty().path("icons/eraser.svg").size(px(12.0)))
            .compact()
            .disabled(refusal.is_some())
            .when_some(refusal.filter(|_| read_only.is_some() || too_old), |this, reason| this.tooltip(reason))
            .on_click(cx.listener(|this, _, window, cx| this.ask(window, cx)));
        let count = if self.loading && !self.loaded { t!("redis.reading").into_owned() } else { t!("redis.slowlog_showing", n = self.table.read(cx).delegate().shown.len()).into_owned() };
        div()
            .id(("redis-slowlog-view", tab_id))
            .debug_selector(|| "redis-slowlog-view".into())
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
                    .child(Icon::empty().path("icons/calendar-clock.svg").size(px(16.0)).text_color(theme::accent()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(div().debug_selector(|| "redis-slowlog-title".into()).truncate().text_size(px(13.0)).child(t!("redis.slowlog")))
                            .child(div().debug_selector(|| "redis-slowlog-header".into()).truncate().text_size(px(11.0)).text_color(theme::text_muted()).child(header)),
                    )
                    .child(reset),
            )
            .when(too_old, |this| {
                this.child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap(px(10.0))
                        .child(div().debug_selector(|| "redis-slowlog-needs-driver".into()).text_size(px(12.5)).child(t!("redis.needs_driver", version = PANEL_DRIVER_VERSION)))
                        .child(
                            Button::new(("redis-slowlog-open-drivers", tab_id))
                                .debug_selector(|| "redis-slowlog-open-drivers".into())
                                .label(t!("redis.open_driver_manager"))
                                .compact()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let _ = this.root.update(cx, |root, cx| root.open_driver_manager(cx));
                                })),
                        ),
                )
            })
            .when(!too_old, |this| {
                this.child(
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
                            Button::new(("redis-slowlog-refresh", tab_id))
                                .debug_selector(|| "redis-slowlog-refresh".into())
                                .icon(Icon::empty().path("icons/refresh-cw.svg").size(px(12.0)))
                                .tooltip(t!("process_list.refresh"))
                                .compact()
                                .ghost()
                                .on_click(cx.listener(|this, _, _, cx| this.refresh_replacing(cx))),
                        )
                        .child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(t!("redis.slowlog_last")))
                        .child(div().debug_selector(|| "redis-slowlog-count".into()).w(px(80.0)).child(Select::new(&self.count_select).small().w_full()))
                        .child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(t!("process_list.auto_refresh")))
                        .child(div().debug_selector(|| "redis-slowlog-interval".into()).w(px(90.0)).child(Select::new(&self.interval_select).small().w_full()))
                        .child(div().flex_1())
                        .child(div().debug_selector(|| "redis-slowlog-shown".into()).text_size(px(11.0)).text_color(theme::text_muted()).child(count)),
                )
                .children(message.map(|text| {
                    div()
                        .debug_selector(|| "redis-slowlog-error".into())
                        .flex_shrink_0()
                        .px(px(12.0))
                        .py(px(6.0))
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .border_b_1()
                        .border_color(theme::border())
                        .text_size(px(11.5))
                        .text_color(theme::danger())
                        .child(div().min_w_0().child(text))
                        .children(self.timed_out.then(|| retry_button(("redis-slowlog-retry", tab_id), "redis-slowlog-retry").on_click(cx.listener(|this, _, _, cx| this.refresh(cx)))))
                }))
                .children(info.map(|text| {
                    div()
                        .debug_selector(|| "redis-slowlog-notice".into())
                        .flex_shrink_0()
                        .px(px(12.0))
                        .py(px(6.0))
                        .border_b_1()
                        .border_color(theme::border())
                        .text_size(px(11.5))
                        .text_color(theme::text_muted())
                        .child(text)
                }))
                .child(div().debug_selector(|| "redis-slowlog-table".into()).flex_1().min_h_0().child(DataTable::new(&self.table).stripe(true)))
                .children(selected.map(|entry| {
                    let copied = entry.command.clone();
                    div()
                        .debug_selector(|| "redis-slowlog-detail".into())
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
                                    div().flex_1().min_w_0().truncate().text_size(px(11.0)).text_color(theme::text_muted()).child(t!(
                                        "redis.slowlog_entry_line",
                                        id = entry.id,
                                        time = local_time(entry.time_ms),
                                        us = entry.duration_us,
                                        client = entry.client.clone().unwrap_or_default()
                                    )),
                                )
                                .child(
                                    Button::new(("redis-slowlog-copy", tab_id))
                                        .debug_selector(|| "redis-slowlog-copy".into())
                                        .label(t!("redis.copy"))
                                        .compact()
                                        .ghost()
                                        .on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(copied.clone()))),
                                ),
                        )
                        .child(div().debug_selector(|| "redis-slowlog-command".into()).max_h(px(96.0)).overflow_hidden().text_size(px(12.0)).child(entry.command.clone()))
                }))
            })
    }
}
