//! The Process List tab: its entity, what its controls do, and how it looks.
//!
//! The list is read on the tab's session (see `session`), off the UI thread, and drawn by a `gpui-component` `DataTable`, which
//! builds only the rows in view; a row is cells of text, with no entity, listener or timer of its own. The only clock is the tab's
//! auto refresh: one task, at the interval chosen, that stops when the tab is not shown (it starts again, with a read, when the tab
//! is) and goes with the tab.
//!
//! An action never runs from its button. The button asks; the dialog shows the statement as it will be sent, names the connection,
//! and (on a Production connection or one that confirms executions) wants the connection's explicit confirmation. A read-only
//! connection cannot act at all; the gate is read again when the dialog's button is pressed.

use super::pl;
use std::sync::Arc;

use gpui::{ClipboardItem, Entity, SharedString, Subscription, Task, WeakEntity};
use gpui_component::dialog::DialogFooter;
use gpui_component::input::InputEvent;
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::table::{Column, DataTable, TableDelegate, TableEvent, TableState};
use gpui_component::resizable::{resizable_panel, v_resizable};
use gpui_component::IndexPath;

use super::super::*;
use super::engine::{blocking_tree, head_blocker, parse_version, shown, ActionKind, Head, ProcessEngine, ProcessRow, LOCK_COLUMNS};
use super::{GateCache, CLOSED};
use super::super::dashboard::{cancel_off_thread, Cancel};
use super::super::stuck::{retry_button, watchdog, READ_TIMEOUT};
use super::session::{release, with_session, ProcessSession, SessionSource, Slot};
use crate::sql_account::catalog::{ReadError, TextRows};

/// The auto refresh choices: label and seconds.
const INTERVALS: [(&str, Option<u64>); 4] = [("Off", None), ("2 s", Some(2)), ("5 s", Some(5)), ("10 s", Some(10))];

/// The text of an auto-refresh choice in the interface language.
fn interval_text(label: &str) -> std::borrow::Cow<'static, str> {
    if label == "Off" { t!("process_list.interval_off") } else { label.to_owned().into() }
}

/// An action waiting for the user's answer in the dialog.
#[derive(Clone)]
struct Pending {
    /// The connection's releases when it was asked: a later count means it went meanwhile, and the session named may be another's.
    released: u64,
    label: String,
    question: String,
    statement: String,
    summary: String,
    query: SharedString,
    subject: String,
    /// The connection wants its explicit confirmation ticked.
    needs_ack: bool,
    acked: bool,
}

/// The rows the table draws: the list as read, and which of them pass Hide idle and the filter.
struct ProcessDelegate {
    engine: &'static ProcessEngine,
    rows: Arc<Vec<ProcessRow>>,
    shown: Vec<usize>,
    /// How deep each of `shown` is in the blocking tree; empty while the list is flat.
    depths: Vec<u16>,
    empty: SharedString,
}

/// How far a session under a blocker is indented, per level.
const INDENT: f32 = 14.0;

impl TableDelegate for ProcessDelegate {
    fn columns_count(&self, _: &gpui::App) -> usize {
        self.engine.columns.len()
    }

    fn rows_count(&self, _: &gpui::App) -> usize {
        self.shown.len()
    }

    fn column(&self, ix: usize, _: &gpui::App) -> Column {
        let column = &self.engine.columns[ix];
        let built = Column::new(column.title, pl(column.title).into_owned()).width(px(column.width)).movable(false);
        if column.right {
            built.text_right()
        } else {
            built
        }
    }

    fn render_tr(&mut self, row_ix: usize, _: &mut Window, _: &mut Context<TableState<Self>>) -> gpui::Stateful<Div> {
        let row = div().id(("process-row", row_ix));
        // The table also draws filler rows past the last session.
        if row_ix < self.shown.len() {
            row.debug_selector(move || format!("process-row-{row_ix}"))
        } else {
            row
        }
    }

    fn render_td(&mut self, row_ix: usize, col_ix: usize, _: &mut Window, _: &mut Context<TableState<Self>>) -> impl IntoElement {
        let Some(row) = self.shown.get(row_ix).and_then(|at| self.rows.get(*at)) else {
            return div().into_any_element();
        };
        let cell = div()
            .size_full()
            .truncate()
            .text_size(px(12.0))
            .text_color(if row.idle { theme::text_faint() } else { theme::text() })
            .debug_selector(move || format!("process-cell-{row_ix}-{col_ix}"));
        let depth = self.depths.get(row_ix).copied().unwrap_or(0);
        if col_ix != 0 || (depth == 0 && !row.waiting()) {
            return cell.child(row.cells[col_ix].clone()).into_any_element();
        }
        // The first cell of a session in a blocking chain: indented under its blocker, with a dot while it waits on a lock.
        cell.flex()
            .items_center()
            .gap(px(5.0))
            .pl(px(f32::from(depth) * INDENT))
            .children(row.waiting().then(|| {
                div().debug_selector(move || format!("process-wait-dot-{row_ix}")).flex_shrink_0().size(px(7.0)).rounded_full().bg(theme::warning())
            }))
            .child(div().truncate().child(row.cells[col_ix].clone()))
            .into_any_element()
    }

    fn render_empty(&mut self, _: &mut Window, _: &mut Context<TableState<Self>>) -> impl IntoElement {
        div().size_full().flex().items_center().justify_center().text_size(px(12.0)).text_color(theme::text_muted()).child(self.empty.clone())
    }
}

/// What one read of the tab gave: the sessions, and how the lock waits went (a statement of their own, so a server that refuses them
/// still gives the list).
struct Read {
    rows: Vec<ProcessRow>,
    /// The `waits` statement that answered; `None` when the engine has none, or none did.
    waits: Option<usize>,
    waits_error: Option<String>,
}

/// One lock of the session in the Locks pane, a text per [`LOCK_COLUMNS`].
type LockRow = [SharedString; 6];

/// What the Locks pane has of the selected session.
#[derive(Default)]
struct LockPane {
    /// The session the rows are of.
    key: Option<String>,
    rows: Vec<LockRow>,
    error: Option<String>,
    /// Something was read (or failed) for `key`.
    loaded: bool,
    loading: bool,
    /// The session or the list changed while a read was running: another follows.
    queued: bool,
    /// Only the locks that are part of a wait are listed.
    partial: bool,
}

/// The lock waits of an engine whose list does not say who blocks whom: the statement that worked last time, or each of the engine's in
/// order until one does. `None`: the engine has none. A statement that fails is not an error of the read: its message is the footer's.
fn read_waits(engine: &ProcessEngine, session: &mut dyn ProcessSession, choice: Option<usize>) -> Option<Result<(usize, TextRows), String>> {
    let count = engine.waits.len();
    if count == 0 {
        return None;
    }
    let candidates = match choice {
        Some(at) if at < count => at..at + 1,
        _ => 0..count,
    };
    let mut failure = String::new();
    for at in candidates {
        match session.rows(engine.waits[at]) {
            Ok(answer) => return Some(Ok((at, answer))),
            Err(error) => failure = error.to_string(),
        }
    }
    Some(Err(failure))
}

/// The answer to a lock statement, as text (a missing column is empty).
fn lock_rows(answer: &TextRows) -> Vec<LockRow> {
    answer
        .iter()
        .map(|row| std::array::from_fn(|at| SharedString::from(row.get(at).and_then(|cell| cell.as_deref()).unwrap_or("").to_owned())))
        .collect()
}

pub(in crate::app) struct ProcessListView {
    root: WeakEntity<AppRoot>,
    tab_id: u64,
    connection: String,
    engine: &'static ProcessEngine,
    table: Entity<TableState<ProcessDelegate>>,
    filter: Entity<InputState>,
    interval_select: Entity<SelectState<Vec<SharedString>>>,
    hide_idle: bool,
    /// Only the sessions in a blocking chain, a blocker above those waiting on it.
    tree: bool,
    /// The selected session waits: where its wait ends (the session Kill Blocker targets).
    head: Head,
    /// The `waits` statement of the engine that works on this server (tried in order until one does, then kept).
    waits_choice: Option<usize>,
    /// Why the lock waits could not be read (the sessions were).
    waits_error: Option<String>,
    /// The blocking tree has sessions that wait on each other.
    cycle: bool,
    locks_open: bool,
    locks: LockPane,
    /// The server's version as [`parse_version`] reads it, asked once for the statements that differ by version.
    version: Option<u32>,
    /// The list as the server last answered.
    rows: Arc<Vec<ProcessRow>>,
    /// The selected row, as a position in `rows`.
    selected: Option<usize>,
    session: Slot,
    /// The cancel of the statement the read in flight runs, kept for the watchdog.
    cancel: Cancel,
    /// Another session for the actions (a Kill or a Cancel Query must not wait behind a read that does not return).
    action_session: Slot,
    /// Counts the reads given up on: the answer of an earlier one is dropped.
    generation: u64,
    /// Counts the times the connection closed under the tab: nothing asked or sent before is acted on.
    released: u64,
    /// One timer for the read in flight.
    watchdog: Option<Task<()>>,
    /// The last read was given up on (the message has a Retry).
    timed_out: bool,
    loading: bool,
    /// A read was asked for while one was running: it follows.
    refresh_queued: bool,
    /// An action is running.
    acting: bool,
    loaded: bool,
    /// Why the last read failed (the rows stay as they were).
    error: Option<String>,
    /// What the last action did, and whether it failed.
    notice: Option<(String, bool)>,
    interval: Option<u64>,
    /// The auto refresh clock: one task, `None` while it is off or the tab is not shown.
    timer: Option<Task<()>>,
    /// The tab was not shown when the clock last ran: it starts again at the next frame.
    paused: bool,
    pending: Option<Pending>,
    /// The connection was closed under the tab: it has no session, no clock and no way to act until the connection is open again.
    disconnected: bool,
    /// What the buttons ask of the connection's settings, kept until they change (the render asks every frame).
    gate: Option<GateCache>,
    subtitle: SharedString,
    _subscriptions: Vec<Subscription>,
}

impl ProcessListView {
    pub(super) fn new(root: WeakEntity<AppRoot>, tab_id: u64, connection: String, engine: &'static ProcessEngine, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let delegate = ProcessDelegate { engine, rows: Arc::new(Vec::new()), shown: Vec::new(), depths: Vec::new(), empty: t!("process_list.reading_the_sessions").into() };
        let table = cx.new(|cx| TableState::new(delegate, window, cx).col_resizable(true).col_movable(false).sortable(false).row_header(false));
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder(t!("process_list.filter_by_user_database_or_query")));
        let labels: Vec<SharedString> = INTERVALS.iter().map(|(label, _)| SharedString::from(interval_text(label).into_owned())).collect();
        let interval_select = cx.new(|cx| SelectState::new(labels, Some(IndexPath::default().row(0)), window, cx));
        let subscriptions = vec![
            cx.subscribe(&filter, |this: &mut Self, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.apply_view(cx);
                }
            }),
            cx.subscribe(&table, |this: &mut Self, table, event: &TableEvent, cx| {
                if let TableEvent::SelectRow(row) = event {
                    this.selected = table.read(cx).delegate().shown.get(*row).copied();
                    this.selection_changed(cx);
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
            engine,
            table,
            filter,
            interval_select,
            hide_idle: true,
            tree: false,
            head: Head::None,
            waits_choice: None,
            waits_error: None,
            cycle: false,
            locks_open: false,
            locks: LockPane::default(),
            version: None,
            rows: Arc::new(Vec::new()),
            selected: None,
            session: Slot::default(),
            cancel: Cancel::default(),
            action_session: Slot::default(),
            generation: 0,
            released: 0,
            watchdog: None,
            timed_out: false,
            loading: false,
            refresh_queued: false,
            acting: false,
            loaded: false,
            error: None,
            notice: None,
            interval: None,
            timer: None,
            paused: false,
            pending: None,
            disconnected: false,
            gate: None,
            subtitle: SharedString::default(),
            _subscriptions: subscriptions,
        }
    }

    /// Where the tab's session comes from, asked of the app (not while the app is being updated: `start` is handed it instead).
    fn source(&self, cx: &gpui::App) -> Result<SessionSource, String> {
        self.root.read_with(cx, |root, _| root.process_list_source(&self.connection)).unwrap_or_else(|_| Err(t!("process_list.the_window_is_closing").into_owned()))
    }

    // ---- reading ---------------------------------------------------------------------------------------------

    /// The first read, with the session source the app made.
    pub(in crate::app) fn start(&mut self, source: Result<SessionSource, String>, cx: &mut Context<Self>) {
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
        if self.loading {
            self.refresh_queued = true;
            return;
        }
        self.loading = true;
        self.timed_out = false;
        let generation = self.generation;
        self.watchdog = Some(watchdog(cx, READ_TIMEOUT, move |this: &mut Self, cx| this.read_timed_out(generation, cx)));
        cx.notify();
        let (slot, cancel, engine, choice) = (Arc::clone(&self.session), Arc::clone(&self.cancel), self.engine, self.waits_choice);
        cx.spawn(async move |this, cx| {
            let work = cx.background_executor().spawn(async move {
                smol::unblock(move || {
                    // One request on the tab's session: the list, then the lock waits. A refusal of the waits is not an error of the read.
                    let (answer, waits) = with_session(&slot, &cancel, source, |session| {
                        let answer = session.rows(engine.list)?;
                        Ok((answer, read_waits(engine, session, choice)))
                    })?;
                    let mut rows = engine.rows(&answer).map_err(ReadError::Malformed)?;
                    let (waits, waits_error) = match waits {
                        Some(Ok((chosen, answer))) => match engine.apply_waits(&mut rows, &answer) {
                            Ok(()) => (Some(chosen), None),
                            Err(error) => (None, Some(error)),
                        },
                        Some(Err(error)) => (None, Some(error)),
                        None => (None, None),
                    };
                    Ok(Read { rows, waits, waits_error })
                })
                .await
            });
            let result = work.await;
            let _ = this.update(cx, |this, cx| this.read(generation, result, cx));
        })
        .detach();
    }

    /// The read in flight has taken too long: its statement is cancelled (off the UI thread), the session it holds is left to it,
    /// and the tab says so, with Retry, on a new session.
    fn read_timed_out(&mut self, generation: u64, cx: &mut Context<Self>) {
        if generation != self.generation || !self.loading {
            return;
        }
        self.generation += 1;
        cancel_off_thread(&self.cancel);
        self.cancel = Cancel::default();
        release(&mut self.session);
        self.watchdog = None;
        self.loading = false;
        self.locks.loading = false;
        self.refresh_queued = false;
        self.loaded = true;
        self.timed_out = true;
        self.error = Some(t!("process_list.read_timed_out", seconds = READ_TIMEOUT.as_secs()).into_owned());
        self.apply_view(cx);
    }

    fn read(&mut self, generation: u64, result: Result<Read, ReadError>, cx: &mut Context<Self>) {
        if generation != self.generation {
            // Given up on while it ran: what it says is dropped (its session goes with the thread that held it).
            return;
        }
        self.loading = false;
        self.watchdog = None;
        self.loaded = true;
        match result {
            Ok(read) => {
                self.error = None;
                self.waits_choice = read.waits;
                self.waits_error = read.waits_error;
                // The selection follows its session across the read.
                let target = self.selected.and_then(|at| self.rows.get(at)).map(|row| row.target.clone());
                self.selected = target.and_then(|target| read.rows.iter().position(|row| row.target == target));
                self.rows = Arc::new(read.rows);
            }
            Err(error) => self.error = Some(error.to_string()),
        }
        self.apply_view(cx);
        // The locks are read again with the list, while their pane is open.
        self.read_locks(cx);
        if std::mem::take(&mut self.refresh_queued) {
            self.refresh(cx);
        }
    }

    /// The table shows what passes Hide idle and the filter; the selection stays on its row if that is still shown.
    fn apply_view(&mut self, cx: &mut Context<Self>) {
        let filter = self.filter.read(cx).value().to_string();
        let tree = self.tree && self.engine.blocking();
        let (shown, depths) = if tree {
            let tree = blocking_tree(&self.rows, self.hide_idle, &filter);
            self.cycle = tree.cycle;
            (tree.order, tree.depths)
        } else {
            self.cycle = false;
            (shown(&self.rows, self.hide_idle, &filter), Vec::new())
        };
        let at = self.selected.and_then(|selected| shown.iter().position(|row| *row == selected));
        if at.is_none() {
            self.selected = None;
        }
        self.head = self.selected.map_or(Head::None, |selected| head_blocker(&self.rows, selected));
        let empty = match (self.loaded, self.error.is_some(), self.rows.is_empty()) {
            (false, ..) => t!("process_list.reading_the_sessions"),
            (true, true, true) => t!("process_list.the_sessions_could_not_be_read"),
            (true, _, true) => t!("process_list.no_sessions"),
            _ if tree && self.waits_error.is_some() => t!("process_list.lock_waits_unavailable", error = self.waits_error.as_deref().unwrap_or("")),
            _ if tree && !self.rows.iter().any(ProcessRow::involved) => t!("process_list.no_lock_waits"),
            _ => t!("process_list.no_session_matches_idle_sessions_are"),
        };
        let rows = Arc::clone(&self.rows);
        self.table.update(cx, |table, cx| {
            let delegate = table.delegate_mut();
            delegate.rows = rows;
            delegate.shown = shown;
            delegate.depths = depths;
            delegate.empty = empty.into();
            match at {
                Some(at) if table.selected_row() != Some(at) => table.set_selected_row(at, cx),
                Some(_) => {}
                None => table.clear_selection(cx),
            }
            cx.notify();
        });
        cx.notify();
    }

    /// The Blocking tree box: the list is only the sessions in a blocking chain, or all of them again.
    pub(in crate::app) fn set_tree(&mut self, tree: bool, cx: &mut Context<Self>) {
        self.tree = tree;
        self.apply_view(cx);
    }

    /// The Locks box: the pane opens (and reads the selected session's locks) or closes.
    pub(in crate::app) fn set_locks_open(&mut self, open: bool, cx: &mut Context<Self>) {
        self.locks_open = open;
        self.read_locks(cx);
        cx.notify();
    }

    /// Another row is selected: Kill Blocker and the Locks pane follow it.
    fn selection_changed(&mut self, cx: &mut Context<Self>) {
        self.head = self.selected.map_or(Head::None, |selected| head_blocker(&self.rows, selected));
        // The table says "selected" again for the session it already had when the list is read: the locks were read with it.
        if self.selected_row().map(ProcessRow::key) != self.locks.key {
            self.read_locks(cx);
        }
        cx.notify();
    }

    // ---- the locks of the selected session -------------------------------------------------------------------

    /// Reads the locks of the selected session into the pane, on the tab's session after whatever it is doing; nothing while the pane is
    /// closed. One read runs at a time: a change meanwhile makes the next read start when it ends.
    fn read_locks(&mut self, cx: &mut Context<Self>) {
        let key = self.selected_row().map(ProcessRow::key);
        if key != self.locks.key {
            // A read that is running goes on (its answer is dropped when it comes); the next starts after it.
            let (loading, queued) = (self.locks.loading, self.locks.queued);
            self.locks = LockPane { key, loading, queued, ..LockPane::default() };
        }
        let engine = self.engine;
        let (Some(locks), Some(row), true) = (engine.locks.as_ref(), self.selected_row(), self.locks_open && !self.disconnected) else { return };
        if self.locks.loading {
            self.locks.queued = true;
            return;
        }
        let (key, target, known) = (row.key(), row.target.clone(), self.version);
        self.locks.loading = true;
        let generation = self.generation;
        let (slot, cancel, source) = (Arc::clone(&self.session), Arc::clone(&self.cancel), self.source(cx));
        cx.notify();
        cx.spawn(async move |this, cx| {
            let work = cx.background_executor().spawn(async move {
                smol::unblock(move || {
                    // A refusal of the lock statement is the pane's message; it does not cost the tab its session.
                    with_session(&slot, &cancel, source, |session| {
                        let version = match (known, locks.version) {
                            (Some(version), _) => Ok(version),
                            (None, Some(sql)) => session.rows(sql).map(|answer| parse_version(answer.first().and_then(|row| row.first()).and_then(|cell| cell.as_deref()).unwrap_or(""))).map_err(|error| error.to_string()),
                            (None, None) => Ok(0),
                        };
                        Ok(version.and_then(|version| {
                            let sql = locks.statement(&target, version).ok_or_else(|| t!("process_list.is_not_a_session_id", text = target.key()).into_owned())?;
                            session.rows(&sql).map(|answer| (version, answer)).map_err(|error| error.to_string())
                        }))
                    })
                })
                .await
            });
            let result = work.await;
            let _ = this.update(cx, |this, cx| this.locks_read(generation, key, result, cx));
        })
        .detach();
    }

    fn locks_read(&mut self, generation: u64, key: String, result: Result<Result<(u32, TextRows), String>, ReadError>, cx: &mut Context<Self>) {
        if generation != self.generation {
            return;
        }
        self.locks.loading = false;
        // The answer is of a session that is no longer the selected one: dropped (the read for the new one is queued).
        if self.selected_row().map(ProcessRow::key).as_ref() == Some(&key) {
            self.locks.loaded = true;
            match result.map_err(|error| error.to_string()).and_then(|answer| answer) {
                Ok((version, answer)) => {
                    if version > 0 {
                        self.version = Some(version);
                    }
                    self.locks.partial = self.engine.locks.as_ref().is_some_and(|locks| locks.partial(version));
                    self.locks.rows = lock_rows(&answer);
                    self.locks.error = None;
                }
                Err(error) => {
                    self.locks.rows.clear();
                    self.locks.error = Some(error);
                }
            }
        }
        if std::mem::take(&mut self.locks.queued) {
            self.read_locks(cx);
        }
        cx.notify();
    }

    /// The connection closed: the tab lets go of its session, stops its clock and says so. What it shows stays as it was read.
    pub(in crate::app) fn connection_released(&mut self, cx: &mut Context<Self>) {
        self.disconnected = true;
        self.released += 1;
        // What is on its way is dropped when it comes.
        self.generation += 1;
        self.loading = false;
        self.acting = false;
        self.locks.loading = false;
        self.locks.queued = false;
        self.cancel = Cancel::default();
        self.watchdog = None;
        self.timed_out = false;
        self.timer = None;
        self.paused = false;
        self.refresh_queued = false;
        self.release_sessions();
        self.error = Some(CLOSED.to_owned());
        cx.notify();
    }

    /// The connection is open again: the tab reads again, and its clock (if one was set) starts with the next frame.
    pub(in crate::app) fn connection_reopened(&mut self, source: Result<SessionSource, String>, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.disconnected) {
            return;
        }
        self.error = None;
        // The rows are the old session's (another server's, when the connection was edited meanwhile): a Kill must not be asked
        // about one of them.
        self.rows = Arc::new(Vec::new());
        self.selected = None;
        self.version = None;
        self.waits_choice = Default::default();
        self.waits_error = None;
        self.locks = LockPane::default();
        self.loaded = false;
        self.apply_view(cx);
        if self.interval.is_some() {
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
        if !self.root.read_with(cx, |root, _| root.process_list_shown(tab_id)).unwrap_or(false) {
            self.timer = None;
            self.paused = true;
            return;
        }
        // The rows must not move under a Cancel / Kill confirmation: the clock skips its read while one is waiting.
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

    // ---- acting ----------------------------------------------------------------------------------------------

    fn selected_row(&self) -> Option<&ProcessRow> {
        self.selected.and_then(|at| self.rows.get(at))
    }

    /// The session Kill Blocker ends for the selected session, and how: one that runs no statement is ended (a cancel has nothing to
    /// stop), any other has its statement cancelled where the server can (SQL Server can only end it). `None`: the selected session
    /// does not wait, or its wait does not end at a session of the list.
    fn blocker(&self) -> Option<(usize, ActionKind)> {
        let Head::Row(at) = self.head else { return None };
        let kind = if self.rows.get(at)?.resting || self.engine.cancel.is_none() { ActionKind::Kill } else { ActionKind::Cancel };
        Some((at, kind))
    }

    /// Why `kind` cannot be asked for on the selected row; `None`: it can.
    fn refusal(&self, kind: ActionKind, read_only: &Option<String>) -> Option<String> {
        self.refusal_on(kind, self.selected_row(), read_only)
    }

    /// Why `kind` cannot be asked for on `row`; `None`: it can.
    fn refusal_on(&self, kind: ActionKind, row: Option<&ProcessRow>, read_only: &Option<String>) -> Option<String> {
        let Some(action) = self.engine.action(kind) else {
            return Some(t!("process_list.has_no_way_to", p1 = self.engine.label, p2 = if kind == ActionKind::Kill { t!("process_list.end_a_session") } else { t!("process_list.cancel_a_query") }).into_owned());
        };
        if self.disconnected {
            return Some(CLOSED.to_owned());
        }
        if let Some(message) = read_only {
            return Some(message.clone());
        }
        let Some(row) = row else {
            return Some(t!("process_list.select_a_session_to_use", p1 = pl(action.label)).into_owned());
        };
        if row.own {
            return Some(t!("process_list.this_is_the_session_this_list_is_read").into_owned());
        }
        if self.acting {
            return Some(t!("process_list.an_action_is_running").into_owned());
        }
        None
    }

    /// The button: builds the statement and asks. Nothing is sent from here.
    fn ask(&mut self, kind: ActionKind, window: &mut Window, cx: &mut Context<Self>) {
        self.ask_on(kind, self.selected, window, cx);
    }

    /// Kill Blocker: the same question, about the session the selected one waits on.
    fn ask_blocker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((at, kind)) = self.blocker() {
            self.ask_on(kind, Some(at), window, cx);
        }
    }

    /// Asks about `kind` on the session at `at` of the list.
    fn ask_on(&mut self, kind: ActionKind, at: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let gate = self.root.read_with(cx, |root, _| root.process_list_action_gate(&self.connection)).ok();
        let Some(gate) = gate else { return };
        let row = at.and_then(|at| self.rows.get(at));
        if let Some(message) = self.refusal_on(kind, row, &gate.read_only) {
            self.notice = Some((message, true));
            return cx.notify();
        }
        let (Some(action), Some(row)) = (self.engine.action(kind), row) else { return };
        let Some(statement) = action.statement(&row.target) else { return };
        self.pending = Some(Pending {
            released: self.released,
            label: pl(action.label).into_owned(),
            question: pl(action.question).into_owned(),
            statement,
            summary: row.summary.clone(),
            query: row.query.clone(),
            subject: gate.subject,
            needs_ack: gate.needs_ack,
            acked: false,
        });
        self.notice = None;
        let view = cx.entity();
        window.open_dialog(cx, move |dialog, _, cx| {
            let Some(pending) = view.read(cx).pending.clone() else { return dialog };
            let ready = !pending.needs_ack || pending.acked;
            let (ack_view, copy_view, run_view, close_view, cancel_view) = (view.clone(), view.clone(), view.clone(), view.clone(), view.clone());
            let statement = pending.statement.clone();
            let body = div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(div().debug_selector(|| "process-confirm-summary".into()).text_size(px(12.5)).child(t!("process_list.on", p1 = pending.summary, p2 = pending.subject).into_owned()))
                .children((!pending.query.is_empty()).then(|| {
                    div().debug_selector(|| "process-confirm-query".into()).max_h(px(60.0)).overflow_hidden().text_size(px(11.5)).text_color(theme::text_muted()).child(pending.query.clone())
                }))
                .child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(t!("process_list.this_statement_will_be_sent")))
                .child(
                    div()
                        .debug_selector(|| "process-confirm-sql".into())
                        .px(px(8.0))
                        .py(px(6.0))
                        .rounded(px(4.0))
                        .border_1()
                        .border_color(theme::border())
                        .bg(theme::chrome())
                        .text_size(px(12.0))
                        .child(pending.statement.clone()),
                )
                .children(pending.needs_ack.then(|| {
                    div().debug_selector(|| "process-confirm-ack".into()).child(
                        Checkbox::new("process-confirm-ack-box")
                            .checked(pending.acked)
                            .label(t!("process_list.run_it_on", p1 = pending.subject).into_owned())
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
                .w(px(560.0))
                .title(pending.question)
                .child(body)
                .on_close(move |_, _, cx| {
                    close_view.update(cx, |this, _| this.pending = None);
                })
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("process-confirm-copy")
                                .label(t!("process_list.copy_sql"))
                                .compact()
                                .ghost()
                                .debug_selector(|| "process-confirm-copy".into())
                                .on_click(move |_, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(statement.clone()));
                                    copy_view.update(cx, |_, cx| cx.notify());
                                }),
                        )
                        .child(
                            Button::new("process-confirm-cancel")
                                .label(t!("process_list.cancel"))
                                .compact()
                                .ghost()
                                .debug_selector(|| "process-confirm-cancel".into())
                                .on_click(move |_, window, cx| {
                                    // `close_dialog` does not call `on_close`: the question is answered here.
                                    cancel_view.update(cx, |this, _| this.pending = None);
                                    window.close_dialog(cx);
                                }),
                        )
                        .child(
                            Button::new("process-confirm-run")
                                .label(pending.label)
                                .compact()
                                .danger()
                                .disabled(!ready)
                                .debug_selector(|| "process-confirm-run".into())
                                .on_click(move |_, window, cx| {
                                    run_view.update(cx, |this, cx| this.run_pending(cx));
                                    window.close_dialog(cx);
                                }),
                        ),
                )
        });
        cx.notify();
    }

    /// The dialog's button: sends the statement that was shown, once the connection's gate still lets it.
    fn run_pending(&mut self, cx: &mut Context<Self>) {
        let Some(pending) = self.pending.take() else { return };
        // The connection may have become read-only, or Production, while the dialog was open.
        let gate = self.root.read_with(cx, |root, _| root.process_list_action_gate(&self.connection)).ok();
        let blocked = match gate {
            _ if self.disconnected || pending.released != self.released => Some(CLOSED.to_owned()),
            None => Some(t!("process_list.the_window_is_closing").into_owned()),
            Some(gate) if gate.read_only.is_some() => gate.read_only,
            Some(gate) if gate.needs_ack && !pending.acked => Some(t!("process_list.confirm_the_connection_first").into_owned()),
            Some(_) => None,
        };
        if let Some(message) = blocked {
            self.notice = Some((message, true));
            return cx.notify();
        }
        self.acting = true;
        self.notice = None;
        cx.notify();
        // A session of its own: the action does not wait behind a read that does not return (it holds the tab's session).
        let (slot, source, statement, released) = (Arc::clone(&self.action_session), self.source(cx), pending.statement.clone(), self.released);
        let what = format!("{} ({})", pending.label, pending.summary);
        cx.spawn(async move |this, cx| {
            let work = cx.background_executor().spawn(async move { smol::unblock(move || with_session(&slot, &Cancel::default(), source, |session| session.run(&statement))).await });
            let result = work.await;
            let _ = this.update(cx, |this, cx| this.acted(released, what, result, cx));
        })
        .detach();
    }

    fn acted(&mut self, released: u64, what: String, result: Result<(), ReadError>, cx: &mut Context<Self>) {
        if released != self.released {
            return;
        }
        self.acting = false;
        self.notice = Some(match result {
            Ok(()) => (t!("process_list.sent_the_server_stops_it_on_its_own", what = what).into_owned(), false),
            Err(error) => (t!("process_list.failed", what = what, error = error).into_owned(), true),
        });
        self.refresh(cx);
    }

    /// Lets go of both sessions, off the UI thread.
    fn release_sessions(&mut self) {
        release(&mut self.session);
        release(&mut self.action_session);
    }

    /// Reads the gate and the connection's name again when what they come from changed (settings, the connection's profile, its name).
    fn keep_gate_current(&mut self, cx: &gpui::App) {
        let connection = &self.connection;
        let cache = self.root.read_with(cx, |root, _| match &self.gate {
            Some(cache) if root.process_list_gate_current(connection, cache) => None,
            _ => Some(root.process_list_gate_cache(connection)),
        });
        if let Ok(Some(cache)) = cache {
            self.subtitle = format!("{} \u{00B7} {}", cache.name().unwrap_or(tstatic!("process_list.the_connection")), self.engine.label).into();
            self.gate = Some(cache);
        }
    }

    #[cfg(test)]
    pub(in crate::app) fn snapshot(&self, cx: &gpui::App) -> Snapshot {
        let table = self.table.read(cx);
        let delegate = table.delegate();
        let read_only = self.root.read_with(cx, |root, _| root.process_list_action_gate(&self.connection).read_only).ok().flatten();
        Snapshot {
            cancel_enabled: self.refusal(ActionKind::Cancel, &read_only).is_none(),
            kill_enabled: self.refusal(ActionKind::Kill, &read_only).is_none(),
            keys: delegate.shown.iter().map(|at| self.rows[*at].key()).collect(),
            total: self.rows.len(),
            cells: delegate.shown.iter().map(|at| self.rows[*at].cells.iter().map(|cell| cell.to_string()).collect()).collect(),
            loading: self.loading,
            error: self.error.clone(),
            notice: self.notice.clone(),
            selected: self.selected_row().map(ProcessRow::key),
            interval: self.interval,
            timer_running: self.timer.is_some(),
            hide_idle: self.hide_idle,
            tree: self.tree,
            empty: delegate.empty.to_string(),
            depths: delegate.depths.clone(),
            cycle: self.cycle,
            waits_error: self.waits_error.clone(),
            blocker: self.blocker().map(|(at, kind)| (self.rows[at].key(), kind == ActionKind::Kill)),
            blocker_enabled: self.blocker().is_some_and(|(at, kind)| self.refusal_on(kind, self.rows.get(at), &read_only).is_none()),
            locks_open: self.locks_open,
            locks_loading: self.locks.loading,
            locks_of: self.locks.key.clone(),
            locks: self.locks.rows.iter().map(|row| row.iter().map(|cell| cell.to_string()).collect()).collect(),
            locks_error: self.locks.error.clone(),
            locks_partial: self.locks.partial,
        }
    }
}

/// What the tests read of a tab.
#[cfg(test)]
#[derive(Debug, Clone)]
pub(in crate::app) struct Snapshot {
    pub(in crate::app) keys: Vec<String>,
    pub(in crate::app) total: usize,
    pub(in crate::app) cells: Vec<Vec<String>>,
    pub(in crate::app) loading: bool,
    pub(in crate::app) error: Option<String>,
    pub(in crate::app) notice: Option<(String, bool)>,
    pub(in crate::app) selected: Option<String>,
    pub(in crate::app) interval: Option<u64>,
    pub(in crate::app) timer_running: bool,
    pub(in crate::app) hide_idle: bool,
    pub(in crate::app) tree: bool,
    /// What the table says when it has no row.
    pub(in crate::app) empty: String,
    /// How deep each shown row is in the blocking tree (empty while the list is flat).
    pub(in crate::app) depths: Vec<u16>,
    pub(in crate::app) cycle: bool,
    /// Why the lock waits could not be read.
    pub(in crate::app) waits_error: Option<String>,
    /// Kill Blocker: the session it targets and whether it ends it (else it cancels its statement); `None`: not offered.
    pub(in crate::app) blocker: Option<(String, bool)>,
    pub(in crate::app) blocker_enabled: bool,
    pub(in crate::app) locks_open: bool,
    pub(in crate::app) locks_loading: bool,
    /// The session the Locks pane is about.
    pub(in crate::app) locks_of: Option<String>,
    pub(in crate::app) locks: Vec<Vec<String>>,
    pub(in crate::app) locks_error: Option<String>,
    pub(in crate::app) locks_partial: bool,
    /// Whether the two buttons are enabled for the selected row.
    pub(in crate::app) cancel_enabled: bool,
    pub(in crate::app) kill_enabled: bool,
}

impl Drop for ProcessListView {
    /// Closing the tab ends its session (off the UI thread) and, with the task, its clock.
    fn drop(&mut self) {
        self.release_sessions();
    }
}

impl ProcessListView {
    /// The Locks pane: the locks of the selected session (a few lines, so plain rows, not a table).
    fn render_locks(&self) -> impl IntoElement {
        let faint = |text: SharedString| div().px(px(12.0)).py(px(8.0)).text_size(px(12.0)).text_color(theme::text_muted()).child(text);
        let heading = self.selected_row().map_or_else(|| t!("process_list.locks").into_owned(), |row| format!("{} \u{00B7} {}", t!("process_list.locks"), row.summary));
        let lines = match (&self.locks.error, self.selected_row()) {
            (_, None) => faint(t!("process_list.select_a_session_to_see_its_locks").into_owned().into()).into_any_element(),
            (Some(error), _) => div()
                .debug_selector(|| "process-locks-error".into())
                .px(px(12.0))
                .py(px(8.0))
                .text_size(px(11.5))
                .text_color(theme::danger())
                .child(error.clone())
                .into_any_element(),
            (None, _) if !self.locks.loaded => faint(t!("process_list.reading").into_owned().into()).into_any_element(),
            (None, _) if self.locks.rows.is_empty() => faint(t!("process_list.no_locks").into_owned().into()).debug_selector(|| "process-locks-empty".into()).into_any_element(),
            (None, _) => {
                let cell = |text: SharedString, width: f32, color: gpui::Rgba| div().flex_basis(px(width)).flex_grow(1.0).flex_shrink(1.0).min_w_0().truncate().text_color(color).child(text);
                let header = div().flex().gap(px(10.0)).px(px(12.0)).py(px(4.0)).border_b_1().border_color(theme::border()).children(
                    LOCK_COLUMNS.iter().map(|(title, width)| cell(SharedString::from(pl(title).into_owned()), *width, theme::text_muted())),
                );
                let rows = self.locks.rows.iter().enumerate().map(|(at, row)| {
                    // A lock the session waits for stands out from those it holds.
                    let color = if matches!(row[3].as_ref(), "false" | "WAIT" | "WAITING") { theme::warning() } else { theme::text() };
                    div()
                        .debug_selector(move || format!("process-locks-row-{at}"))
                        .flex()
                        .gap(px(10.0))
                        .px(px(12.0))
                        .py(px(2.0))
                        .children(row.iter().zip(LOCK_COLUMNS.iter()).map(|(text, (_, width))| cell(text.clone(), *width, color)))
                });
                div().flex().flex_col().child(header).children(rows).into_any_element()
            }
        };
        div()
            .debug_selector(|| "process-locks-pane".into())
            .size_full()
            .flex()
            .flex_col()
            .border_t_1()
            .border_color(theme::border())
            .text_size(px(12.0))
            .child(div().flex_shrink_0().px(px(12.0)).py(px(4.0)).text_size(px(11.5)).text_color(theme::text_muted()).child(heading))
            .children(self.locks.partial.then(|| {
                div()
                    .debug_selector(|| "process-locks-note".into())
                    .flex_shrink_0()
                    .px(px(12.0))
                    .pb(px(4.0))
                    .text_size(px(11.0))
                    .text_color(theme::text_muted())
                    .child(t!("process_list.innodb_locks_waits_only"))
            }))
            .child(div().id("process-locks-lines").flex_1().min_h_0().overflow_y_scroll().child(lines))
    }
}

impl Render for ProcessListView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.resume(window, cx);
        let tab_id = self.tab_id;
        self.keep_gate_current(cx);
        let gate_read_only = self.gate.as_ref().and_then(|cache| cache.gate.read_only.clone());
        let button = |kind: ActionKind, id: &'static str, icon: &'static str, cx: &mut Context<Self>| {
            let action = self.engine.action(kind);
            let refusal = self.refusal(kind, &gate_read_only);
            Button::new((id, tab_id))
                .debug_selector(move || id.to_owned())
                .label(action.map_or(if kind == ActionKind::Kill { t!("process_list.kill_session") } else { t!("process_list.cancel_query") }, |action| pl(action.label)))
                .icon(Icon::empty().path(icon).size(px(12.0)))
                .compact()
                .disabled(refusal.is_some())
                .when_some(refusal.filter(|_| action.is_none() || gate_read_only.is_some()), |this, reason| this.tooltip(reason))
                .on_click(cx.listener(move |this, _, window, cx| this.ask(kind, window, cx)))
        };
        let subtitle = self.subtitle.clone();
        let count = if self.loading && !self.loaded {
            t!("process_list.reading").into_owned()
        } else {
            let showing = self.table.read(cx).delegate().shown.len();
            t!("process_list.showing_of", p1 = showing, p2 = self.rows.len()).into_owned()
        };
        // An action the engine has no way to do (no cancel on Db2, Redis and SQL Server, no kill on MongoDB and ClickHouse)
        // is not offered at all, rather than shown disabled.
        let cancel = self.engine.cancel.is_some().then(|| button(ActionKind::Cancel, "process-list-cancel", "icons/circle-x.svg", cx));
        let kill = self.engine.kill.is_some().then(|| button(ActionKind::Kill, "process-list-kill", "icons/trash.svg", cx));
        // Kill Blocker: offered while the selected session waits and its wait ends at a session of the list.
        let blocker = self.blocker().map(|(at, kind)| {
            let refusal = self.refusal_on(kind, self.rows.get(at), &gate_read_only);
            Button::new(("process-list-kill-blocker", tab_id))
                .debug_selector(|| "process-list-kill-blocker".into())
                .label(t!("process_list.kill_blocker", id = self.rows[at].key()).into_owned())
                .icon(Icon::empty().path("icons/trash.svg").size(px(12.0)))
                .compact()
                .disabled(refusal.is_some())
                .when_some(refusal.filter(|_| gate_read_only.is_some()), |this, reason| this.tooltip(reason))
                .on_click(cx.listener(|this, _, window, cx| this.ask_blocker(window, cx)))
        });
        let footer_note = |text: String, selector: &'static str| {
            div().debug_selector(move || selector.into()).px(px(12.0)).py(px(4.0)).text_size(px(11.5)).text_color(theme::warning()).child(text)
        };
        let footer = (self.waits_error.is_some() || self.cycle).then(|| {
            div()
                .flex_shrink_0()
                .border_t_1()
                .border_color(theme::border())
                .children(self.waits_error.as_ref().map(|error| footer_note(t!("process_list.lock_waits_unavailable", error = error.as_str()).into_owned(), "process-list-lock-waits-error")))
                .children(self.cycle.then(|| footer_note(t!("process_list.deadlock_cycle").into_owned(), "process-list-deadlock")))
        });
        let table = div().debug_selector(|| "process-list-table".into()).size_full().min_h_0().child(DataTable::new(&self.table).stripe(true));
        let body = if self.locks_open && self.engine.locks.is_some() {
            v_resizable(("process-locks-split", tab_id))
                .child(resizable_panel().size_range(px(120.0)..gpui::Pixels::MAX).child(table))
                .child(resizable_panel().size(px(220.0)).size_range(px(90.0)..px(640.0)).child(self.render_locks()))
                .into_any_element()
        } else {
            table.into_any_element()
        };
        let message = self.error.clone().map(|error| (error, "process-list-error")).or_else(|| self.notice.clone().filter(|(_, failed)| *failed).map(|(text, _)| (text, "process-list-error")));
        let info = self.notice.clone().filter(|(_, failed)| !*failed).map(|(text, _)| text);
        div()
            .id(("process-list-view", tab_id))
            .debug_selector(|| "process-list-view".into())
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
                    .child(Icon::empty().path("icons/list-checks.svg").size(px(16.0)).text_color(theme::accent()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(div().debug_selector(|| "process-list-title".into()).truncate().text_size(px(13.0)).child(t!("process_list.process_list")))
                            .child(div().debug_selector(|| "process-list-subtitle".into()).truncate().text_size(px(11.0)).text_color(theme::text_muted()).child(subtitle)),
                    )
                    .children(cancel)
                    .children(kill)
                    .children(blocker),
            )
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
                        Button::new(("process-list-refresh", tab_id))
                            .debug_selector(|| "process-list-refresh".into())
                            .icon(Icon::empty().path("icons/refresh-cw.svg").size(px(12.0)))
                            .tooltip(t!("process_list.refresh"))
                            .compact()
                            .ghost()
                            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                    )
                    .child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(t!("process_list.auto_refresh")))
                    .child(div().debug_selector(|| "process-list-interval".into()).w(px(90.0)).child(Select::new(&self.interval_select).small().w_full()))
                    .child(div().debug_selector(|| "process-list-hide-idle".into()).child(
                        Checkbox::new(("process-list-hide-idle-box", tab_id)).label(ts!("process_list.hide_idle")).checked(self.hide_idle).on_click(cx.listener(|this, checked: &bool, _, cx| {
                            this.hide_idle = *checked;
                            this.apply_view(cx);
                        })),
                    ))
                    .children(self.engine.blocking().then(|| {
                        div().debug_selector(|| "process-list-tree".into()).child(
                            Checkbox::new(("process-list-tree-box", tab_id))
                                .label(ts!("process_list.blocking_tree"))
                                .checked(self.tree)
                                .on_click(cx.listener(|this, checked: &bool, _, cx| this.set_tree(*checked, cx))),
                        )
                    }))
                    .children(self.engine.locks.is_some().then(|| {
                        div().debug_selector(|| "process-list-locks".into()).child(
                            Checkbox::new(("process-list-locks-box", tab_id))
                                .label(ts!("process_list.locks"))
                                .checked(self.locks_open)
                                .on_click(cx.listener(|this, checked: &bool, _, cx| this.set_locks_open(*checked, cx))),
                        )
                    }))
                    .child(div().debug_selector(|| "process-list-filter".into()).flex_1().min_w_0().child(Input::new(&self.filter).small()))
                    .child(div().debug_selector(|| "process-list-count".into()).text_size(px(11.0)).text_color(theme::text_muted()).child(count)),
            )
            .children(message.map(|(text, selector)| {
                div()
                    .debug_selector(move || selector.into())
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
                    .children(self.timed_out.then(|| retry_button(("process-list-retry", tab_id), "process-list-retry").on_click(cx.listener(|this, _, _, cx| this.refresh(cx)))))
            }))
            .children(info.map(|text| {
                div()
                    .debug_selector(|| "process-list-notice".into())
                    .flex_shrink_0()
                    .px(px(12.0))
                    .py(px(6.0))
                    .border_b_1()
                    .border_color(theme::border())
                    .text_size(px(11.5))
                    .text_color(theme::text_muted())
                    .child(text)
            }))
            .child(div().flex_1().min_h_0().child(body))
            .children(footer)
    }
}
