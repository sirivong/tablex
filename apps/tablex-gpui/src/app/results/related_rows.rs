//! "Related rows" at the bottom of the Row tab of a table-data tab: the rows the selected row's foreign keys point at (no query,
//! the key is in the row) and the tables that hold rows pointing at it, each with a count. A click opens those rows as the cell
//! menu's "Open Referenced Row" / "Show Referencing Rows" do (`fk_nav`), virtual foreign keys included.
//!
//! **Counts.** Sent only while the section is drawn, [`DEBOUNCE`] after the selection stopped moving, off the UI thread, on a
//! session of their own (opened as Find Data opens its sessions: never a SQL tab's, read-only where the server has it, each
//! statement time-limited). A count stops at [`COUNT_CAP`] + 1 matches, which does not bound what is read: a rare key in a
//! big table without an index on it is still scanned, and the time limit is what ends it. A table and key columns that ran
//! into the limit are not counted again for other rows. Moving on cancels the statement in flight, and so does the section
//! leaving the screen (looked at with each answer and every [`WATCH`]). Answers are kept per statement (the table and the
//! key value are its text) until the tab's page is loaded again; the session is closed [`IDLE_CLOSE`] after the last one,
//! when the section goes and on Disconnect.
//!
//! On a Production connection nothing is counted by itself: the section's "Count" button counts the row on screen. An
//! in-memory database has no counts: a second session would open another, empty one.
//!
//! The values are the saved ones (staged edits are not in the grid's source); a row staged for insert has none.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::SharedString;

use super::super::*;
use super::fk_nav::{blocked_text, jump_filter, split_qualified, target, target_namespace, Blocked, Direction, FkJump, Part};
use crate::app::data_transfer::Namespace;
use crate::app::find_data::run::{FindSession, FindSource, SearchFail};
use crate::app::find_data::sql::TIMEOUT_SECS;
use crate::app::profile::sql::{probe, quoted_table};
use crate::app::structure_edit::apply::{sqlite_is_in_memory, ApplyControl};
use crate::grid::PageKey;
use crate::properties_model::LoadStatus;
use crate::sql_ddl::compare::qualifier_of;
use crate::sql_table::{BinaryLiteral, SqlDialect};
use engine_driver_api::sql::TableForeignKey;

/// The pause after the last selection change before the counts are sent.
pub(in crate::app) const DEBOUNCE: Duration = Duration::from_millis(250);
/// How often a run that has not answered looks whether its section is still on the screen.
pub(in crate::app) const WATCH: Duration = Duration::from_millis(200);
/// A session with nothing to count for this long is closed.
const IDLE_CLOSE: Duration = Duration::from_secs(30);
/// Counts above this are shown as "1000+": the statement stops reading one row past it.
pub(in crate::app) const COUNT_CAP: u64 = 1000;
/// The referencing lines listed (and counted) at most; the rest are one "and N more".
pub(in crate::app) const MAX_REFERENCING: usize = 50;

/// The capped count of the rows of `table` that hold the key. Written for the counting session, whose literals are the
/// kind's default (a MySQL session loses the `sql_mode` flags that change them), not for the tab's.
pub(in crate::app) fn count_sql(kind: ConnectionKind, qualifier: Option<&str>, table: &str, parts: &[Part]) -> Result<String, Blocked> {
    let filter = jump_filter(SqlDialect::for_kind(kind), BinaryLiteral::for_kind(kind), parts)?;
    let quoted = quoted_table(kind, qualifier, table).map_err(|_| Blocked::Unwritable)?;
    let sql = probe(kind, &format!("{quoted} WHERE {filter}"), COUNT_CAP + 1);
    // ClickHouse's time limit goes with the statement, as in Find Data.
    Ok(if kind == ConnectionKind::Clickhouse { format!("{sql} SETTINGS max_execution_time = {TIMEOUT_SECS}") } else { sql })
}

// ---- which counts are wanted, running and known (no GPUI) -----------------------------------------------------

/// A count the row on screen wants: its statement, and what it counts (the table and its key columns), by which a slow one
/// is remembered for the other rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) struct CountOf {
    pub(in crate::app) sql: String,
    pub(in crate::app) shape: String,
}

/// Why there is no count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) enum CountFail {
    /// It ran into the time limit.
    Slow,
    Failed(String),
}

/// The counts of one tab, by statement. A generation per wanted set: an answer or a timer of an older one is dropped.
#[derive(Default)]
pub(in crate::app) struct Counts {
    generation: u64,
    wanted: Vec<CountOf>,
    /// The wanted set is counted by itself (not on a Production connection).
    auto: bool,
    /// The wanted set is to be counted: by itself, or because the user asked.
    asked: bool,
    known: HashMap<String, u64>,
    /// Why a statement of the current set failed: asked again the next time a row wants it.
    failed: HashMap<String, String>,
    /// The shapes that ran into the time limit on this page.
    slow: HashSet<String>,
    running: Option<Arc<ApplyControl>>,
}

impl Counts {
    /// The row on screen wants `wanted`, counted by itself when `auto`. Answers the run to cancel (its row was left) and,
    /// when something has to be sent, the generation to start after the debounce.
    pub(in crate::app) fn want(&mut self, wanted: Vec<CountOf>, auto: bool) -> (Option<Arc<ApplyControl>>, Option<u64>) {
        if wanted == self.wanted && auto == self.auto {
            return (None, None);
        }
        let cancel = self.running.take();
        self.generation += 1;
        self.failed.clear();
        (self.wanted, self.auto, self.asked) = (wanted, auto, auto);
        let send = auto && self.wanted.iter().any(|count| self.lacks(count));
        (cancel, send.then_some(self.generation))
    }

    /// The count is not answered and is worth sending.
    fn lacks(&self, count: &CountOf) -> bool {
        !self.known.contains_key(&count.sql) && !self.failed.contains_key(&count.sql) && !self.slow.contains(&count.shape)
    }

    /// The statements of the wanted set to send, each once.
    fn missing(&self) -> Vec<String> {
        let mut missing: Vec<String> = Vec::new();
        for count in &self.wanted {
            if self.lacks(count) && !missing.contains(&count.sql) {
                missing.push(count.sql.clone());
            }
        }
        missing
    }

    /// There is something the user can ask to have counted.
    pub(in crate::app) fn can_ask(&self) -> bool {
        !self.asked && self.wanted.iter().any(|count| self.lacks(count))
    }

    /// The user asks for the wanted set: the generation to start at once.
    pub(in crate::app) fn ask(&mut self) -> Option<u64> {
        if !self.can_ask() {
            return None;
        }
        self.asked = true;
        self.generation += 1;
        Some(self.generation)
    }

    pub(in crate::app) fn asked(&self) -> bool {
        self.asked
    }

    /// The debounce of `generation` is over: what to send, unless the selection moved on.
    pub(in crate::app) fn begin(&mut self, generation: u64) -> Option<(Arc<ApplyControl>, Vec<String>)> {
        if generation != self.generation || !self.asked {
            return None;
        }
        let missing = self.missing();
        if missing.is_empty() {
            return None;
        }
        let control = Arc::new(ApplyControl::default());
        self.running = Some(control.clone());
        Some((control, missing))
    }

    /// An answer of the run of `generation`; `false`: it is stale and was dropped.
    pub(in crate::app) fn answer(&mut self, generation: u64, sql: String, answer: Result<u64, CountFail>) -> bool {
        if generation != self.generation {
            return false;
        }
        match answer {
            Ok(count) => {
                self.known.insert(sql, count);
            }
            Err(CountFail::Slow) => {
                let shapes = self.wanted.iter().filter(|count| count.sql == sql).map(|count| count.shape.clone());
                self.slow.extend(shapes);
            }
            Err(CountFail::Failed(message)) => {
                self.failed.insert(sql, message);
            }
        }
        true
    }

    /// The section is not shown: nothing is wanted (what is known stays). Answers the run to cancel.
    pub(in crate::app) fn stop(&mut self) -> Option<Arc<ApplyControl>> {
        self.generation += 1;
        self.wanted.clear();
        self.asked = false;
        self.running.take()
    }

    /// The tab's page was loaded again: what was counted, or was too slow to count, is no longer trusted.
    pub(in crate::app) fn forget(&mut self) -> Option<Arc<ApplyControl>> {
        self.known.clear();
        self.failed.clear();
        self.slow.clear();
        self.stop()
    }

    /// `None`: not counted (yet).
    pub(in crate::app) fn get(&self, count: &CountOf) -> Option<Result<u64, CountFail>> {
        if let Some(known) = self.known.get(&count.sql) {
            return Some(Ok(*known));
        }
        if self.slow.contains(&count.shape) {
            return Some(Err(CountFail::Slow));
        }
        self.failed.get(&count.sql).map(|message| Err(CountFail::Failed(message.clone())))
    }
}

/// A driver cancel is a round trip: not on the UI thread.
fn cancel_off_thread(control: Option<Arc<ApplyControl>>) {
    if let Some(control) = control {
        std::thread::spawn(move || control.cancel());
    }
}

// ---- the session ----------------------------------------------------------------------------------------------

/// What an open counting session is good for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) struct SessionKey {
    pub(in crate::app) connection: String,
    /// The app's session of the connection: a reconnect opens a new one.
    pub(in crate::app) generation: u64,
    pub(in crate::app) database: String,
}

/// The counting session of a tab, kept from one row to the next. Only the counting thread locks it.
#[derive(Default)]
pub(in crate::app) struct Slot {
    /// The app let go of it: nothing more is opened or sent on it, and a session that is still connecting is dropped.
    closed: AtomicBool,
    session: Mutex<Option<(SessionKey, Box<dyn FindSession>)>>,
}

pub(in crate::app) type SessionSlot = Arc<Slot>;

impl Slot {
    pub(in crate::app) fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    fn closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
}

/// Sends `statements` one after another on the slot's session (opened when there is none for `key`), telling `send` each
/// count as it arrives; `send` answers whether to go on. Blocking: call it off the UI thread.
pub(in crate::app) fn run_counts(
    slot: &Slot,
    key: SessionKey,
    open: impl FnOnce() -> Result<Box<dyn FindSession>, String>,
    statements: Vec<String>,
    control: &ApplyControl,
    send: &dyn Fn(String, Result<u64, CountFail>) -> bool,
) {
    // A run that was cancelled returns within its statement; this one waits for it here, off the UI thread.
    let mut held = slot.session.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if control.is_cancelled() || slot.closed() {
        return;
    }
    if held.as_ref().is_none_or(|(open_for, _)| *open_for != key) {
        match open() {
            // Let go of while it connected: dropped here, which disconnects it.
            Ok(_) if slot.closed() => return,
            Ok(session) => *held = Some((key, session)),
            Err(message) => {
                for sql in statements {
                    if !send(sql, Err(CountFail::Failed(message.clone()))) {
                        break;
                    }
                }
                return;
            }
        }
    }
    let Some((_, session)) = held.as_mut() else { return };
    let (mut answered, mut failed) = (false, false);
    for sql in statements {
        if control.is_cancelled() || slot.closed() {
            break;
        }
        let answer = match session.search("", &sql, control, Duration::from_secs(TIMEOUT_SECS)) {
            Ok(rows) => {
                answered = true;
                let count = rows.first().and_then(|row| row.first()).and_then(Option::as_deref).and_then(|text| text.trim().parse().ok());
                count.ok_or_else(|| CountFail::Failed(t!("grid.related_rows_no_count").into_owned()))
            }
            Err(SearchFail::Cancelled) => break,
            // A lost network ends in the same time-out as a slow table, so this counts as a failure below.
            Err(SearchFail::TimedOut) => {
                failed = true;
                Err(CountFail::Slow)
            }
            Err(SearchFail::Failed(message)) => {
                failed = true;
                Err(CountFail::Failed(message))
            }
        };
        if !send(sql, answer) {
            break;
        }
    }
    // A session on which nothing worked may be a dead one: the next row opens a new one.
    if failed && !answered {
        *held = None;
    }
}

/// A run in flight: its answers, the word that lets it send the next statement, and the task that sends them.
struct CountRun {
    answers: smol::channel::Receiver<(String, Result<u64, CountFail>)>,
    go: smol::channel::Sender<()>,
    work: gpui::Task<()>,
}

// ---- the tab's section ------------------------------------------------------------------------------------------

/// One line: a key of the row, followed.
pub(in crate::app) struct Line {
    pub(in crate::app) direction: Direction,
    pub(in crate::app) table: SharedString,
    /// `id = 2129` for the row a key points at.
    pub(in crate::app) key: SharedString,
    pub(in crate::app) jump: Result<FkJump, Blocked>,
    /// The count of a referencing table (none for a referenced row, when the key cannot be followed, or in memory).
    pub(in crate::app) count: Option<CountOf>,
}

pub(in crate::app) enum Section {
    /// One quiet line: the keys are loading or cannot be read, or the row is not saved yet.
    Note(SharedString),
    /// The lines, and how many more referencing keys there are than are listed.
    Lines(Vec<Line>, usize),
}

/// The row the section was built for.
#[derive(PartialEq)]
struct Shown {
    /// The row of the loaded page (staged rows not counted), and whether it is a staged one itself.
    row: usize,
    staged: bool,
    keys: u64,
    status: LoadStatus,
    production: bool,
}

#[derive(Default)]
pub(in crate::app) struct RelatedRows {
    shown: Option<Shown>,
    /// The page the counts were read beside.
    page: Option<PageKey<GridContentSource>>,
    pub(in crate::app) section: Option<Section>,
    pub(in crate::app) counts: Counts,
    session: SessionSlot,
    /// The debounce, the answers of the run and the idle close; replacing it drops them.
    task: Option<gpui::Task<()>>,
}

impl RelatedRows {
    /// Builds the section again at the next draw (the keys changed).
    pub(in crate::app) fn invalidate(&mut self) {
        self.shown = None;
    }

    /// Lets go of the session: disconnecting is a round trip, so it happens off the UI thread.
    fn close_session(&mut self) {
        let slot = std::mem::take(&mut self.session);
        slot.close();
        if Arc::strong_count(&slot) == 1 && slot.session.try_lock().is_ok_and(|held| held.is_none()) {
            return;
        }
        std::thread::spawn(move || drop(slot));
    }

    /// Everything goes but what is known: nothing is shown, pending or running, and no session stays.
    fn release(&mut self) {
        self.shown = None;
        self.section = None;
        cancel_off_thread(self.counts.stop());
        self.task = None;
        self.close_session();
    }

    /// What the right end of `line` says, and whether it is a failure.
    pub(in crate::app) fn status(&self, line: &Line) -> (SharedString, bool) {
        if let Err(blocked) = &line.jump {
            return (blocked_text(blocked).unwrap_or_default(), false);
        }
        let Some(count) = &line.count else { return (SharedString::default(), false) };
        match self.counts.get(count) {
            None if !self.counts.asked() => (SharedString::default(), false),
            None => (t!("grid.related_rows_counting").into_owned().into(), false),
            Some(Ok(1)) => (t!("grid.related_rows_one").into_owned().into(), false),
            Some(Ok(count)) if count > COUNT_CAP => (t!("grid.related_rows_many", count = format!("{COUNT_CAP}+")).into_owned().into(), false),
            Some(Ok(count)) => (t!("grid.related_rows_many", count = count).into_owned().into(), false),
            Some(Err(CountFail::Slow)) => (t!("grid.related_rows_slow", seconds = TIMEOUT_SECS).into_owned().into(), false),
            Some(Err(CountFail::Failed(message))) => (message.into(), true),
        }
    }
}

impl Drop for RelatedRows {
    fn drop(&mut self) {
        cancel_off_thread(self.counts.stop());
        self.close_session();
    }
}

/// A value on one short line.
fn short(value: &str) -> String {
    const MAX: usize = 60;
    let mut text: String = value.chars().take(MAX).map(|c| if c.is_control() { ' ' } else { c }).collect();
    if value.chars().nth(MAX).is_some() {
        text.push('…');
    }
    text
}

impl AppRoot {
    /// The row the Row tab of `tab_id` describes, when it can have related rows.
    fn related_rows_row(&self, tab_id: u64) -> Option<usize> {
        let tab = self.workspace.tab(tab_id).filter(|tab| tab.query_mode.is_table_data())?;
        let state = self.tab_cell_detail(tab_id)?;
        let connection = &tab.connection_id;
        // The counts run on Find Data's sessions, so the kinds it does not support have no section: MongoDB, Redis and NATS
        // have no tables of this sort, and Cassandra, Elasticsearch, Kafka and DynamoDB no foreign keys. ClickHouse and Trino have none
        // of their own either (their drivers report empty lists): they show a section for virtual keys only.
        let open = state.open && state.tab == CellDetailTab::Row && self.find_data_connected(connection) && self.sessions.is_connected(connection);
        if !(open && self.find_data_supported(connection)) {
            return None;
        }
        state.target.map(|target| target.row).filter(|row| *row < self.grid(tab_id).row_count())
    }

    /// The Row tab of `tab_id` is on the screen (it may have left it while the debounce ran).
    fn related_rows_on_screen(&self, tab_id: u64) -> bool {
        let shown = |wanted: u64| self.visible_tab_ids().into_iter().any(|id| id == wanted || self.results_source(id) == Some(wanted));
        match self.tab_cell_detail(tab_id).map(|state| state.placement) {
            Some(CellDetailPlacement::Window) => self.cell_detail_in_window(tab_id),
            Some(CellDetailPlacement::Tab) => self.cell_detail_host(tab_id).is_some_and(shown),
            _ => self.results_window(tab_id).is_some() || shown(tab_id),
        }
    }

    /// Runs when the panel of `tab_id` is drawn: builds the section for the row it shows (nothing to do while that row, its page
    /// and its keys are the same) and has the counts it lacks sent after the debounce.
    pub(in crate::app) fn sync_related_rows(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(row) = self.related_rows_row(tab_id) else { return self.hide_related_rows(tab_id) };
        let production = self.workspace.tab(tab_id).and_then(|tab| self.connection_type_of(&tab.connection_id)).is_some_and(|ty| ty.is_production());
        let grid = self.grid(tab_id);
        let Some(runtime) = self.workspace.runtime(tab_id) else { return };
        let props = &runtime.columns_panel.props;
        let shown = Shown { row: row - grid.staged_before(row), staged: grid.is_staged_row(row), keys: props.revision, status: props.status.clone(), production };
        let related = &self.view(tab_id).detail_ui.related;
        let same_page = related.page.as_ref().is_some_and(|page| page.is(grid));
        if same_page && related.shown.as_ref() == Some(&shown) {
            return;
        }
        let page = grid.page_key();
        let section = self.related_section(tab_id, row);
        let wanted = match &section {
            Some(Section::Lines(lines, _)) => lines.iter().filter_map(|line| line.count.clone()).collect(),
            _ => Vec::new(),
        };
        let related = &mut self.view_mut(tab_id).detail_ui.related;
        if !same_page {
            cancel_off_thread(related.counts.forget());
        }
        (related.page, related.shown, related.section) = (Some(page), Some(shown), section);
        let (cancel, generation) = related.counts.want(wanted, !production);
        cancel_off_thread(cancel);
        if let Some(generation) = generation {
            let task = self.spawn_related_counts(tab_id, generation, DEBOUNCE, cx);
            self.view_mut(tab_id).detail_ui.related.task = Some(task);
        }
    }

    /// The "Count" button: counts the row on screen once (a Production connection).
    fn count_related_rows(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(generation) = self.view_mut(tab_id).detail_ui.related.counts.ask() else { return };
        let task = self.spawn_related_counts(tab_id, generation, Duration::ZERO, cx);
        self.view_mut(tab_id).detail_ui.related.task = Some(task);
        self.notify_tab(tab_id, cx);
    }

    /// Waits `delay`, runs the counts of `generation`, then closes the session when nothing follows.
    fn spawn_related_counts(&mut self, tab_id: u64, generation: u64, delay: Duration, cx: &mut Context<Self>) -> gpui::Task<()> {
        cx.spawn(async move |this, cx| {
            if !delay.is_zero() {
                cx.background_executor().timer(delay).await;
            }
            // Nothing to send (the row was left): a session kept from an earlier row still gets its idle close.
            if let Some(CountRun { answers, go, work }) = this.update(cx, |this, cx| this.start_related_counts(tab_id, generation, cx)).ok().flatten() {
                loop {
                    let tick = cx.background_executor().timer(WATCH);
                    let next = smol::future::or(async { Some(answers.recv().await) }, async {
                        tick.await;
                        None
                    });
                    let answer = match next.await {
                        Some(Ok(answer)) => Some(answer),
                        // The run is over.
                        Some(Err(_)) => break,
                        None => None,
                    };
                    let waiting = answer.is_some();
                    let shown = this.update(cx, |this, cx| this.watch_related_counts(tab_id, generation, answer, cx)).unwrap_or(false);
                    if !shown || (waiting && go.try_send(()).is_err()) {
                        break;
                    }
                }
                // Without its word the run sends nothing more.
                drop((answers, go));
                work.await;
            }
            cx.background_executor().timer(IDLE_CLOSE).await;
            let _ = this.update(cx, |this, _| {
                if let Some(view) = this.tab_views.get_mut(&tab_id) {
                    view.detail_ui.related.close_session();
                }
            });
        })
    }

    /// Takes an answer (or a tick) of a run: `false` when the section left the screen, which stops it.
    fn watch_related_counts(&mut self, tab_id: u64, generation: u64, answer: Option<(String, Result<u64, CountFail>)>, cx: &mut Context<Self>) -> bool {
        if let Some((sql, answer)) = answer {
            if self.tab_views.get_mut(&tab_id).is_some_and(|view| view.detail_ui.related.counts.answer(generation, sql, answer)) {
                self.notify_tab(tab_id, cx);
            }
        }
        let shown = self.related_rows_row(tab_id).is_some() && self.related_rows_on_screen(tab_id);
        if !shown {
            self.hide_related_rows(tab_id);
        }
        shown
    }

    /// The section is not drawn: no statement is sent or left running and the session goes; the counts stay.
    fn hide_related_rows(&mut self, tab_id: u64) {
        let Some(view) = self.tab_views.get_mut(&tab_id) else { return };
        let related = &mut view.detail_ui.related;
        // Most draws have nothing to let go of.
        if related.shown.take().is_none() && related.section.is_none() {
            return;
        }
        related.section = None;
        cancel_off_thread(related.counts.stop());
        related.close_session();
    }

    /// Disconnect (and reconnect): the connection's tabs drop what is pending, running and open for their counts.
    pub(in crate::app) fn related_rows_connection_released(&mut self, connection: &str) {
        for tab in self.workspace.tabs().iter().filter(|tab| tab.connection_id == connection) {
            if let Some(view) = self.tab_views.get_mut(&tab.id) {
                view.detail_ui.related.release();
            }
        }
    }

    /// Sends what the run of `generation` still wants, unless the selection moved on or the section left the screen.
    fn start_related_counts(&mut self, tab_id: u64, generation: u64, cx: &mut Context<Self>) -> Option<CountRun> {
        if self.related_rows_row(tab_id).is_none() || !self.related_rows_on_screen(tab_id) {
            self.hide_related_rows(tab_id);
            return None;
        }
        let tab = self.workspace.tab(tab_id)?;
        let kind = self.saved_connections.iter().find(|saved| saved.matches_id(&tab.connection_id))?.kind;
        let namespace = Namespace { connection: tab.connection_id.clone(), database: tab.database.clone(), schema: tab.schema.clone().unwrap_or_default() };
        let key = SessionKey {
            connection: tab.connection_id.clone(),
            generation: self.driver_runtime.connection_ids.get(&tab.connection_id).copied().unwrap_or(0),
            database: tab.database.clone(),
        };
        let source: Result<FindSource, String> = self.find_data_source(&namespace.connection);
        let related = &mut self.view_mut(tab_id).detail_ui.related;
        let (control, statements) = related.counts.begin(generation)?;
        let slot = related.session.clone();
        let (sender, answers) = smol::channel::unbounded();
        let (go, wait) = smol::channel::unbounded::<()>();
        let work = cx.background_executor().spawn(async move {
            smol::unblock(move || {
                let open = || source?.open_limited(&namespace, kind, TIMEOUT_SECS);
                // The next statement waits for the app to have looked at this answer and at the screen.
                run_counts(&slot, key, open, statements, &control, &|sql, answer| sender.send_blocking((sql, answer)).is_ok() && wait.recv_blocking().is_ok())
            })
            .await
        });
        Some(CountRun { answers, go, work })
    }

    /// The section of display row `row`; `None`: the table has no foreign key in either direction.
    fn related_section(&self, tab_id: u64, row: usize) -> Option<Section> {
        let tab = self.workspace.tab(tab_id)?;
        let props = &self.workspace.runtime(tab_id)?.columns_panel.props;
        let Some(data) = props.data.as_deref() else {
            return match &props.status {
                LoadStatus::Loading => Some(Section::Note(t!("grid.fk_loading").into_owned().into())),
                LoadStatus::Failed(error) => Some(Section::Note(error.clone().into())),
                _ => None,
            };
        };
        let saved = self.saved_connections.iter().find(|saved| saved.matches_id(&tab.connection_id))?;
        let kind = saved.kind;
        // A second session of an in-memory database is another, empty one: the lines are there, without counts.
        let countable = !(kind.is_file_database() && sqlite_is_in_memory(&saved.uri));
        let from = Namespace { connection: tab.connection_id.clone(), database: tab.database.clone(), schema: tab.schema.clone().unwrap_or_default() };
        // Whether a key's `name` is the tab's own table.
        let own = |name: &str| {
            let (qualifier, table) = split_qualified(name);
            table == tab.collection && target_namespace(&from, Some(kind), qualifier) == from
        };
        let (virtual_leaving, virtual_reaching) = self.tab_virtual_foreign_keys(tab);
        let leaving: Vec<&TableForeignKey> = data.foreign_keys.iter().flatten().chain(&virtual_leaving).collect();
        let mut reaching: Vec<&TableForeignKey> = data.references.iter().flatten().chain(&virtual_reaching).collect();
        // MySQL and MariaDB leave a table's references to itself out of `references` (they are among its own keys).
        for fk in leaving.iter().filter(|fk| own(&fk.referenced_table)) {
            if !reaching.iter().any(|other| own(&other.table) && other.columns == fk.columns && other.referenced_columns == fk.referenced_columns) {
                reaching.push(fk);
            }
        }
        if leaving.is_empty() && reaching.is_empty() {
            return None;
        }
        if self.grid(tab_id).is_staged_row(row) {
            return Some(Section::Note(t!("grid.related_rows_unsaved").into_owned().into()));
        }
        let follow = self.fk_follow(tab, data, row);
        let line = |direction: Direction, fk: &TableForeignKey, peers: &[&TableForeignKey]| {
            let target_name = target(direction, fk).0;
            let (qualifier, table) = split_qualified(target_name);
            let mut label = if target_namespace(&from, Some(kind), qualifier) == from { table.to_owned() } else { target_name.to_owned() };
            // Two keys to (or from) one table are told apart by their columns.
            if peers.iter().filter(|other| target(direction, other).0 == target_name).count() > 1 {
                label = format!("{label} ({})", fk.columns.join(", "));
            }
            let (jump, key, count) = match follow(direction, fk) {
                Ok((jump, parts)) if direction == Direction::Referenced => {
                    let key = parts.iter().map(|part| format!("{} = {}", part.column, short(part.value.as_deref().unwrap_or_default()))).collect::<Vec<_>>().join(", ");
                    (Ok(jump), key, None)
                }
                Ok((jump, parts)) if countable => match count_sql(kind, qualifier_of(kind, &jump.namespace.database, &jump.namespace.schema).as_deref(), &jump.table, &parts) {
                    Ok(sql) => {
                        let columns = parts.iter().map(|part| part.column.as_str()).collect::<Vec<_>>().join(",");
                        let shape = format!("{}\u{1f}{}\u{1f}{}\u{1f}{columns}", jump.namespace.database, jump.namespace.schema, jump.table);
                        (Ok(jump), String::new(), Some(CountOf { sql, shape }))
                    }
                    Err(blocked) => (Err(blocked), String::new(), None),
                },
                Ok((jump, _)) => (Ok(jump), String::new(), None),
                Err(blocked) => (Err(blocked), String::new(), None),
            };
            Line { direction, table: label.into(), key: key.into(), jump, count }
        };
        let lines = leaving
            .iter()
            .map(|fk| line(Direction::Referenced, fk, &leaving))
            .chain(reaching.iter().take(MAX_REFERENCING).map(|fk| line(Direction::Referencing, fk, &reaching)))
            .collect();
        Some(Section::Lines(lines, reaching.len().saturating_sub(MAX_REFERENCING)))
    }

    /// Opens the rows of a line. From a panel in a window of its own, the app's window does it and comes forward.
    fn open_related_rows(&mut self, tab_id: u64, jump: FkJump, window: &mut Window, cx: &mut Context<Self>) {
        if !self.cell_detail_in_window(tab_id) {
            return self.open_found_row(&jump.namespace, &jump.table, &jump.filter, window, cx);
        }
        cx.defer(move |cx| {
            let Some((handle, app)) = crate::app::menus::app_window(cx) else { return };
            let _ = handle.update(cx, |_, window, cx| {
                window.activate_window();
                app.update(cx, |this, cx| this.open_found_row(&jump.namespace, &jump.table, &jump.filter, window, cx));
            });
        });
    }

    /// The section under the row, when there is one.
    pub(in crate::app) fn render_related_rows(&self, tab_id: u64, cx: &mut Context<Self>) -> Option<AnyElement> {
        let related = &self.view(tab_id).detail_ui.related;
        let section = related.section.as_ref()?;
        let note = |text: SharedString| div().debug_selector(|| "related-rows-note".into()).px(px(8.0)).py(px(3.0)).text_color(theme::text_muted()).child(text);
        let mut body: Vec<AnyElement> = match section {
            Section::Note(text) => vec![note(text.clone()).into_any_element()],
            Section::Lines(lines, _) => lines
                .iter()
                .enumerate()
                .map(|(index, line)| {
                    let (status, failed) = related.status(line);
                    let icon = match line.direction {
                        Direction::Referenced => "icons/link.svg",
                        Direction::Referencing => "icons/table-2.svg",
                    };
                    let jump = line.jump.clone().ok();
                    Button::new(("related-row", index))
                        .debug_selector(move || format!("related-row-{index}"))
                        .ghost()
                        .small()
                        .compact()
                        .w_full()
                        .flex_shrink_0()
                        .disabled(jump.is_none())
                        .when(failed, |this| this.tooltip(status.clone()))
                        .child(
                            div()
                                .w_full()
                                .min_w_0()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(Icon::empty().path(icon).size(px(13.0)).text_color(theme::text_muted()).flex_shrink_0())
                                .child(div().min_w_0().truncate().text_color(theme::text()).child(line.table.clone()))
                                .child(div().flex_1().min_w_0().truncate().text_color(theme::text_muted()).child(line.key.clone()))
                                .child(div().min_w_0().max_w(gpui::relative(0.6)).truncate().text_color(if failed { theme::danger() } else { theme::text_muted() }).child(status)),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if let Some(jump) = &jump {
                                this.open_related_rows(tab_id, jump.clone(), window, cx);
                            }
                        }))
                        .into_any_element()
                })
                .collect(),
        };
        if let Section::Lines(_, more @ 1..) = section {
            body.push(note(t!("grid.related_rows_more", count = more).into_owned().into()).debug_selector(|| "related-rows-more".into()).into_any_element());
        }
        let count = related.counts.can_ask().then(|| {
            Button::new(("related-rows-count", tab_id))
                .debug_selector(|| "related-rows-count".into())
                .label(t!("grid.related_rows_count").into_owned())
                .ghost()
                .xsmall()
                .on_click(cx.listener(move |this, _, _, cx| this.count_related_rows(tab_id, cx)))
        });
        Some(
            div()
                .id(("related-rows", tab_id))
                .debug_selector(|| "related-rows".into())
                .flex_shrink_0()
                .max_h(gpui::relative(0.5))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .px(px(4.0))
                .pt(px(6.0))
                .border_t_1()
                .border_color(theme::border())
                .font_family("Inter")
                .text_size(px(11.0))
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .px(px(8.0))
                        .pb(px(2.0))
                        .child(div().flex_1().text_color(theme::text_muted()).child(t!("grid.related_rows")))
                        .children(count),
                )
                .children(body)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::structure_edit::apply::ApplyControl;
    use engine_driver_api::sql::TableColumn;

    fn part(column: &str, data_type: &str, value: Option<&str>) -> Part {
        Part { column: column.into(), data_type: data_type.into(), value: value.map(str::to_owned) }
    }

    #[test]
    fn the_count_stops_one_match_past_the_cap_in_the_dialect_of_the_kind() {
        let parts = [part("order_id", "bigint", Some("10")), part("note", "text", Some("it's"))];
        let sql = |kind, qualifier| count_sql(kind, qualifier, "lines", &parts).unwrap();
        for kind in [ConnectionKind::Postgres, ConnectionKind::Duckdb, ConnectionKind::Trino] {
            assert_eq!(sql(kind, Some("s")), r#"SELECT COUNT(*) FROM (SELECT 1 AS tx_one FROM "s"."lines" WHERE "order_id" = 10 AND "note" = 'it''s' LIMIT 1001) AS s"#, "{kind:?}");
        }
        assert_eq!(sql(ConnectionKind::Sqlite, None), r#"SELECT COUNT(*) FROM (SELECT 1 AS tx_one FROM "lines" WHERE "order_id" = 10 AND "note" = 'it''s' LIMIT 1001) AS s"#);
        for kind in [ConnectionKind::Mysql, ConnectionKind::Mariadb] {
            assert_eq!(sql(kind, Some("s")), "SELECT COUNT(*) FROM (SELECT 1 AS tx_one FROM `s`.`lines` WHERE `order_id` = 10 AND `note` = 'it''s' LIMIT 1001) AS s", "{kind:?}");
        }
        let clickhouse = sql(ConnectionKind::Clickhouse, Some("s"));
        assert!(clickhouse.ends_with("LIMIT 1001) AS s SETTINGS max_execution_time = 5"), "{clickhouse}");
        assert_eq!(sql(ConnectionKind::Mssql, Some("dbo")), "SELECT COUNT(*) FROM (SELECT TOP (1001) 1 AS tx_one FROM [dbo].[lines] WHERE \"order_id\" = 10 AND \"note\" = 'it''s') AS s");
        for kind in [ConnectionKind::Oracle, ConnectionKind::Db2, ConnectionKind::Firebird] {
            assert_eq!(sql(kind, Some("s")), r#"SELECT COUNT(*) FROM (SELECT 1 AS tx_one FROM "s"."lines" WHERE "order_id" = 10 AND "note" = 'it''s' FETCH FIRST 1001 ROWS ONLY) s"#, "{kind:?}");
        }
        assert_eq!(count_sql(ConnectionKind::Postgres, None, "lines", &[part("order_id", "bigint", None)]), Err(Blocked::NullKey));
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| (*name).to_owned()).collect()
    }

    /// Counts named by their statement; the shape is its first letter (`a1`, `a2`: one table and key, two values).
    fn of(list: &[&str]) -> Vec<CountOf> {
        list.iter().map(|sql| CountOf { sql: (*sql).to_owned(), shape: sql[..1].to_owned() }).collect()
    }

    fn get(counts: &Counts, sql: &str) -> Option<Result<u64, CountFail>> {
        counts.get(&of(&[sql])[0])
    }

    fn failed(message: &str) -> CountFail {
        CountFail::Failed(message.to_owned())
    }

    #[test]
    fn a_selection_that_moved_on_before_the_debounce_sends_nothing_for_the_row_that_was_left() {
        let mut counts = Counts::default();
        let (cancel, first) = counts.want(of(&["a"]), true);
        assert!(cancel.is_none());
        let (_, second) = counts.want(of(&["b"]), true);
        assert!(counts.begin(first.unwrap()).is_none(), "the first row's timer finds it was left");
        let (_, statements) = counts.begin(second.unwrap()).unwrap();
        assert_eq!(statements, ["b"]);
    }

    #[test]
    fn moving_on_cancels_the_run_and_its_late_answer_is_dropped() {
        let mut counts = Counts::default();
        let first = counts.want(of(&["a"]), true).1.unwrap();
        let (control, _) = counts.begin(first).unwrap();
        // The same row drawn again changes nothing.
        let (cancel, again) = counts.want(of(&["a"]), true);
        assert!(cancel.is_none() && again.is_none());
        let (cancel, second) = counts.want(of(&["b"]), true);
        assert!(cancel.is_some_and(|cancel| Arc::ptr_eq(&cancel, &control)));
        assert!(!counts.answer(first, "a".into(), Ok(5)), "stale");
        assert_eq!(get(&counts, "a"), None);
        assert!(counts.answer(second.unwrap(), "b".into(), Ok(2)));
        assert_eq!(get(&counts, "b"), Some(Ok(2)));
    }

    #[test]
    fn a_count_is_kept_until_the_page_is_loaded_again_and_a_failure_is_asked_again() {
        let mut counts = Counts::default();
        let first = counts.want(of(&["a", "b", "a"]), true).1.unwrap();
        assert_eq!(counts.begin(first).unwrap().1, ["a", "b"], "one statement once");
        counts.answer(first, "a".into(), Ok(1));
        counts.answer(first, "b".into(), Err(failed("denied")));
        assert_eq!(get(&counts, "b"), Some(Err(failed("denied"))));
        counts.want(of(&["c"]), true);
        // Back on the first row: `a` is known, `b` is asked again.
        let back = counts.want(of(&["a", "b"]), true).1.unwrap();
        assert_eq!(get(&counts, "b"), None);
        assert_eq!(counts.begin(back).unwrap().1, ["b"]);
        counts.answer(back, "b".into(), Ok(3));
        // Everything known: nothing to send.
        counts.want(of(&["c"]), true);
        assert_eq!(counts.want(of(&["a", "b"]), true).1, None);
        assert!(counts.forget().is_none());
        assert_eq!(get(&counts, "a"), None);
        assert!(counts.want(of(&["a", "b"]), true).1.is_some(), "after a refresh they are counted again");
    }

    #[test]
    fn a_table_that_was_too_slow_to_count_is_not_counted_for_another_row_until_the_page_is_loaded_again() {
        let mut counts = Counts::default();
        let first = counts.want(of(&["a1", "b1"]), true).1.unwrap();
        counts.begin(first).unwrap();
        counts.answer(first, "a1".into(), Err(CountFail::Slow));
        counts.answer(first, "b1".into(), Ok(1));
        let second = counts.want(of(&["a2", "b2"]), true).1.unwrap();
        assert_eq!(get(&counts, "a2"), Some(Err(CountFail::Slow)), "the line says so");
        assert_eq!(counts.begin(second).unwrap().1, ["b2"]);
        assert_eq!(counts.want(of(&["a3"]), true).1, None, "nothing else to send");
        counts.forget();
        let again = counts.want(of(&["a3"]), true).1.unwrap();
        assert_eq!(counts.begin(again).unwrap().1, ["a3"]);
    }

    #[test]
    fn a_set_that_is_not_counted_by_itself_waits_to_be_asked_once() {
        let mut counts = Counts::default();
        assert_eq!(counts.want(of(&["a1"]), false).1, None);
        assert!(counts.can_ask() && !counts.asked());
        let generation = counts.ask().unwrap();
        assert!(!counts.can_ask() && counts.ask().is_none(), "once");
        assert_eq!(counts.begin(generation).unwrap().1, ["a1"]);
        counts.answer(generation, "a1".into(), Ok(4));
        // Another row waits again; the counted one needs nothing.
        assert_eq!(counts.want(of(&["a2"]), false).1, None);
        assert!(counts.can_ask());
        counts.want(of(&["a1"]), false);
        assert!(!counts.can_ask());
        // A connection that stops being Production counts by itself.
        counts.want(of(&["a2"]), false);
        assert!(counts.want(of(&["a2"]), true).1.is_some());
    }

    /// Answers each statement as told, logging it.
    struct Scripted(Arc<Mutex<Vec<String>>>, Arc<std::sync::atomic::AtomicUsize>);

    impl FindSession for Scripted {
        fn tables(&mut self) -> Result<Vec<String>, String> {
            Ok(Vec::new())
        }

        fn columns(&mut self, _table: &str) -> Result<Option<Vec<TableColumn>>, String> {
            Ok(None)
        }

        fn search(&mut self, _table: &str, sql: &str, control: &ApplyControl, _timeout: Duration) -> Result<Vec<Vec<Option<String>>>, SearchFail> {
            self.0.lock().unwrap().push(sql.to_owned());
            match sql {
                "denied" => Err(SearchFail::Failed("permission denied for table audit".into())),
                "slow" => Err(SearchFail::TimedOut),
                "empty" => Ok(Vec::new()),
                "stop" => {
                    control.cancel();
                    Err(SearchFail::Cancelled)
                }
                _ => Ok(vec![vec![Some("7".into())]]),
            }
        }
    }

    impl Drop for Scripted {
        fn drop(&mut self) {
            self.1.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn the_session_is_kept_from_row_to_row_a_refusal_is_its_lines_and_a_cancel_ends_the_run() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let closed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let opened = std::cell::Cell::new(0);
        let slot = SessionSlot::default();
        let key = SessionKey { connection: "c".into(), generation: 1, database: "shop".into() };
        let session = || Box::new(Scripted(log.clone(), closed.clone())) as Box<dyn FindSession>;
        let collect = |slot: &Slot, statements: &[&str], key: SessionKey, open: &dyn Fn() -> Result<Box<dyn FindSession>, String>, go: bool| {
            let answers = std::cell::RefCell::new(Vec::new());
            run_counts(slot, key, open, names(statements), &ApplyControl::default(), &|sql, answer| {
                answers.borrow_mut().push((sql, answer));
                go
            });
            answers.into_inner()
        };
        let open = || {
            opened.set(opened.get() + 1);
            Ok(session())
        };
        let answers = collect(&slot, &["a", "denied", "slow", "empty"], key.clone(), &open, true);
        assert_eq!(answers[0], ("a".to_owned(), Ok(7)));
        assert_eq!(answers[1], ("denied".to_owned(), Err(failed("permission denied for table audit"))));
        assert_eq!(answers[2], ("slow".to_owned(), Err(CountFail::Slow)));
        assert_eq!(answers[3], ("empty".to_owned(), Err(failed(&t!("grid.related_rows_no_count")))));
        assert_eq!(collect(&slot, &["stop", "never"], key.clone(), &open, true), []);
        assert_eq!((opened.get(), log.lock().unwrap().len()), (1, 5), "one session, nothing after the cancel");
        // The app says stop after an answer: the next statement is not sent.
        assert_eq!(collect(&slot, &["a", "never"], key.clone(), &open, false).len(), 1);
        assert_eq!(log.lock().unwrap().len(), 6);
        // Nothing worked: the session is let go of; a reconnect opens another too.
        collect(&slot, &["denied"], key.clone(), &open, true);
        collect(&slot, &["a"], key.clone(), &open, true);
        collect(&slot, &["a"], SessionKey { generation: 2, ..key.clone() }, &open, true);
        assert_eq!(opened.get(), 3);
        // Only time-outs may be a lost network: the next row does not count on that session either.
        let again = SessionKey { generation: 2, ..key.clone() };
        collect(&slot, &["slow"], again.clone(), &open, true);
        assert_eq!(collect(&slot, &["a"], again, &open, true), [("a".to_owned(), Ok(7))]);
        assert_eq!(opened.get(), 4);
        // Cancelled before it starts: no session, no statement.
        let control = ApplyControl::default();
        control.cancel();
        let sent = log.lock().unwrap().len();
        run_counts(&Slot::default(), key.clone(), || panic!("not opened"), names(&["a"]), &control, &|_, _| panic!("no answer"));
        // Let go of before it starts: nothing is opened.
        let gone = Slot::default();
        gone.close();
        run_counts(&gone, key.clone(), || panic!("not opened"), names(&["a"]), &ApplyControl::default(), &|_, _| panic!("no answer"));
        // Let go of while it connects: the session is dropped at once and nothing is sent on it.
        let gone = Slot::default();
        let before = closed.load(Ordering::SeqCst);
        let connecting = || {
            gone.close();
            Ok(session())
        };
        assert_eq!(collect(&gone, &["a"], key.clone(), &connecting, true), []);
        assert_eq!((closed.load(Ordering::SeqCst), log.lock().unwrap().len()), (before + 1, sent));
        // A session that cannot open says so on every line.
        let refused = || Err("could not connect".to_owned());
        assert_eq!(collect(&Slot::default(), &["a", "b"], key, &refused, true), [("a".to_owned(), Err(failed("could not connect"))), ("b".to_owned(), Err(failed("could not connect")))]);
    }
}
