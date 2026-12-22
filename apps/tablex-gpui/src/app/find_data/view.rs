//! The Find Data tab: its entity, what its controls do, and how it looks.
//!
//! Top to bottom: the text, Find and Cancel; the match mode, case, JSON columns, the connection and schema `Select`s and the table
//! filter; the hits grouped by table; the SELECT of the table whose "Copy SQL" was pressed.
//!
//! The search runs on worker threads (`run`); the tab hears each table over a channel and applies everything that has arrived in one
//! go, so a fast search costs one repaint per batch, not one per table or row. The hits are plain structs in one list of groups; the
//! list the tab draws is a flat `Vec<Row>` of small enums under a `uniform_list`, so only the rows in view are built, and no row has an
//! entity, a listener or a timer of its own.

use std::ops::Range;
use std::sync::Arc;

use gpui::{uniform_list, ClipboardItem, Entity, FocusHandle, HighlightStyle, MouseButton, MouseDownEvent, SharedString, StyledText, Subscription, Task, UniformListScrollHandle, WeakEntity};
use gpui_component::dialog::{DialogAction, DialogButtonProps, DialogClose, DialogFooter};
use gpui_component::input::InputEvent;
use gpui_component::scroll::Scrollbar;
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::IndexPath;

use super::super::data_transfer::{Namespace, TargetConnection};
use super::super::structure_edit::apply::ApplyControl;
use super::super::*;
use super::run::{self, Event, FindSource, Job, TableDone};
use super::sql::{self, Hit, MatchMode, SearchOptions};
use crate::connections::ConnectionKind;
use crate::sql_ddl::compare::qualifier_of;
use crate::sql_table::SqlDialect;

const ROW_HEIGHT: f32 = 24.0;
const HEADER_HEIGHT: f32 = 28.0;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Phase {
    Idle,
    Searching,
    Done,
    Cancelled,
    Failed(String),
}

/// What the table filter is made of.
enum Tables {
    Loading,
    Failed(String),
    Ready { names: Vec<SharedString>, checked: Vec<bool> },
}

/// One table that has hits, or a failure to show.
struct Group {
    table: SharedString,
    /// The SELECT that was sent.
    sql: Option<String>,
    key: Vec<(String, String)>,
    hits: Vec<Hit>,
    error: Option<String>,
    limited: bool,
}

/// A line of the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Row {
    Header(usize),
    Hit(usize, usize),
    Error(usize),
}

#[derive(Default, Clone, Copy)]
struct Counts {
    searched: usize,
    total: usize,
    hits: usize,
}

pub(in crate::app) struct FindDataView {
    root: WeakEntity<AppRoot>,
    tab_id: u64,
    connections: Vec<TargetConnection>,
    connection: usize,
    namespaces: Vec<Namespace>,
    namespace: Option<usize>,
    kind: ConnectionKind,
    text: Entity<InputState>,
    modes: Vec<MatchMode>,
    mode: MatchMode,
    mode_select: Entity<SelectState<Vec<SharedString>>>,
    connection_select: Entity<SelectState<Vec<SharedString>>>,
    namespace_select: Entity<SelectState<Vec<SharedString>>>,
    case_sensitive: bool,
    json: bool,
    tables: Tables,
    /// The names the table filter lets through (positions in `tables`).
    tables_shown: Vec<usize>,
    tables_filter: Entity<InputState>,
    tables_open: bool,
    tables_scroll: UniformListScrollHandle,
    phase: Phase,
    counts: Counts,
    groups: Vec<Group>,
    rows: Vec<Row>,
    selected: Option<usize>,
    list_scroll: UniformListScrollHandle,
    focus: FocusHandle,
    /// The options of the search whose results are shown (a table tab is filtered with them when a row has no key).
    searched: Option<SearchOptions>,
    /// What is wrong with the text (shown under the input).
    input_error: Option<String>,
    /// The table whose SQL is shown under the list.
    sql_shown: Option<(SharedString, String)>,
    notice: Option<(String, bool)>,
    /// One cancel per lane of the search in flight.
    controls: Vec<Arc<ApplyControl>>,
    /// Orders searches and table reads: what an older one says is dropped.
    run: u64,
    tasks: Vec<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

fn mode_label(mode: MatchMode) -> std::borrow::Cow<'static, str> {
    match mode {
        MatchMode::Contains => t!("find_data.mode_contains"),
        MatchMode::WholeWord => t!("find_data.mode_whole"),
        MatchMode::StartsWith => t!("find_data.mode_starts"),
        MatchMode::Regex => t!("find_data.mode_regex"),
    }
}

fn modes_of(kind: ConnectionKind) -> Vec<MatchMode> {
    let mut modes = vec![MatchMode::Contains, MatchMode::WholeWord, MatchMode::StartsWith];
    if sql::supports_regex(kind) {
        modes.push(MatchMode::Regex);
    }
    modes
}

fn select_of(labels: Vec<SharedString>, selected: Option<usize>, window: &mut Window, cx: &mut Context<FindDataView>) -> Entity<SelectState<Vec<SharedString>>> {
    cx.new(|cx| SelectState::new(labels, selected.map(|row| IndexPath::default().row(row)), window, cx))
}

impl FindDataView {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(root: WeakEntity<AppRoot>, tab_id: u64, connections: Vec<TargetConnection>, connection: usize, namespaces: Vec<Namespace>, namespace: Option<usize>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let kind = connections[connection].kind;
        let modes = modes_of(kind);
        let text = cx.new(|cx| InputState::new(window, cx).placeholder(t!("find_data.placeholder").into_owned()));
        let tables_filter = cx.new(|cx| InputState::new(window, cx).placeholder(t!("find_data.filter_tables").into_owned()));
        let mode_select = select_of(modes.iter().map(|mode| SharedString::from(mode_label(*mode).into_owned())).collect(), Some(0), window, cx);
        let connection_select = select_of(connections.iter().map(|connection| connection.name.clone()).collect(), Some(connection), window, cx);
        let namespace_select = select_of(namespaces.iter().map(Namespace::label).collect(), namespace, window, cx);
        let subscriptions = vec![
            cx.subscribe_in(&text, window, |this: &mut Self, _, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => this.request(window, cx),
                InputEvent::Change if this.input_error.take().is_some() => cx.notify(),
                _ => {}
            }),
            cx.subscribe_in(&tables_filter, window, |this: &mut Self, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    this.filter_tables(cx);
                }
            }),
            cx.subscribe_in(&mode_select, window, |this: &mut Self, select, event: &SelectEvent<Vec<SharedString>>, _, cx| {
                if matches!(event, SelectEvent::Confirm(Some(_))) {
                    let row = select.read(cx).selected_index(cx).map_or(0, |index| index.row);
                    if let Some(mode) = this.modes.get(row) {
                        this.mode = *mode;
                        cx.notify();
                    }
                }
            }),
            cx.subscribe_in(&connection_select, window, |this: &mut Self, select, event: &SelectEvent<Vec<SharedString>>, window, cx| {
                if matches!(event, SelectEvent::Confirm(Some(_))) {
                    let row = select.read(cx).selected_index(cx).map_or(0, |index| index.row);
                    this.choose_connection(row, window, cx);
                }
            }),
            cx.subscribe_in(&namespace_select, window, |this: &mut Self, select, event: &SelectEvent<Vec<SharedString>>, _, cx| {
                if matches!(event, SelectEvent::Confirm(Some(_))) {
                    let row = select.read(cx).selected_index(cx).map_or(0, |index| index.row);
                    this.choose_namespace(row, cx);
                }
            }),
        ];
        Self {
            root,
            tab_id,
            connections,
            connection,
            namespaces,
            namespace,
            kind,
            text,
            modes,
            mode: MatchMode::Contains,
            mode_select,
            connection_select,
            namespace_select,
            case_sensitive: false,
            json: false,
            tables: Tables::Loading,
            tables_shown: Vec::new(),
            tables_filter,
            tables_open: false,
            tables_scroll: UniformListScrollHandle::new(),
            phase: Phase::Idle,
            counts: Counts::default(),
            groups: Vec::new(),
            rows: Vec::new(),
            selected: None,
            list_scroll: UniformListScrollHandle::new(),
            focus: cx.focus_handle(),
            searched: None,
            input_error: None,
            sql_shown: None,
            notice: None,
            controls: Vec::new(),
            run: 0,
            tasks: Vec::new(),
            _subscriptions: subscriptions,
        }
    }

    fn searching(&self) -> bool {
        self.phase == Phase::Searching
    }

    fn current_namespace(&self) -> Option<&Namespace> {
        self.namespaces.get(self.namespace?)
    }

    // ---- the scope -------------------------------------------------------------------------------------------

    fn choose_connection(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(connection) = self.connections.get(row).cloned() else { return };
        if row == self.connection {
            return;
        }
        let namespaces = self.root.read_with(cx, |root, _| root.find_data_namespaces(&connection.id)).unwrap_or_default();
        self.connection = row;
        self.kind = connection.kind;
        self.namespace = (!namespaces.is_empty()).then_some(0);
        self.namespaces = namespaces;
        let labels: Vec<SharedString> = self.namespaces.iter().map(Namespace::label).collect();
        let selected = self.namespace.map(|row| IndexPath::default().row(row));
        self.namespace_select.update(cx, |select, cx| {
            select.set_items(labels, window, cx);
            select.set_selected_index(selected, window, cx);
        });
        // Regex only where the server has it.
        self.modes = modes_of(connection.kind);
        if !self.modes.contains(&self.mode) {
            self.mode = MatchMode::Contains;
        }
        let labels: Vec<SharedString> = self.modes.iter().map(|mode| SharedString::from(mode_label(*mode).into_owned())).collect();
        let at = self.modes.iter().position(|mode| *mode == self.mode).map(|row| IndexPath::default().row(row));
        self.mode_select.update(cx, |select, cx| {
            select.set_items(labels, window, cx);
            select.set_selected_index(at, window, cx);
        });
        self.scope_changed(cx);
    }

    fn choose_namespace(&mut self, row: usize, cx: &mut Context<Self>) {
        if self.namespace != Some(row) && row < self.namespaces.len() {
            self.namespace = Some(row);
            self.scope_changed(cx);
        }
    }

    /// Another schema: the old hits are of another one, and its tables are read.
    fn scope_changed(&mut self, cx: &mut Context<Self>) {
        self.cancel_search(false, cx);
        self.phase = Phase::Idle;
        self.counts = Counts::default();
        self.groups.clear();
        self.rows.clear();
        self.selected = None;
        self.sql_shown = None;
        self.notice = None;
        self.load_tables(cx);
        cx.notify();
    }

    /// [`Self::load_tables_from`] on a session the app is asked for (not while the app is being updated: it hands the source over).
    fn load_tables(&mut self, cx: &mut Context<Self>) {
        let source = match self.connections.get(self.connection).map(|connection| connection.id.clone()) {
            Some(connection) => self.root.read_with(cx, |root, _| root.find_data_source(&connection)).unwrap_or_else(|_| Err("The window is closing.".to_owned())),
            None => Err("The window is closing.".to_owned()),
        };
        self.load_tables_from(source, cx);
    }

    /// Reads the table names of the schema (a session opened for the read and let go of after it), off the UI thread.
    pub(super) fn load_tables_from(&mut self, source: Result<FindSource, String>, cx: &mut Context<Self>) {
        self.run += 1;
        let run = self.run;
        self.tables = Tables::Loading;
        let (Some(namespace), Some(connection)) = (self.current_namespace().cloned(), self.connections.get(self.connection).cloned()) else {
            self.tables = Tables::Ready { names: Vec::new(), checked: Vec::new() };
            return;
        };
        let source = match source {
            Ok(source) => source,
            Err(message) => {
                self.tables = Tables::Failed(message);
                return;
            }
        };
        let kind = connection.kind;
        let work = cx.background_executor().spawn(async move { smol::unblock(move || run::list_tables(source, &namespace, kind)).await });
        self.tasks.push(cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| this.tables_arrived(run, result, cx));
        }));
    }

    fn tables_arrived(&mut self, run: u64, result: Result<Vec<String>, String>, cx: &mut Context<Self>) {
        if run != self.run {
            return;
        }
        self.tables = match result {
            Ok(names) => {
                let checked = vec![true; names.len()];
                Tables::Ready { names: names.into_iter().map(SharedString::from).collect(), checked }
            }
            Err(message) => Tables::Failed(message),
        };
        self.filter_tables(cx);
    }

    /// The names the filter box lets through, in order (all of them when it is empty).
    fn filter_tables(&mut self, cx: &mut Context<Self>) {
        let query = self.tables_filter.read(cx).value().trim().to_lowercase();
        self.tables_shown = match &self.tables {
            Tables::Ready { names, .. } => names.iter().enumerate().filter(|(_, name)| query.is_empty() || name.to_lowercase().contains(&query)).map(|(at, _)| at).collect(),
            _ => Vec::new(),
        };
        cx.notify();
    }

    fn set_table(&mut self, at: usize, on: bool, cx: &mut Context<Self>) {
        if let Tables::Ready { checked, .. } = &mut self.tables {
            if let Some(flag) = checked.get_mut(at) {
                *flag = on;
            }
        }
        cx.notify();
    }

    /// Select all / none: the tables the filter shows.
    fn set_all_tables(&mut self, on: bool, cx: &mut Context<Self>) {
        if let Tables::Ready { checked, .. } = &mut self.tables {
            for at in &self.tables_shown {
                checked[*at] = on;
            }
        }
        cx.notify();
    }

    // ---- searching -------------------------------------------------------------------------------------------

    /// The Find button: asks first on a connection that wants it (Production), then searches.
    pub(in crate::app) fn request(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.searching() {
            return;
        }
        let text = self.text.read(cx).value().to_string();
        // What is wrong with the text is said at the input, once, before any session is opened.
        self.input_error = if text.is_empty() {
            Some(t!("find_data.empty_text").into_owned())
        } else if text.contains('\0') {
            Some(t!("find_data.nul_text").into_owned())
        } else if self.mode == MatchMode::Regex {
            regex::Regex::new(&text).err().map(|error| t!("find_data.bad_regex", error = error.to_string().lines().last().unwrap_or_default().trim().to_owned()).into_owned())
        } else {
            None
        };
        if self.input_error.is_some() {
            return cx.notify();
        }
        let Tables::Ready { names, checked } = &self.tables else { return };
        if names.is_empty() {
            self.notice = Some((t!("find_data.no_tables").into_owned(), true));
            return cx.notify();
        }
        if !checked.iter().any(|flag| *flag) {
            self.notice = Some((t!("find_data.nothing_checked").into_owned(), true));
            return cx.notify();
        }
        let Some(connection) = self.connections.get(self.connection).map(|connection| connection.id.clone()) else { return };
        let gate = self.root.read_with(cx, |root, _| root.find_data_gate(&connection)).ok();
        match gate {
            Some(gate) if gate.confirm => self.confirm(gate.subject, window, cx),
            _ => self.begin(cx),
        }
    }

    /// The question a Production connection (or one that confirms executions) is asked first.
    fn confirm(&mut self, subject: String, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let view = view.clone();
            dialog
                .width(px(480.0))
                .title(t!("find_data.confirm_title").into_owned())
                .child(div().debug_selector(|| "find-confirm-subject".into()).child(t!("find_data.confirm_body", subject = subject.clone()).into_owned()))
                .button_props(DialogButtonProps::default().ok_text(t!("find_data.confirm_run").into_owned()))
                .confirm()
                .footer(
                    DialogFooter::new()
                        .child(div().debug_selector(|| "find-confirm-cancel".into()).child(DialogClose::new().trigger(|button| button.label(t!("find_data.confirm_cancel").into_owned()))))
                        .child(div().debug_selector(|| "find-confirm-run".into()).child(DialogAction::new().child(Button::new("find-confirm-run").label(t!("find_data.confirm_run").into_owned()).primary()))),
                )
                .on_ok(move |_, _, cx| {
                    let _ = view.update(cx, |this, cx| this.begin(cx));
                    true
                })
        });
    }

    /// Starts the search on sessions of its own.
    fn begin(&mut self, cx: &mut Context<Self>) {
        if self.searching() {
            return;
        }
        let (Some(namespace), Some(connection)) = (self.current_namespace().cloned(), self.connections.get(self.connection).cloned()) else { return };
        let Tables::Ready { names, checked } = &self.tables else { return };
        let tables: Vec<String> = names.iter().zip(checked).filter(|(_, on)| **on).map(|(name, _)| name.to_string()).collect();
        let options = SearchOptions { text: self.text.read(cx).value().to_string(), mode: self.mode, case_sensitive: self.case_sensitive, json: self.json, legacy_regex: false };
        let production = self.root.read_with(cx, |root, _| root.find_data_gate(&connection.id).production).unwrap_or(true);
        // A Production connection is searched one table at a time.
        let lanes = if production { 1 } else { run::LANES }.min(tables.len().max(1));
        let mut sources = Vec::new();
        for _ in 0..lanes {
            match self.root.read_with(cx, |root, _| root.find_data_source(&connection.id)) {
                Ok(Ok(source)) => sources.push(source),
                Ok(Err(message)) => {
                    self.phase = Phase::Failed(message);
                    return cx.notify();
                }
                Err(_) => return,
            }
        }
        self.controls = sources.iter().map(|_| Arc::new(ApplyControl::default())).collect();
        let lanes: Vec<(FindSource, Arc<ApplyControl>)> = sources.into_iter().zip(self.controls.iter().cloned()).collect();
        self.run += 1;
        let run = self.run;
        self.input_error = None;
        self.phase = Phase::Searching;
        self.counts = Counts { searched: 0, total: tables.len(), hits: 0 };
        self.groups.clear();
        self.rows.clear();
        self.selected = None;
        self.sql_shown = None;
        self.notice = None;
        self.searched = Some(options.clone());
        let job = Job { qualifier: qualifier_of(connection.kind, &namespace.database, &namespace.schema), namespace, kind: connection.kind, tables, options, lanes, timeout: run::TABLE_TIMEOUT };
        let (sender, receiver) = smol::channel::unbounded::<Event>();
        let work = cx.background_executor().spawn(async move {
            smol::unblock(move || run::run(job, &|event| {
                let _ = sender.send_blocking(event);
            }))
            .await
        });
        let task = cx.spawn(async move |this, cx| {
            // Everything that has arrived is applied together: one repaint per batch.
            while let Ok(first) = receiver.recv().await {
                let mut batch = vec![first];
                while let Ok(event) = receiver.try_recv() {
                    batch.push(event);
                }
                if this.update(cx, |this, cx| this.apply(run, batch, cx)).is_err() {
                    break;
                }
            }
        });
        self.tasks = vec![cx.spawn(async move |_, _| work.await), task];
        cx.notify();
    }

    fn apply(&mut self, run: u64, events: Vec<Event>, cx: &mut Context<Self>) {
        if run != self.run || !self.searching() {
            return;
        }
        for event in events {
            match event {
                Event::Table(done) => self.add_table(done),
                Event::Fatal(message) => {
                    self.phase = Phase::Failed(message);
                    self.controls.clear();
                }
                Event::Finished => {
                    if self.searching() {
                        self.phase = Phase::Done;
                    }
                    self.controls.clear();
                }
            }
        }
        cx.notify();
    }

    fn add_table(&mut self, done: TableDone) {
        self.counts.searched += 1;
        self.counts.hits += done.hits.len();
        if done.hits.is_empty() && done.error.is_none() {
            return;
        }
        let group = self.groups.len();
        self.rows.push(Row::Header(group));
        self.rows.extend((0..done.hits.len()).map(|hit| Row::Hit(group, hit)));
        if done.error.is_some() {
            self.rows.push(Row::Error(group));
        }
        self.groups.push(Group { table: done.table.into(), sql: done.sql, key: done.key, hits: done.hits, error: done.error, limited: done.limited });
    }

    /// Stops the search: no table starts, the statements in flight are cancelled and the sessions go. What was found stays.
    fn cancel_search(&mut self, show: bool, cx: &mut Context<Self>) {
        let controls = std::mem::take(&mut self.controls);
        for control in controls {
            cx.background_executor().spawn(async move { smol::unblock(move || control.cancel()).await }).detach();
        }
        if self.searching() {
            self.run += 1;
            self.tasks.clear();
            self.phase = Phase::Cancelled;
            if show {
                cx.notify();
            }
        }
    }

    // ---- the hits --------------------------------------------------------------------------------------------

    fn select_row(&mut self, at: usize, cx: &mut Context<Self>) {
        self.selected = Some(at);
        cx.notify();
    }

    fn move_selection(&mut self, by: isize, cx: &mut Context<Self>) {
        let hits: Vec<usize> = self.rows.iter().enumerate().filter(|(_, row)| matches!(row, Row::Hit(..))).map(|(at, _)| at).collect();
        if hits.is_empty() {
            return;
        }
        let current = self.selected.and_then(|selected| hits.iter().position(|at| *at == selected));
        let next = match current {
            Some(current) => (current as isize + by).clamp(0, hits.len() as isize - 1) as usize,
            None => 0,
        };
        self.selected = Some(hits[next]);
        self.list_scroll.scroll_to_item(hits[next], gpui::ScrollStrategy::Center);
        cx.notify();
    }

    /// The WHERE that picks the row of a hit: its primary key, else the value of the cell that matched. Written the way the user's own
    /// session reads SQL (its dialect and `sql_mode`), with the engine's spelling of a byte string.
    fn row_filter(&self, group: &Group, hit: &Hit, cx: &gpui::App) -> Option<String> {
        let connection = self.connections.get(self.connection)?.id.clone();
        let (dialect, binary) = self
            .root
            .read_with(cx, |root, _| (root.sql_dialect_for_connection(&connection), root.binary_literal_for_connection(&connection)))
            .ok()?;
        let dialect = dialect.unwrap_or_else(|| SqlDialect::for_kind(self.kind));
        if !group.key.is_empty() {
            return sql::key_filter(dialect, binary, &group.key, &hit.key);
        }
        let cell = hit.cells.first()?;
        let quoted = dialect.checked_quote(&cell.column).ok()?;
        match &cell.value {
            Some(value) if cell.kind != sql::ColKind::Json => {
                let data_type = if cell.kind == sql::ColKind::Number { "numeric" } else { "text" };
                Some(format!("{quoted} = {}", sql::value_literal(dialect, binary, data_type, value)?))
            }
            // A value too long to keep, or JSON: the rows that match the search in that column.
            _ => sql::predicate(self.kind, &quoted, cell.kind, self.searched.as_ref()?).ok().flatten(),
        }
    }

    /// Double-click or Enter: the table in a data tab, filtered to the row.
    fn open_row(&mut self, at: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Row::Hit(group, hit)) = self.rows.get(at).copied() else { return };
        let (Some(group), Some(namespace)) = (self.groups.get(group), self.current_namespace().cloned()) else { return };
        let Some(filter) = self.row_filter(group, &group.hits[hit], cx) else { return };
        let table = group.table.to_string();
        let _ = self.root.update(cx, |root, cx| root.open_found_row(&namespace, &table, &filter, window, cx));
    }

    fn open_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(at) = self.selected {
            self.open_row(at, window, cx);
        }
    }

    /// Copy SQL of a table: the SELECT is copied and shown under the list.
    pub(in crate::app) fn copy_sql(&mut self, group: usize, cx: &mut Context<Self>) {
        let Some((table, sql)) = self.groups.get(group).and_then(|group| group.sql.as_ref().map(|sql| (group.table.clone(), format!("{sql};")))) else { return };
        cx.write_to_clipboard(ClipboardItem::new_string(sql.clone()));
        self.sql_shown = Some((table, sql));
        cx.notify();
    }

    // ---- what the tests read -----------------------------------------------------------------------------------

    #[cfg(test)]
    pub(in crate::app) fn snapshot(&self, cx: &gpui::App) -> Snapshot {
        Snapshot {
            phase: format!("{:?}", self.phase),
            searching: self.searching(),
            searched: self.counts.searched,
            total: self.counts.total,
            hits: self.counts.hits,
            groups: self.groups.iter().map(|group| (group.table.to_string(), group.hits.len(), group.error.clone())).collect(),
            rows: self.rows.len(),
            selected: self.selected,
            tables: match &self.tables {
                Tables::Ready { names, checked } => names.iter().zip(checked).map(|(name, on)| (name.to_string(), *on)).collect(),
                _ => Vec::new(),
            },
            tables_shown: self.tables_shown.iter().filter_map(|at| match &self.tables {
                Tables::Ready { names, .. } => names.get(*at).map(|name| name.to_string()),
                _ => None,
            }).collect(),
            input_error: self.input_error.clone(),
            tables_loading: matches!(self.tables, Tables::Loading),
            modes: self.modes.clone(),
            mode: self.mode,
            namespace: self.current_namespace().cloned(),
            connection: self.connections.get(self.connection).map(|connection| connection.name.to_string()).unwrap_or_default(),
            text: self.text.read(cx).value().to_string(),
            sql_shown: self.sql_shown.as_ref().map(|(_, sql)| sql.clone()),
            notice: self.notice.clone(),
            case_sensitive: self.case_sensitive,
            lanes: self.controls.len(),
        }
    }

    /// Captures: the table filter's panel open.
    #[cfg(all(test, feature = "bench"))]
    pub(in crate::app) fn open_tables_panel_for_test(&mut self, cx: &mut Context<Self>) {
        self.tables_open = true;
        cx.notify();
    }

    #[cfg(all(test, feature = "bench"))]
    pub(in crate::app) fn close_tables_panel_for_test(&mut self, cx: &mut Context<Self>) {
        self.tables_open = false;
        cx.notify();
    }

    /// A scenario's result in place of a search.
    #[cfg(feature = "ui-scenarios")]
    pub(super) fn show_results(&mut self, text: &str, total: usize, done: Vec<TableDone>, window: &mut Window, cx: &mut Context<Self>) {
        self.text.update(cx, |state, cx| state.set_value(text.to_owned(), window, cx));
        self.searched = Some(SearchOptions { text: text.to_owned(), mode: self.mode, ..SearchOptions::default() });
        self.counts = Counts { searched: 0, total, hits: 0 };
        for table in done {
            self.add_table(table);
        }
        self.counts.searched = total;
        self.phase = Phase::Done;
        self.selected = self.rows.iter().position(|row| matches!(row, Row::Hit(..)));
        cx.notify();
    }

    #[cfg(feature = "ui-scenarios")]
    pub(super) fn show_tables(&mut self, names: Vec<&str>, cx: &mut Context<Self>) {
        let checked = vec![true; names.len()];
        self.tables = Tables::Ready { names: names.into_iter().map(SharedString::from).collect(), checked };
        self.filter_tables(cx);
    }
}

/// What the tests read of a tab.
#[cfg(test)]
#[derive(Debug, Clone)]
pub(in crate::app) struct Snapshot {
    pub(in crate::app) phase: String,
    pub(in crate::app) searching: bool,
    pub(in crate::app) searched: usize,
    pub(in crate::app) total: usize,
    pub(in crate::app) hits: usize,
    /// `(table, hits, error)` of each group.
    pub(in crate::app) groups: Vec<(String, usize, Option<String>)>,
    pub(in crate::app) rows: usize,
    pub(in crate::app) selected: Option<usize>,
    pub(in crate::app) tables: Vec<(String, bool)>,
    pub(in crate::app) tables_loading: bool,
    /// The names the table filter lets through.
    pub(in crate::app) tables_shown: Vec<String>,
    pub(in crate::app) input_error: Option<String>,
    pub(in crate::app) modes: Vec<MatchMode>,
    pub(in crate::app) mode: MatchMode,
    pub(in crate::app) namespace: Option<Namespace>,
    pub(in crate::app) connection: String,
    pub(in crate::app) text: String,
    pub(in crate::app) sql_shown: Option<String>,
    pub(in crate::app) notice: Option<(String, bool)>,
    pub(in crate::app) case_sensitive: bool,
    pub(in crate::app) lanes: usize,
}

impl Drop for FindDataView {
    /// Closing the tab stops the search: no table starts, the statements in flight are cancelled, the sessions are let go of.
    fn drop(&mut self) {
        let controls = std::mem::take(&mut self.controls);
        if !controls.is_empty() {
            // A driver cancel is a round trip: not on the UI thread.
            std::thread::spawn(move || controls.iter().for_each(|control| control.cancel()));
        }
    }
}

/// A hit's cell: the column and the text with the match highlighted.
fn cell_element(column: &str, text: &str, range: Range<usize>) -> gpui::Div {
    let highlight = HighlightStyle { background_color: Some(theme::find_match_current().into()), color: Some(theme::text().into()), font_weight: Some(gpui::FontWeight::BOLD), ..Default::default() };
    let shown = StyledText::new(SharedString::from(text.to_owned())).with_highlights([(range, highlight)]);
    div().flex().items_center().gap(px(4.0)).min_w_0().flex_shrink(1.0).child(div().flex_shrink_0().text_color(theme::text_muted()).child(format!("{column}:"))).child(div().min_w_0().truncate().child(shown))
}

impl FindDataView {
    fn render_row(&mut self, at: usize, cx: &mut Context<Self>) -> gpui::AnyElement {
        let tab_id = self.tab_id;
        match self.rows[at] {
            Row::Header(group) => {
                let data = &self.groups[group];
                let count = match data.hits.len() {
                    _ if data.limited => t!("find_data.rows_limited", count = sql::ROW_LIMIT).into_owned(),
                    0 => String::new(),
                    1 => t!("find_data.row_one").into_owned(),
                    n => t!("find_data.rows", count = n).into_owned(),
                };
                div()
                    .id(("find-header", at))
                    .debug_selector(move || format!("find-header-{at}"))
                    .w_full()
                    .h(px(HEADER_HEIGHT))
                    .px(px(12.0))
                    .pr(crate::ui::SCROLLBAR_GUTTER)
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .bg(theme::surface())
                    .border_b_1()
                    .border_color(theme::border())
                    .child(Icon::empty().path("icons/table.svg").size(px(13.0)).text_color(theme::icon_table()))
                    .child(div().text_size(px(12.5)).font_weight(gpui::FontWeight::SEMIBOLD).child(data.table.clone()))
                    .child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(count))
                    .child(div().flex_1())
                    .children(data.sql.is_some().then(|| {
                        Button::new(("find-copy", group as u64))
                            .debug_selector(move || format!("find-copy-{at}"))
                            .label(t!("find_data.copy_sql").into_owned())
                            .compact()
                            .ghost()
                            .on_click(cx.listener(move |this, _, _, cx| this.copy_sql(group, cx)))
                    }))
                    .into_any_element()
            }
            Row::Error(group) => div()
                .id(("find-error", at))
                .debug_selector(move || format!("find-error-{at}"))
                .w_full()
                .h(px(ROW_HEIGHT))
                .px(px(28.0))
                .flex()
                .items_center()
                .text_size(px(11.5))
                .text_color(theme::danger())
                .child(div().truncate().child(self.groups[group].error.clone().unwrap_or_default()))
                .into_any_element(),
            Row::Hit(group, hit) => {
                let data = &self.groups[group];
                let found = &data.hits[hit];
                let key = data.key.iter().zip(&found.key).map(|((column, _), value)| format!("{column}={}", value.as_deref().unwrap_or("NULL"))).collect::<Vec<_>>().join(", ");
                let selected = self.selected == Some(at);
                let _ = tab_id;
                div()
                    .id(("find-hit", at))
                    .debug_selector(move || format!("find-hit-{at}"))
                    .w_full()
                    .h(px(ROW_HEIGHT))
                    .px(px(28.0))
                    .flex()
                    .items_center()
                    .gap(px(12.0))
                    .overflow_hidden()
                    .text_size(px(12.0))
                    .when(selected, |row| row.bg(theme::selected()))
                    .hover(|style| style.bg(theme::hover()))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            window.focus(&this.focus, cx);
                            this.select_row(at, cx);
                            if event.click_count >= 2 {
                                this.open_row(at, window, cx);
                            }
                        }),
                    )
                    .children((!key.is_empty()).then(|| div().flex_shrink_0().text_color(theme::text_muted()).child(key)))
                    .children(found.cells.iter().map(|cell| cell_element(&cell.column, &cell.text, cell.range.clone())))
                    .into_any_element()
            }
        }
    }
}

impl Render for FindDataView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_id = self.tab_id;
        let searching = self.searching();
        let progress = match self.phase {
            Phase::Searching => Some(t!("find_data.progress", done = self.counts.searched, total = self.counts.total, hits = self.counts.hits).into_owned()),
            Phase::Done => Some(t!("find_data.finished", total = self.counts.total, hits = self.counts.hits).into_owned()),
            Phase::Cancelled => Some(t!("find_data.cancelled", done = self.counts.searched, total = self.counts.total, hits = self.counts.hits).into_owned()),
            _ => None,
        };
        let can_find = !searching && matches!(self.tables, Tables::Ready { .. });
        let option = |id: &'static str, label: std::borrow::Cow<'static, str>, checked: bool, cx: &mut Context<Self>, set: fn(&mut Self, bool)| {
            div().debug_selector(move || id.into()).child(Checkbox::new((id, tab_id)).label(label.into_owned()).checked(checked).on_click(cx.listener(move |this, value: &bool, _, cx| {
                set(this, *value);
                cx.notify();
            })))
        };
        let tables_label = match &self.tables {
            Tables::Loading => t!("find_data.tables_loading").into_owned(),
            Tables::Failed(_) => t!("find_data.tables_failed", error = "").into_owned().trim_end_matches(": ").to_owned(),
            Tables::Ready { names, checked } => {
                let on = checked.iter().filter(|flag| **flag).count();
                if on == names.len() {
                    t!("find_data.tables_all", count = names.len()).into_owned()
                } else {
                    t!("find_data.tables_some", checked = on, count = names.len()).into_owned()
                }
            }
        };
        let toolbar = div()
            .flex_shrink_0()
            .px(px(12.0))
            .py(px(8.0))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .bg(theme::chrome())
            .border_b_1()
            .border_color(theme::border())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(Icon::empty().path("icons/search.svg").size(px(16.0)).text_color(theme::accent()))
                    .child(div().debug_selector(|| "find-text".into()).flex_1().min_w(px(240.0)).child(Input::new(&self.text).small()))
                    .child(Button::new(("find-run", tab_id)).debug_selector(|| "find-run".into()).label(t!("find_data.find").into_owned()).compact().primary().disabled(!can_find).on_click(cx.listener(|this, _, window, cx| this.request(window, cx))))
                    .child(Button::new(("find-cancel", tab_id)).debug_selector(|| "find-cancel".into()).label(t!("find_data.cancel").into_owned()).compact().disabled(!searching).on_click(cx.listener(|this, _, _, cx| this.cancel_search(true, cx))))
                    .children(progress.map(|text| div().debug_selector(|| "find-progress".into()).text_size(px(11.5)).text_color(theme::text_muted()).child(text))),
            )
            .children(self.input_error.clone().map(|error| div().debug_selector(|| "find-input-error".into()).pl(px(26.0)).text_size(px(11.5)).text_color(theme::danger()).child(error)))
            // Everything of the scope on one row; it wraps below what fits.
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x(px(12.0))
                    .gap_y(px(6.0))
                    .child(div().debug_selector(|| "find-mode".into()).w(px(120.0)).child(Select::new(&self.mode_select).small().w_full().menu_max_h(px(200.0))))
                    .child(option("find-case", t!("find_data.case_sensitive"), self.case_sensitive, cx, |this, value| this.case_sensitive = value))
                    .child(option("find-json", t!("find_data.json_columns"), self.json, cx, |this, value| this.json = value))
                    .child(div().debug_selector(|| "find-connection".into()).w(px(150.0)).child(Select::new(&self.connection_select).small().w_full().menu_max_h(px(260.0))))
                    .child(div().debug_selector(|| "find-namespace".into()).w(px(170.0)).child(Select::new(&self.namespace_select).small().w_full().menu_max_h(px(260.0))))
                    .child(
                        Button::new(("find-tables", tab_id))
                            .debug_selector(|| "find-tables".into())
                            .label(tables_label)
                            .compact()
                            .outline()
                            .dropdown_caret(true)
                            .selected(self.tables_open)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.tables_open = !this.tables_open;
                                cx.notify();
                            })),
                    ),
            );
        let tables_panel = (self.tables_open).then(|| {
            let (count, on) = match &self.tables {
                Tables::Ready { names, checked } => (names.len(), checked.iter().filter(|flag| **flag).count()),
                _ => (0, 0),
            };
            let shown = self.tables_shown.len();
            // Tall enough for what is shown, at most 240.
            let list_height = (shown as f32 * 24.0).clamp(24.0, 240.0);
            let list: gpui::AnyElement = match &self.tables {
                Tables::Ready { names, .. } if !names.is_empty() => div()
                    .relative()
                    .h(px(list_height))
                    .child(
                        uniform_list(
                            "find-table-list",
                            shown,
                            cx.processor(move |this, range: Range<usize>, _, cx| {
                                let Tables::Ready { names, checked } = &this.tables else { return Vec::new() };
                                range
                                    .filter_map(|row| this.tables_shown.get(row).copied())
                                    .map(|at| {
                                        let (name, on) = (names[at].clone(), checked[at]);
                                        let long = name.len() > 60;
                                        let tip = name.clone();
                                        // The row is as wide as the list; what is clickable is as wide as the name (cut with an ellipsis
                                        // when it is very long, and then it has a tooltip).
                                        div().h(px(24.0)).px(px(8.0)).flex().items_center().child(
                                            div()
                                                .id(("find-table-item", at))
                                                .debug_selector(move || format!("find-table-{at}"))
                                                .max_w(px(560.0))
                                                .overflow_hidden()
                                                .text_ellipsis()
                                                .whitespace_nowrap()
                                                .when(long, |item| item.tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(tip.clone()).build(window, cx)))
                                                .child(Checkbox::new(("find-table-box", at)).label(name).checked(on).on_click(cx.listener(move |this, value: &bool, _, cx| this.set_table(at, *value, cx)))),
                                        )
                                    })
                                    .collect::<Vec<_>>()
                            }),
                        )
                        .track_scroll(&self.tables_scroll)
                        .size_full(),
                    )
                    .child(Scrollbar::vertical(&self.tables_scroll))
                    .into_any_element(),
                Tables::Failed(message) => div().p(px(8.0)).text_size(px(11.5)).text_color(theme::danger()).child(t!("find_data.tables_failed", error = message.clone()).into_owned()).into_any_element(),
                Tables::Loading => div().p(px(8.0)).text_size(px(11.5)).text_color(theme::text_muted()).child(t!("find_data.tables_loading").into_owned()).into_any_element(),
                Tables::Ready { .. } => div().p(px(8.0)).text_size(px(11.5)).text_color(theme::text_muted()).child(t!("find_data.no_tables").into_owned()).into_any_element(),
            };
            div()
                .debug_selector(|| "find-tables-panel".into())
                .flex_shrink_0()
                .flex()
                .flex_col()
                .border_b_1()
                .border_color(theme::border())
                .child(
                    div()
                        .h(px(36.0))
                        .px(px(12.0))
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(div().debug_selector(|| "find-tables-filter".into()).w(px(220.0)).child(Input::new(&self.tables_filter).small().cleanable(true)))
                        .child(Button::new(("find-all", tab_id)).debug_selector(|| "find-all".into()).label(t!("find_data.select_all").into_owned()).compact().ghost().on_click(cx.listener(|this, _, _, cx| this.set_all_tables(true, cx))))
                        .child(Button::new(("find-none", tab_id)).debug_selector(|| "find-none".into()).label(t!("find_data.select_none").into_owned()).compact().ghost().on_click(cx.listener(|this, _, _, cx| this.set_all_tables(false, cx))))
                        .child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(if shown == count { format!("{on} / {count}") } else { format!("{on} / {count} · {shown}") })),
                )
                .child(list)
        });
        let message = match (&self.phase, &self.notice) {
            (Phase::Failed(error), _) => Some((error.clone(), true)),
            (_, Some(notice)) => Some(notice.clone()),
            _ => None,
        };
        let body: gpui::AnyElement = if self.rows.is_empty() {
            let (text, failed) = match (&self.phase, message) {
                (_, Some((text, failed))) => (text, failed),
                (Phase::Idle, _) => (t!("find_data.idle").into_owned(), false),
                (Phase::Searching, _) => (progress_text(&self.counts), false),
                _ => (t!("find_data.no_hits").into_owned(), false),
            };
            div()
                .debug_selector(|| "find-empty".into())
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .px(px(24.0))
                .text_size(px(12.0))
                .text_color(if failed { theme::danger() } else { theme::text_muted() })
                .child(text)
                .into_any_element()
        } else {
            let count = self.rows.len();
            div()
                .size_full()
                .relative()
                .when_some(message, |body, (text, failed)| {
                    body.child(div().absolute().bottom(px(4.0)).right(px(12.0)).text_size(px(11.5)).text_color(if failed { theme::danger() } else { theme::text_muted() }).child(text))
                })
                .child(uniform_list("find-hits", count, cx.processor(|this, range: Range<usize>, _, cx| range.map(|at| this.render_row(at, cx)).collect::<Vec<_>>())).track_scroll(&self.list_scroll).size_full())
                .child(Scrollbar::vertical(&self.list_scroll))
                .into_any_element()
        };
        let sql_strip = self.sql_shown.as_ref().map(|(table, sql)| {
            div()
                .debug_selector(|| "find-sql".into())
                .flex_shrink_0()
                .max_h(px(140.0))
                .overflow_hidden()
                .px(px(12.0))
                .py(px(6.0))
                .flex()
                .flex_col()
                .gap(px(4.0))
                .border_t_1()
                .border_color(theme::border())
                .bg(theme::surface())
                .child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(t!("find_data.sql_copied", table = table.to_string()).into_owned()))
                .child(div().font_family("Menlo").text_size(px(11.5)).child(sql.clone()))
        });
        div()
            .id(("find-data-view", tab_id))
            .debug_selector(|| "find-data-view".into())
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme::background())
            .text_size(px(12.0))
            .text_color(theme::text())
            .child(toolbar)
            .children(tables_panel)
            .child(
                div()
                    .id("find-results")
                    .debug_selector(|| "find-results".into())
                    .key_context("FindData")
                    .track_focus(&self.focus)
                    .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                        match event.keystroke.key.as_str() {
                            "down" => this.move_selection(1, cx),
                            "up" => this.move_selection(-1, cx),
                            "enter" => this.open_selected(window, cx),
                            _ => return,
                        }
                        cx.stop_propagation();
                    }))
                    .flex_1()
                    .min_h_0()
                    .child(body),
            )
            .children(sql_strip)
    }
}

fn progress_text(counts: &Counts) -> String {
    t!("find_data.progress", done = counts.searched, total = counts.total, hits = counts.hits).into_owned()
}

impl FindDataView {
    /// The schema the search is set to ("Reopen Closed Tab" opens it again on it).
    pub(in crate::app) fn namespace(&self) -> Option<&Namespace> {
        self.namespaces.get(self.namespace?)
    }
}

/// The hooks of the soak driver (`--features soak`): the same Find button the user presses.
#[cfg(feature = "soak")]
impl FindDataView {
    /// Types `text` and presses Find; `false` while the tables are not read yet.
    pub(in crate::app) fn soak_search(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !matches!(self.tables, Tables::Ready { .. }) {
            return false;
        }
        self.text.update(cx, |input, cx| input.set_value(text.to_owned(), window, cx));
        self.request(window, cx);
        true
    }

    /// `loading`, `ready`, `searching`, `done`, or the failure.
    pub(in crate::app) fn soak_phase(&self) -> String {
        match (&self.tables, &self.phase) {
            (Tables::Failed(message), _) | (_, Phase::Failed(message)) => format!("failed: {message}"),
            (Tables::Loading, _) => "loading".into(),
            (_, Phase::Searching) => "searching".into(),
            (_, Phase::Done) => "done".into(),
            _ => "ready".into(),
        }
    }
}
