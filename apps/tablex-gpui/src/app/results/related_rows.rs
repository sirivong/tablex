//! "Related rows" at the bottom of the Row tab of a table-data tab: the rows the selected row's foreign keys point at (no query,
//! the key is in the row) and the tables that hold rows pointing at it, each with a count. A click opens those rows as the cell
//! menu's "Open Referenced Row" / "Show Referencing Rows" do (`fk_nav`), virtual foreign keys included.
//!
//! **Counts.** Sent only while the section is drawn, [`DEBOUNCE`] after the selection stopped moving, off the UI thread, on a
//! session of their own (opened as Find Data opens its sessions: never a SQL tab's, read-only where the server has it, each
//! statement time-limited). A count reads at most [`COUNT_CAP`] + 1 rows, so a big table without an index on the key cannot run
//! long. Moving on cancels the statement in flight. Answers are kept per statement (the table and the key value are its text)
//! until the tab's page is loaded again; the session is closed [`IDLE_CLOSE`] after the last one, or when the section goes.
//!
//! The values are the saved ones (staged edits are not in the grid's source); a row staged for insert has none.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::SharedString;

use super::super::*;
use super::fk_nav::{blocked_text, jump_filter, split_qualified, target, target_namespace, Blocked, Direction, FkJump, Part};
use crate::app::data_transfer::Namespace;
use crate::app::find_data::run::{FindSession, FindSource, SearchFail};
use crate::app::find_data::sql::TIMEOUT_SECS;
use crate::app::profile::sql::{probe, quoted_table};
use crate::app::structure_edit::apply::ApplyControl;
use crate::grid::PageKey;
use crate::properties_model::LoadStatus;
use crate::sql_ddl::compare::qualifier_of;
use crate::sql_table::{BinaryLiteral, SqlDialect};

/// The pause after the last selection change before the counts are sent.
pub(in crate::app) const DEBOUNCE: Duration = Duration::from_millis(250);
/// A session with nothing to count for this long is closed.
const IDLE_CLOSE: Duration = Duration::from_secs(30);
/// Counts above this are shown as "1000+": the statement stops reading one row past it.
pub(in crate::app) const COUNT_CAP: u64 = 1000;

/// The kinds whose tables can have foreign keys; the others show no section. MongoDB, Redis and NATS have no tables of this
/// sort; Cassandra, Elasticsearch, Kafka, ClickHouse and Trino have no foreign keys (their drivers report empty lists).
pub(in crate::app) fn has_foreign_keys(kind: ConnectionKind) -> bool {
    match kind {
        ConnectionKind::Postgres
        | ConnectionKind::Mysql
        | ConnectionKind::Mariadb
        | ConnectionKind::Sqlite
        | ConnectionKind::Duckdb
        | ConnectionKind::Mssql
        | ConnectionKind::Oracle
        | ConnectionKind::Db2
        | ConnectionKind::Firebird => true,
        ConnectionKind::Mongodb
        | ConnectionKind::Redis
        | ConnectionKind::Clickhouse
        | ConnectionKind::Trino
        | ConnectionKind::Cassandra
        | ConnectionKind::Elasticsearch
        | ConnectionKind::Kafka
        | ConnectionKind::Nats => false,
    }
}

/// The capped count of the rows of `table` that hold the key. Written for the counting session, whose literals are the
/// kind's default (a MySQL session loses the `sql_mode` flags that change them), not for the tab's.
pub(in crate::app) fn count_sql(kind: ConnectionKind, qualifier: Option<&str>, table: &str, parts: &[Part]) -> Result<String, Blocked> {
    let filter = jump_filter(SqlDialect::for_kind(kind), BinaryLiteral::for_kind(kind), parts)?;
    let quoted = quoted_table(kind, qualifier, table).map_err(|_| Blocked::Unwritable)?;
    Ok(probe(kind, &format!("{quoted} WHERE {filter}"), COUNT_CAP + 1))
}

// ---- which counts are wanted, running and known (no GPUI) -----------------------------------------------------

/// The counts of one tab, by statement. A generation per wanted set: an answer or a timer of an older one is dropped.
#[derive(Default)]
pub(in crate::app) struct Counts {
    generation: u64,
    wanted: Vec<String>,
    known: HashMap<String, u64>,
    /// Why a statement of the current set failed: asked again the next time a row wants it.
    failed: HashMap<String, String>,
    running: Option<Arc<ApplyControl>>,
}

impl Counts {
    /// The row on screen wants `wanted`. Answers the run to cancel (its row was left) and, when something has to be sent,
    /// the generation to start after the debounce.
    pub(in crate::app) fn want(&mut self, wanted: Vec<String>) -> (Option<Arc<ApplyControl>>, Option<u64>) {
        if wanted == self.wanted {
            return (None, None);
        }
        let cancel = self.running.take();
        self.generation += 1;
        self.failed.clear();
        self.wanted = wanted;
        let missing = self.wanted.iter().any(|sql| !self.known.contains_key(sql));
        (cancel, missing.then_some(self.generation))
    }

    /// The debounce of `generation` is over: what to send, unless the selection moved on.
    pub(in crate::app) fn begin(&mut self, generation: u64) -> Option<(Arc<ApplyControl>, Vec<String>)> {
        if generation != self.generation {
            return None;
        }
        let mut missing: Vec<String> = Vec::new();
        for sql in &self.wanted {
            if !self.known.contains_key(sql) && !missing.contains(sql) {
                missing.push(sql.clone());
            }
        }
        if missing.is_empty() {
            return None;
        }
        let control = Arc::new(ApplyControl::default());
        self.running = Some(control.clone());
        Some((control, missing))
    }

    /// An answer of the run of `generation`; `false`: it is stale and was dropped.
    pub(in crate::app) fn answer(&mut self, generation: u64, sql: String, answer: Result<u64, String>) -> bool {
        if generation != self.generation {
            return false;
        }
        match answer {
            Ok(count) => {
                self.known.insert(sql, count);
            }
            Err(message) => {
                self.failed.insert(sql, message);
            }
        }
        true
    }

    /// The section is not shown: nothing is wanted (what is known stays). Answers the run to cancel.
    pub(in crate::app) fn stop(&mut self) -> Option<Arc<ApplyControl>> {
        self.generation += 1;
        self.wanted.clear();
        self.running.take()
    }

    /// The tab's page was loaded again: what was counted is no longer trusted.
    pub(in crate::app) fn forget(&mut self) -> Option<Arc<ApplyControl>> {
        self.known.clear();
        self.failed.clear();
        self.stop()
    }

    /// `None`: not counted yet.
    pub(in crate::app) fn get(&self, sql: &str) -> Option<Result<u64, &str>> {
        self.known.get(sql).map(|count| Ok(*count)).or_else(|| self.failed.get(sql).map(|message| Err(message.as_str())))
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
pub(in crate::app) type SessionSlot = Arc<Mutex<Option<(SessionKey, Box<dyn FindSession>)>>>;

/// Sends `statements` one after another on the slot's session (opened when there is none for `key`), telling `send` each
/// count as it arrives. Blocking: call it off the UI thread.
pub(in crate::app) fn run_counts(
    slot: &SessionSlot,
    key: SessionKey,
    open: impl FnOnce() -> Result<Box<dyn FindSession>, String>,
    statements: Vec<String>,
    control: &ApplyControl,
    send: &dyn Fn(String, Result<u64, String>),
) {
    // A run that was cancelled returns within its statement; this one waits for it here, off the UI thread.
    let mut held = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if control.is_cancelled() {
        return;
    }
    if held.as_ref().is_none_or(|(open_for, _)| *open_for != key) {
        match open() {
            Ok(session) => *held = Some((key, session)),
            Err(message) => return statements.into_iter().for_each(|sql| send(sql, Err(message.clone()))),
        }
    }
    let Some((_, session)) = held.as_mut() else { return };
    let (mut answered, mut failed) = (false, false);
    for sql in statements {
        if control.is_cancelled() {
            break;
        }
        match session.search("", &sql, control, Duration::from_secs(TIMEOUT_SECS)) {
            Ok(rows) => {
                answered = true;
                let count = rows.first().and_then(|row| row.first()).and_then(Option::as_deref).and_then(|text| text.trim().parse().ok());
                send(sql, count.ok_or_else(|| "The server answered no count.".to_owned()));
            }
            Err(SearchFail::Cancelled) => break,
            Err(SearchFail::TimedOut) => send(sql, Err(t!("grid.related_rows_timeout", seconds = TIMEOUT_SECS).into_owned())),
            Err(SearchFail::Failed(message)) => {
                failed = true;
                send(sql, Err(message));
            }
        }
    }
    // A session on which nothing worked may be a dead one: the next row opens a new one.
    if failed && !answered {
        *held = None;
    }
}

/// The answers of a run and the task that sends its statements.
type CountRun = (smol::channel::Receiver<(String, Result<u64, String>)>, gpui::Task<()>);

// ---- the tab's section ------------------------------------------------------------------------------------------

/// One line: a key of the row, followed.
pub(in crate::app) struct Line {
    pub(in crate::app) direction: Direction,
    pub(in crate::app) table: SharedString,
    /// `id = 2129` for the row a key points at.
    pub(in crate::app) key: SharedString,
    pub(in crate::app) jump: Result<FkJump, Blocked>,
    /// The count statement of a referencing table (none for a referenced row, or when the key cannot be followed).
    pub(in crate::app) count: Option<String>,
}

pub(in crate::app) enum Section {
    /// One quiet line: the keys are loading or cannot be read, or the row is not saved yet.
    Note(SharedString),
    Lines(Vec<Line>),
}

/// The row the section was built for.
#[derive(PartialEq)]
struct Shown {
    /// The row of the loaded page (staged rows not counted), and whether it is a staged one itself.
    row: usize,
    staged: bool,
    keys: u64,
    status: LoadStatus,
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
        if slot.try_lock().is_ok_and(|held| held.is_none()) && Arc::strong_count(&slot) == 1 {
            return;
        }
        std::thread::spawn(move || drop(slot));
    }

    /// What the right end of `line` says, and whether it is a failure.
    pub(in crate::app) fn status(&self, line: &Line) -> (SharedString, bool) {
        if let Err(blocked) = &line.jump {
            return (blocked_text(blocked).unwrap_or_default(), false);
        }
        let Some(sql) = &line.count else { return (SharedString::default(), false) };
        match self.counts.get(sql) {
            None => (t!("grid.related_rows_counting").into_owned().into(), false),
            Some(Ok(1)) => (t!("grid.related_rows_one").into_owned().into(), false),
            Some(Ok(count)) if count > COUNT_CAP => (t!("grid.related_rows_many", count = format!("{COUNT_CAP}+")).into_owned().into(), false),
            Some(Ok(count)) => (t!("grid.related_rows_many", count = count).into_owned().into(), false),
            Some(Err(message)) => (message.to_owned().into(), true),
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
        // A kind without foreign keys (see `has_foreign_keys`) shows no section, virtual keys included.
        let kind = self.saved_connections.iter().find(|saved| saved.matches_id(&tab.connection_id))?.kind;
        let state = self.tab_cell_detail(tab_id)?;
        if !(has_foreign_keys(kind) && state.open && state.tab == CellDetailTab::Row && self.find_data_connected(&tab.connection_id)) {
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
        let grid = self.grid(tab_id);
        let Some(runtime) = self.workspace.runtime(tab_id) else { return };
        let props = &runtime.columns_panel.props;
        let shown = Shown { row: row - grid.staged_before(row), staged: grid.is_staged_row(row), keys: props.revision, status: props.status.clone() };
        let related = &self.view(tab_id).detail_ui.related;
        let same_page = related.page.as_ref().is_some_and(|page| page.is(grid));
        if same_page && related.shown.as_ref() == Some(&shown) {
            return;
        }
        let page = grid.page_key();
        let section = self.related_section(tab_id, row);
        let wanted = match &section {
            Some(Section::Lines(lines)) => lines.iter().filter_map(|line| line.count.clone()).collect(),
            _ => Vec::new(),
        };
        let related = &mut self.view_mut(tab_id).detail_ui.related;
        if !same_page {
            cancel_off_thread(related.counts.forget());
        }
        (related.page, related.shown, related.section) = (Some(page), Some(shown), section);
        let (cancel, generation) = related.counts.want(wanted);
        cancel_off_thread(cancel);
        let Some(generation) = generation else { return };
        related.task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DEBOUNCE).await;
            // Nothing to send (the row was left): a session kept from an earlier row still gets its idle close.
            if let Some((receiver, work)) = this.update(cx, |this, cx| this.start_related_counts(tab_id, generation, cx)).ok().flatten() {
                while let Ok((sql, answer)) = receiver.recv().await {
                    let _ = this.update(cx, |this, cx| {
                        let answered = this.tab_views.get_mut(&tab_id).is_some_and(|view| view.detail_ui.related.counts.answer(generation, sql, answer));
                        if answered {
                            this.notify_tab(tab_id, cx);
                        }
                    });
                }
                work.await;
            }
            cx.background_executor().timer(IDLE_CLOSE).await;
            let _ = this.update(cx, |this, _| {
                if let Some(view) = this.tab_views.get_mut(&tab_id) {
                    view.detail_ui.related.close_session();
                }
            });
        }));
    }

    /// The section is not drawn: no statement is sent or left running and the session goes; the counts stay.
    fn hide_related_rows(&mut self, tab_id: u64) {
        let Some(view) = self.tab_views.get_mut(&tab_id) else { return };
        let related = &mut view.detail_ui.related;
        if related.shown.take().is_none() && related.section.is_none() {
            return;
        }
        related.section = None;
        cancel_off_thread(related.counts.stop());
        related.close_session();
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
        let (sender, receiver) = smol::channel::unbounded();
        let work = cx.background_executor().spawn(async move {
            smol::unblock(move || {
                let open = || source?.open_limited(&namespace, kind, TIMEOUT_SECS);
                run_counts(&slot, key, open, statements, &control, &|sql, answer| {
                    let _ = sender.send_blocking((sql, answer));
                })
            })
            .await
        });
        Some((receiver, work))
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
        let kind = self.saved_connections.iter().find(|saved| saved.matches_id(&tab.connection_id))?.kind;
        let (virtual_leaving, virtual_reaching) = self.tab_virtual_foreign_keys(tab);
        let leaving = data.foreign_keys.iter().flatten().chain(&virtual_leaving).map(|fk| (Direction::Referenced, fk));
        let reaching = data.references.iter().flatten().chain(&virtual_reaching).map(|fk| (Direction::Referencing, fk));
        let keys: Vec<_> = leaving.chain(reaching).collect();
        if keys.is_empty() {
            return None;
        }
        if self.grid(tab_id).is_staged_row(row) {
            return Some(Section::Note(t!("grid.related_rows_unsaved").into_owned().into()));
        }
        let from = Namespace { connection: tab.connection_id.clone(), database: tab.database.clone(), schema: tab.schema.clone().unwrap_or_default() };
        let follow = self.fk_follow(tab, data, row);
        let lines = keys
            .iter()
            .map(|(direction, fk)| {
                let direction = *direction;
                let target_name = target(direction, fk).0;
                let (qualifier, table) = split_qualified(target_name);
                let mut label = if target_namespace(&from, Some(kind), qualifier) == from { table.to_owned() } else { target_name.to_owned() };
                // Two keys to (or from) one table are told apart by their columns.
                if keys.iter().filter(|(other, key)| *other == direction && target(direction, key).0 == target_name).count() > 1 {
                    label = format!("{label} ({})", fk.columns.join(", "));
                }
                let (jump, key, count) = match follow(direction, fk) {
                    Ok((jump, parts)) if direction == Direction::Referenced => {
                        let key = parts.iter().map(|part| format!("{} = {}", part.column, short(part.value.as_deref().unwrap_or_default()))).collect::<Vec<_>>().join(", ");
                        (Ok(jump), key, None)
                    }
                    Ok((jump, parts)) => match count_sql(kind, qualifier_of(kind, &jump.namespace.database, &jump.namespace.schema).as_deref(), &jump.table, &parts) {
                        Ok(sql) => (Ok(jump), String::new(), Some(sql)),
                        Err(blocked) => (Err(blocked), String::new(), None),
                    },
                    Err(blocked) => (Err(blocked), String::new(), None),
                };
                Line { direction, table: label.into(), key: key.into(), jump, count }
            })
            .collect();
        Some(Section::Lines(lines))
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
        let body: Vec<AnyElement> = match section {
            Section::Note(text) => vec![note(text.clone()).into_any_element()],
            Section::Lines(lines) => lines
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
                .child(div().flex_shrink_0().px(px(8.0)).pb(px(2.0)).text_color(theme::text_muted()).child(t!("grid.related_rows")))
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
    fn the_count_reads_one_row_past_the_cap_in_the_dialect_of_the_kind() {
        let parts = [part("order_id", "bigint", Some("10")), part("note", "text", Some("it's"))];
        let sql = |kind, qualifier| count_sql(kind, qualifier, "lines", &parts).unwrap();
        for kind in [ConnectionKind::Postgres, ConnectionKind::Duckdb] {
            assert_eq!(sql(kind, Some("s")), r#"SELECT COUNT(*) FROM (SELECT 1 AS tx_one FROM "s"."lines" WHERE "order_id" = 10 AND "note" = 'it''s' LIMIT 1001) AS s"#, "{kind:?}");
        }
        assert_eq!(sql(ConnectionKind::Sqlite, None), r#"SELECT COUNT(*) FROM (SELECT 1 AS tx_one FROM "lines" WHERE "order_id" = 10 AND "note" = 'it''s' LIMIT 1001) AS s"#);
        for kind in [ConnectionKind::Mysql, ConnectionKind::Mariadb] {
            assert_eq!(sql(kind, Some("s")), "SELECT COUNT(*) FROM (SELECT 1 AS tx_one FROM `s`.`lines` WHERE `order_id` = 10 AND `note` = 'it''s' LIMIT 1001) AS s", "{kind:?}");
        }
        assert_eq!(sql(ConnectionKind::Mssql, Some("dbo")), "SELECT COUNT(*) FROM (SELECT TOP (1001) 1 AS tx_one FROM [dbo].[lines] WHERE \"order_id\" = 10 AND \"note\" = 'it''s') AS s");
        for kind in [ConnectionKind::Oracle, ConnectionKind::Db2, ConnectionKind::Firebird] {
            assert_eq!(sql(kind, Some("s")), r#"SELECT COUNT(*) FROM (SELECT 1 AS tx_one FROM "s"."lines" WHERE "order_id" = 10 AND "note" = 'it''s' FETCH FIRST 1001 ROWS ONLY) s"#, "{kind:?}");
        }
        assert_eq!(count_sql(ConnectionKind::Postgres, None, "lines", &[part("order_id", "bigint", None)]), Err(Blocked::NullKey));
    }

    #[test]
    fn only_the_kinds_with_foreign_keys_have_the_section() {
        use ConnectionKind::*;
        for kind in [Postgres, Mysql, Mariadb, Sqlite, Duckdb, Mssql, Oracle, Db2, Firebird] {
            assert!(has_foreign_keys(kind), "{kind:?}");
        }
        for kind in [Mongodb, Redis, Clickhouse, Trino, Cassandra, Elasticsearch, Kafka, Nats] {
            assert!(!has_foreign_keys(kind), "{kind:?}");
        }
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn a_selection_that_moved_on_before_the_debounce_sends_nothing_for_the_row_that_was_left() {
        let mut counts = Counts::default();
        let (cancel, first) = counts.want(names(&["a"]));
        assert!(cancel.is_none());
        let (_, second) = counts.want(names(&["b"]));
        assert!(counts.begin(first.unwrap()).is_none(), "the first row's timer finds it was left");
        let (_, statements) = counts.begin(second.unwrap()).unwrap();
        assert_eq!(statements, ["b"]);
    }

    #[test]
    fn moving_on_cancels_the_run_and_its_late_answer_is_dropped() {
        let mut counts = Counts::default();
        let first = counts.want(names(&["a"])).1.unwrap();
        let (control, _) = counts.begin(first).unwrap();
        // The same row drawn again changes nothing.
        let (cancel, again) = counts.want(names(&["a"]));
        assert!(cancel.is_none() && again.is_none());
        let (cancel, second) = counts.want(names(&["b"]));
        assert!(cancel.is_some_and(|cancel| Arc::ptr_eq(&cancel, &control)));
        assert!(!counts.answer(first, "a".into(), Ok(5)), "stale");
        assert_eq!(counts.get("a"), None);
        assert!(counts.answer(second.unwrap(), "b".into(), Ok(2)));
        assert_eq!(counts.get("b"), Some(Ok(2)));
    }

    #[test]
    fn a_count_is_kept_until_the_page_is_loaded_again_and_a_failure_is_asked_again() {
        let mut counts = Counts::default();
        let first = counts.want(names(&["a", "b", "a"])).1.unwrap();
        assert_eq!(counts.begin(first).unwrap().1, ["a", "b"], "one statement once");
        counts.answer(first, "a".into(), Ok(1));
        counts.answer(first, "b".into(), Err("denied".into()));
        assert_eq!(counts.get("b"), Some(Err("denied")));
        counts.want(names(&["c"]));
        // Back on the first row: `a` is known, `b` is asked again.
        let back = counts.want(names(&["a", "b"])).1.unwrap();
        assert_eq!(counts.get("b"), None);
        assert_eq!(counts.begin(back).unwrap().1, ["b"]);
        counts.answer(back, "b".into(), Ok(3));
        // Everything known: nothing to send.
        counts.want(names(&["c"]));
        assert_eq!(counts.want(names(&["a", "b"])).1, None);
        assert!(counts.forget().is_none());
        assert_eq!(counts.get("a"), None);
        assert!(counts.want(names(&["a", "b"])).1.is_some(), "after a refresh they are counted again");
    }

    /// Answers each statement as told, logging it.
    struct Scripted(Arc<Mutex<Vec<String>>>);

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
                "stop" => {
                    control.cancel();
                    Err(SearchFail::Cancelled)
                }
                _ => Ok(vec![vec![Some("7".into())]]),
            }
        }
    }

    #[test]
    fn the_session_is_kept_from_row_to_row_a_refusal_is_its_lines_and_a_cancel_ends_the_run() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let opened = std::cell::Cell::new(0);
        let slot = SessionSlot::default();
        let key = SessionKey { connection: "c".into(), generation: 1, database: "shop".into() };
        let run = |statements: &[&str], key: SessionKey| {
            let answers = std::cell::RefCell::new(Vec::new());
            let open = || {
                opened.set(opened.get() + 1);
                Ok(Box::new(Scripted(log.clone())) as Box<dyn FindSession>)
            };
            run_counts(&slot, key, open, names(statements), &ApplyControl::default(), &|sql, answer| answers.borrow_mut().push((sql, answer)));
            answers.into_inner()
        };
        let answers = run(&["a", "denied", "slow"], key.clone());
        assert_eq!(answers[0], ("a".to_owned(), Ok(7)));
        assert_eq!(answers[1], ("denied".to_owned(), Err("permission denied for table audit".to_owned())));
        assert!(answers[2].1.as_ref().is_err_and(|message| message.contains('5')), "{answers:?}");
        assert_eq!(run(&["stop", "never"], key.clone()), []);
        assert_eq!((opened.get(), log.lock().unwrap().len()), (1, 4), "one session, nothing after the cancel");
        // Nothing worked: the session is let go of; a reconnect opens another too.
        run(&["denied"], key.clone());
        run(&["a"], key.clone());
        run(&["a"], SessionKey { generation: 2, ..key.clone() });
        assert_eq!(opened.get(), 3);
        // Cancelled before it starts: no session, no statement.
        let control = ApplyControl::default();
        control.cancel();
        let sent = log.lock().unwrap().len();
        run_counts(&SessionSlot::default(), key.clone(), || panic!("not opened"), names(&["a"]), &control, &|_, _| panic!("no answer"));
        assert_eq!(log.lock().unwrap().len(), sent);
        // A session that cannot open says so on every line.
        let answers = std::cell::RefCell::new(Vec::new());
        run_counts(&SessionSlot::default(), key, || Err("could not connect".into()), names(&["a", "b"]), &ApplyControl::default(), &|sql, answer| answers.borrow_mut().push((sql, answer)));
        assert_eq!(answers.into_inner(), [("a".to_owned(), Err("could not connect".to_owned())), ("b".to_owned(), Err("could not connect".to_owned()))]);
    }
}
