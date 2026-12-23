//! The Data Compare tab: its entity, what its controls do, and how it looks.
//!
//! Top to bottom: the source table, the target (a connection, a schema and a table `Select`), the options (key, columns left out,
//! float tolerance, mode, guarded updates), the chips that count the differences and filter the grid, the differences (a
//! `gpui-component` `DataTable`: it builds only the rows and columns in view; a row is text and a checkbox element, with no entity,
//! listener or timer of its own), the script once Preview was pressed, and the actions.
//!
//! The two tables are read (and walked) on a worker thread; the tab hears the tally over a channel, at most every 120 ms, and Cancel
//! is the flag the walk looks at between pages (and the driver's cancel of the statement in flight). The differences are one
//! `Arc<Compared>`; "include in the script" is a `Vec<bool>` owned by the grid's delegate. At most 100,000 rows are kept: the rest are
//! only counted, and the script of a diff that big is made by a second pass that streams it to a file.

use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use gpui::{uniform_list, ClipboardItem, Entity, SharedString, Subscription, Task, UniformListScrollHandle, WeakEntity};
use gpui_component::dialog::{DialogAction, DialogButtonProps, DialogClose, DialogFooter};
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::table::{Column, DataTable, TableDelegate, TableState};
use gpui_component::IndexPath;

use super::super::data_transfer::reader::Query;
use super::super::data_transfer::{Namespace, TargetConnection};
use super::super::structure_edit::apply::{ApplyControl, TableOrigin};
use super::super::*;
use super::core::script::{script_statements, text_of, ScriptCounts, ScriptOptions, ScriptTarget, Statement};
use super::core::spill::Spill;
use super::core::{CompareError, DiffStore, Plan, Side, Status, Tally};
use super::read::TableInfo;
use super::pair;
use super::run::{self, Job, Mode, SideJob};
use super::RememberedOptions;
use scopes::Many;
pub(in crate::app) use scopes::Scope;
use crate::connections::ConnectionKind;
use crate::sql_ddl::compare::one_line;
use crate::sql_ddl::{Change, TableId};
use crate::sql_table::SqlDialect;

/// What a Production question does once it is answered.
type Then = Box<dyn FnOnce(&mut DataCompareView, &mut Context<DataCompareView>)>;

/// The most rows Execute hands to the review dialog.
pub(super) const EXECUTE_LIMIT: u64 = 50_000;
/// Lines of the script the tab shows (the whole script is what Copy, Open in editor and Save use).
const PREVIEW_LINES: usize = 4_000;
const MODES: [Mode; 3] = [Mode::Auto, Mode::Merge, Mode::Partition];
/// The chips, in the order of `show`.
const STATUSES: [Status; 3] = [Status::Different, Status::OnlySource, Status::OnlyTarget];

fn mode_label(mode: Mode) -> std::borrow::Cow<'static, str> {
    match mode {
        Mode::Auto => t!("data_compare.mode_auto"),
        Mode::Merge => t!("data_compare.mode_merge"),
        Mode::Partition => t!("data_compare.mode_partition"),
    }
}

fn status_label(status: Status) -> std::borrow::Cow<'static, str> {
    match status {
        Status::Different => t!("data_compare.different"),
        Status::OnlySource => t!("data_compare.only_source"),
        Status::OnlyTarget => t!("data_compare.only_target"),
    }
}

fn status_color(status: Status) -> gpui::Rgba {
    match status {
        Status::Different => theme::accent(),
        Status::OnlySource => theme::success(),
        Status::OnlyTarget => theme::danger(),
    }
}

/// A table being read: the catalog's answer, when it came.
enum Load {
    Idle,
    Loading,
    Ready(Arc<TableInfo>),
    Failed(String),
}

impl Load {
    fn ready(&self) -> Option<&Arc<TableInfo>> {
        match self {
            Self::Ready(info) => Some(info),
            _ => None,
        }
    }
}

enum Phase {
    Idle,
    Running(Tally),
    Ready,
    Failed(String),
}

/// What a finished compare keeps: the differences and everything a second pass or the script needs.
pub(super) struct Compared {
    pub(super) store: DiffStore,
    pub(super) tally: Tally,
    pub(super) plan: Plan,
    pub(super) mode: Mode,
    pub(super) fell_back: bool,
    pub(super) snapshots: Vec<(Side, &'static str)>,
    /// Columns only one table has (not compared).
    pub(super) only_source: Vec<String>,
    pub(super) only_target: Vec<String>,
    pub(super) setup: Setup,
}

/// What the compare was made of: the sides as they were when Compare was pressed, whatever the controls say by the time Execute is.
#[derive(Clone)]
pub(super) struct Setup {
    pub(super) source: Namespace,
    pub(super) source_table: String,
    pub(super) source_query: Query,
    pub(super) target: Namespace,
    pub(super) target_table: String,
    pub(super) target_query: Query,
    /// The engine of the target table when it cannot roll back (see `TableInfo`).
    pub(super) no_rollback: Option<String>,
    pub(super) script_target: ScriptTarget,
    pub(super) target_label: String,
}

/// The rows the grid draws.
struct DiffDelegate {
    view: WeakEntity<DataCompareView>,
    compared: Option<Arc<Compared>>,
    /// Positions in `compared.store.rows` that pass the filters.
    shown: Vec<usize>,
    /// Whether each kept row is part of the script.
    included: Vec<bool>,
    /// The rows can be ticked into a script (the scope of one table); the other scopes only show them.
    selectable: bool,
    empty: SharedString,
}

impl TableDelegate for DiffDelegate {
    fn columns_count(&self, _: &gpui::App) -> usize {
        2 + self.compared.as_ref().map_or(0, |compared| compared.plan.columns.len())
    }

    fn rows_count(&self, _: &gpui::App) -> usize {
        self.shown.len()
    }

    fn column(&self, ix: usize, _: &gpui::App) -> Column {
        match ix {
            0 => Column::new("include", "").width(px(if self.selectable { 40.0 } else { 8.0 })).movable(false).resizable(false),
            1 => Column::new("status", t!("data_compare.column_status").into_owned()).width(px(120.0)).movable(false),
            _ => {
                let name = self.compared.as_ref().and_then(|compared| compared.plan.columns.get(ix - 2)).map(|column| column.name.clone()).unwrap_or_default();
                Column::new(format!("c{ix}"), name).width(px(170.0)).movable(false)
            }
        }
    }

    fn render_tr(&mut self, row_ix: usize, _: &mut Window, _: &mut Context<TableState<Self>>) -> gpui::Stateful<Div> {
        let row = div().id(("data-compare-row", row_ix));
        if row_ix < self.shown.len() {
            row.debug_selector(move || format!("data-compare-row-{row_ix}"))
        } else {
            row
        }
    }

    fn render_td(&mut self, row_ix: usize, col_ix: usize, _: &mut Window, _: &mut Context<TableState<Self>>) -> impl IntoElement {
        let Some((index, compared)) = self.shown.get(row_ix).copied().zip(self.compared.as_ref()) else { return div().into_any_element() };
        let row = &compared.store.rows[index];
        let cell = div().size_full().truncate().text_size(px(12.0)).text_color(theme::text()).debug_selector(move || format!("data-compare-cell-{row_ix}-{col_ix}"));
        match col_ix {
            0 if !self.selectable => div().into_any_element(),
            0 => {
                let view = self.view.clone();
                div()
                    .debug_selector(move || format!("data-compare-include-{row_ix}"))
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(Checkbox::new(("data-compare-include-box", index)).checked(self.included.get(index).copied().unwrap_or(false)).on_click(move |checked: &bool, _, cx| {
                        let checked = *checked;
                        let _ = view.update(cx, |this, cx| this.set_included(&[index], checked, cx));
                    }))
                    .into_any_element()
            }
            1 => cell.text_color(status_color(row.status)).child(status_label(row.status)).into_any_element(),
            _ => {
                let at = col_ix - 2;
                let show = |value: &Option<String>| -> SharedString { value.as_deref().map_or_else(|| SharedString::from("NULL"), |text| SharedString::from(text.to_owned())) };
                match (row.status, &row.source, &row.target) {
                    (Status::Different, Some(source), Some(target)) if row.changed.contains(&(at as u32)) => {
                        cell.text_color(theme::warning()).child(format!("{} \u{2192} {}", show(&target[at]), show(&source[at]))).into_any_element()
                    }
                    (_, Some(source), _) => cell.child(show(&source[at])).into_any_element(),
                    (_, None, Some(target)) => cell.child(show(&target[at])).into_any_element(),
                    _ => cell.into_any_element(),
                }
            }
        }
    }

    fn render_empty(&mut self, _: &mut Window, _: &mut Context<TableState<Self>>) -> impl IntoElement {
        div().size_full().flex().items_center().justify_center().text_size(px(12.0)).text_color(theme::text_muted()).child(self.empty.clone())
    }
}

/// The script as shown.
struct Preview {
    lines: Vec<SharedString>,
    counts: ScriptCounts,
    /// More lines than are shown.
    cut: bool,
    /// The longest line: the list is as wide as it, so a long one scrolls sideways instead of being cut.
    widest: Option<usize>,
}

impl Preview {
    /// The first [`PREVIEW_LINES`] lines of `text`.
    fn of(text: &str, counts: ScriptCounts) -> Self {
        let lines: Vec<SharedString> = text.lines().take(PREVIEW_LINES).map(|line| SharedString::from(line.to_owned())).collect();
        let widest = lines.iter().enumerate().max_by_key(|(_, line)| line.chars().count()).map(|(at, _)| at);
        Self { cut: text.lines().nth(PREVIEW_LINES).is_some(), lines, counts, widest }
    }
}

pub(in crate::app) struct DataCompareView {
    root: WeakEntity<AppRoot>,
    tab_id: u64,
    source: Namespace,
    source_table: String,
    source_kind: ConnectionKind,
    /// `connection · database.schema · table`.
    source_label: String,
    source_info: Load,
    connections: Vec<TargetConnection>,
    namespaces: Vec<Namespace>,
    target: Option<Namespace>,
    tables: Vec<String>,
    tables_loading: bool,
    target_table: Option<String>,
    target_info: Load,
    connection_select: Entity<SelectState<Vec<SharedString>>>,
    namespace_select: Entity<SelectState<Vec<SharedString>>>,
    table_select: Entity<SelectState<Vec<SharedString>>>,
    mode_select: Entity<SelectState<Vec<SharedString>>>,
    mode: Mode,
    key_input: Entity<InputState>,
    ignore_input: Entity<InputState>,
    tolerance_input: Entity<InputState>,
    guard_updates: bool,
    /// Which statuses the grid shows.
    show: [bool; 3],
    table: Entity<TableState<DiffDelegate>>,
    phase: Phase,
    /// The cancel of the run in flight.
    control: Option<Arc<ApplyControl>>,
    /// Orders runs and catalog reads: the answer of an older one is dropped.
    run: u64,
    compared: Option<Arc<Compared>>,
    /// The options or the tables changed since the grid was made.
    stale: bool,
    preview: Option<Preview>,
    script_scroll: UniformListScrollHandle,
    notice: Option<(String, bool)>,
    tasks: Vec<Task<()>>,
    preview_task: Option<Task<()>>,
    /// The most differing rows a compare keeps (a test makes it small).
    keep: usize,
    scope: Scope,
    many: Many,
    /// What a task being edited ticked and keyed by, until the lists it applies to are read.
    restore_ticks: Vec<String>,
    restore_key: Vec<String>,
    _subscriptions: Vec<Subscription>,
}

fn select_of(labels: Vec<SharedString>, selected: Option<usize>, window: &mut Window, cx: &mut Context<DataCompareView>) -> Entity<SelectState<Vec<SharedString>>> {
    cx.new(|cx| SelectState::new(labels, selected.map(|row| IndexPath::default().row(row)), window, cx))
}

fn names_of(text: &str) -> Vec<String> {
    text.split(',').map(str::trim).filter(|name| !name.is_empty()).map(str::to_owned).collect()
}

impl DataCompareView {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        root: WeakEntity<AppRoot>,
        tab_id: u64,
        source: Namespace,
        source_table: String,
        source_kind: ConnectionKind,
        connection_name: String,
        connections: Vec<TargetConnection>,
        options: RememberedOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let delegate = DiffDelegate { view: cx.entity().downgrade(), compared: None, shown: Vec::new(), included: Vec::new(), selectable: true, empty: t!("data_compare.not_compared").into_owned().into() };
        let table = cx.new(|cx| TableState::new(delegate, window, cx).col_resizable(true).col_movable(false).sortable(false).row_header(false));
        // The default target: the same connection (another table, or the same name in another schema).
        let selected_connection = connections.iter().position(|connection| connection.id == source.connection);
        let connection_select = select_of(connections.iter().map(|connection| connection.name.clone()).collect(), selected_connection, window, cx);
        let namespace_select = select_of(Vec::new(), None, window, cx);
        let table_select = select_of(Vec::new(), None, window, cx);
        let mode_select = select_of(MODES.iter().map(|mode| SharedString::from(mode_label(*mode).into_owned())).collect(), MODES.iter().position(|mode| *mode == options.mode), window, cx);
        let key_input = cx.new(|cx| InputState::new(window, cx).placeholder(t!("data_compare.key_placeholder").into_owned()));
        let ignore_input = cx.new(|cx| InputState::new(window, cx).placeholder(t!("data_compare.ignore_placeholder").into_owned()));
        let tolerance_input = cx.new(|cx| InputState::new(window, cx).placeholder("0"));
        let many = Many::new(source.clone(), source_kind, connections.iter().map(|connection| connection.name.clone()).collect(), selected_connection, window, cx);
        let mut subscriptions = vec![
            cx.subscribe_in(&connection_select, window, |this: &mut Self, select, event: &SelectEvent<Vec<SharedString>>, window, cx| {
                if matches!(event, SelectEvent::Confirm(Some(_))) {
                    let row = select.read(cx).selected_index(cx).map_or(0, |index| index.row);
                    this.choose_connection(row, window, cx);
                }
            }),
            cx.subscribe_in(&namespace_select, window, |this: &mut Self, select, event: &SelectEvent<Vec<SharedString>>, window, cx| {
                if matches!(event, SelectEvent::Confirm(Some(_))) {
                    let row = select.read(cx).selected_index(cx).map_or(0, |index| index.row);
                    this.choose_namespace(row, window, cx);
                }
            }),
            cx.subscribe_in(&table_select, window, |this: &mut Self, select, event: &SelectEvent<Vec<SharedString>>, _, cx| {
                if matches!(event, SelectEvent::Confirm(Some(_))) {
                    let row = select.read(cx).selected_index(cx).map_or(0, |index| index.row);
                    this.choose_table(row, cx);
                }
            }),
            cx.subscribe_in(&mode_select, window, |this: &mut Self, select, event: &SelectEvent<Vec<SharedString>>, _, cx| {
                if matches!(event, SelectEvent::Confirm(Some(_))) {
                    let row = select.read(cx).selected_index(cx).map_or(0, |index| index.row);
                    if let Some(mode) = MODES.get(row) {
                        this.mode = *mode;
                        this.mark_stale();
                        cx.notify();
                    }
                }
            }),
        ];
        subscriptions.extend(scopes::subscribe(&many, window, cx));
        let source_label = format!("{connection_name} \u{00B7} {} \u{00B7} {source_table}", source.label());
        Self {
            root,
            tab_id,
            source,
            source_table,
            source_kind,
            source_label,
            source_info: Load::Idle,
            connections,
            namespaces: Vec::new(),
            target: None,
            tables: Vec::new(),
            tables_loading: false,
            target_table: None,
            target_info: Load::Idle,
            connection_select,
            namespace_select,
            table_select,
            mode_select,
            mode: options.mode,
            key_input,
            ignore_input,
            tolerance_input,
            guard_updates: options.guard_updates,
            show: [true, true, true],
            table,
            phase: Phase::Idle,
            control: None,
            run: 0,
            compared: None,
            stale: false,
            preview: None,
            script_scroll: UniformListScrollHandle::new(),
            notice: None,
            tasks: Vec::new(),
            preview_task: None,
            keep: super::core::KEEP_LIMIT,
            scope: Scope::Table,
            many,
            restore_ticks: Vec::new(),
            restore_key: Vec::new(),
            _subscriptions: subscriptions,
        }
    }

    /// Reads the source table and lists the tables of the default target (the source's own schema). The app is being updated while this
    /// runs, so everything it holds that is needed is handed in.
    pub(super) fn start(&mut self, source_access: Result<super::read::Access, String>, target_access: Result<super::read::Access, String>, namespaces: Vec<Namespace>, window: &mut Window, cx: &mut Context<Self>) {
        // What a run that crashed left in the temporary folder goes now, not when the next compare spills.
        std::thread::spawn(|| super::core::spill::sweep_stale(&super::core::spill::default_parent()));
        // A tab a saved task of many tables or of queries opens has no table of its own.
        if !self.source_table.is_empty() {
            self.load_source(source_access, window, cx);
        }
        self.apply_namespaces(namespaces, Some(self.source.clone()), window, cx);
        self.load_tables(target_access, window, cx);
    }

    // ---- the catalog -------------------------------------------------------------------------------------------

    fn access(&self, connection: &str, cx: &gpui::App) -> Result<super::read::Access, String> {
        self.root.read_with(cx, |root, _| root.data_compare_access(connection)).unwrap_or_else(|_| Err(t!("data_compare.closing").into_owned()))
    }

    fn describe(access: Result<super::read::Access, String>, namespace: Namespace, table: String, cx: &mut Context<Self>) -> Task<Result<Option<TableInfo>, String>> {
        cx.background_executor().spawn(async move {
            smol::unblock(move || {
                let mut catalog = access?.catalog(&namespace)?;
                catalog.describe(&table)
            })
            .await
        })
    }

    fn load_source(&mut self, access: Result<super::read::Access, String>, window: &mut Window, cx: &mut Context<Self>) {
        self.source_info = Load::Loading;
        let work = Self::describe(access, self.source.clone(), self.source_table.clone(), cx);
        self.tasks.push(cx.spawn_in(window, async move |this, cx| {
            let result = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(Some(info)) => {
                        let key = info.key.join(", ");
                        this.source_info = Load::Ready(Arc::new(info));
                        this.key_input.update(cx, |input, cx| input.set_value(key, window, cx));
                    }
                    Ok(None) => this.source_info = Load::Failed(t!("data_compare.table_gone").into_owned()),
                    Err(message) => this.source_info = Load::Failed(message),
                }
                cx.notify();
            });
        }));
    }

    /// The schemas of the connection at `row`, the target among them (`prefer` when it is one).
    fn fill_namespaces(&mut self, row: usize, prefer: Option<Namespace>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(connection) = self.connections.get(row).cloned() else { return };
        let current = prefer.clone().unwrap_or_else(|| Namespace { connection: connection.id.clone(), database: String::new(), schema: String::new() });
        let namespaces = self.root.read_with(cx, |root, _| root.data_compare_namespaces(&connection.id, &current)).unwrap_or_default();
        self.apply_namespaces(namespaces, prefer, window, cx);
        let access = self.target.as_ref().map(|target| self.access(&target.connection, cx)).unwrap_or_else(|| Err(t!("data_compare.err_no_target").into_owned()));
        self.load_tables(access, window, cx);
    }

    /// Lists `namespaces` in the schema Select, the target among them (`prefer` when it is one).
    fn apply_namespaces(&mut self, namespaces: Vec<Namespace>, prefer: Option<Namespace>, window: &mut Window, cx: &mut Context<Self>) {
        self.target = prefer.filter(|prefer| namespaces.contains(prefer)).or_else(|| namespaces.first().cloned());
        let labels: Vec<SharedString> = namespaces.iter().map(Namespace::label).collect();
        let selected = self.target.as_ref().and_then(|target| namespaces.iter().position(|namespace| namespace == target)).map(|row| IndexPath::default().row(row));
        self.namespaces = namespaces;
        self.namespace_select.update(cx, |select, cx| {
            select.set_items(labels, window, cx);
            select.set_selected_index(selected, window, cx);
        });
    }

    fn choose_connection(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.fill_namespaces(row, None, window, cx);
        self.mark_stale();
        if self.scope != Scope::Table {
            self.many_side_changed(cx);
        }
        cx.notify();
    }

    fn choose_namespace(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(namespace) = self.namespaces.get(row) {
            self.target = Some(namespace.clone());
            let access = self.access(&namespace.connection.clone(), cx);
            self.load_tables(access, window, cx);
            self.mark_stale();
            if self.scope != Scope::Table {
                self.many_side_changed(cx);
            }
            cx.notify();
        }
    }

    /// The tables of the target schema; the one with the source's name is picked when there is one.
    fn load_tables(&mut self, access: Result<super::read::Access, String>, window: &mut Window, cx: &mut Context<Self>) {
        self.run += 1;
        let run = self.run;
        self.tables.clear();
        self.target_table = None;
        self.apply_filters(cx);
        self.target_info = Load::Idle;
        self.table_select.update(cx, |select, cx| {
            select.set_items(Vec::<SharedString>::new(), window, cx);
            select.set_selected_index(None, window, cx);
        });
        let Some(target) = self.target.clone() else { return };
        self.tables_loading = true;
        let work = cx.background_executor().spawn({
            let namespace = target.clone();
            async move { smol::unblock(move || access?.catalog(&namespace)?.tables()).await }
        });
        self.tasks.push(cx.spawn_in(window, async move |this, cx| {
            let result = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if run != this.run {
                    return;
                }
                this.tables_loading = false;
                match result {
                    Ok(names) => {
                        let labels: Vec<SharedString> = names.iter().cloned().map(SharedString::from).collect();
                        let same = names.iter().position(|name| *name == this.source_table).filter(|_| this.scope == Scope::Table && this.target.as_ref() != Some(&this.source));
                        this.tables = names;
                        this.table_select.update(cx, |select, cx| {
                            select.set_items(labels, window, cx);
                            select.set_selected_index(same.map(|row| IndexPath::default().row(row)), window, cx);
                        });
                        if let Some(row) = same {
                            this.choose_table(row, cx);
                        }
                        this.rebuild_pairs(cx);
                    }
                    Err(message) => this.notice = Some((message, true)),
                }
                cx.notify();
            });
        }));
    }

    fn choose_table(&mut self, row: usize, cx: &mut Context<Self>) {
        let (Some(name), Some(target)) = (self.tables.get(row).cloned(), self.target.clone()) else { return };
        self.target_table = Some(name.clone());
        self.target_info = Load::Loading;
        self.mark_stale();
        self.apply_filters(cx);
        let work = Self::describe(self.access(&target.connection, cx), target, name.clone(), cx);
        self.tasks.push(cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                if this.target_table.as_deref() != Some(name.as_str()) {
                    return;
                }
                this.target_info = match result {
                    Ok(Some(info)) => Load::Ready(Arc::new(info)),
                    Ok(None) => Load::Failed(t!("data_compare.table_gone").into_owned()),
                    Err(message) => Load::Failed(message),
                };
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn mark_stale(&mut self) {
        self.stale = self.compared.is_some();
    }

    fn running(&self) -> bool {
        matches!(self.phase, Phase::Running(_))
    }

    // ---- comparing ---------------------------------------------------------------------------------------------

    /// Everything a compare is made of, from the controls as they are now; why not when something is missing.
    fn prepare(&self, cx: &gpui::App) -> Result<(super::core::Mapping, Setup), String> {
        let (Some(source_info), Some(target_info)) = (self.source_info.ready(), self.target_info.ready()) else { return Err(t!("data_compare.err_not_loaded").into_owned()) };
        let (Some(target), Some(target_table)) = (self.target.clone(), self.target_table.clone()) else { return Err(t!("data_compare.err_no_target").into_owned()) };
        if target == self.source && target_table == self.source_table {
            return Err(t!("data_compare.err_same_table").into_owned());
        }
        let target_kind = self.connections.iter().find(|connection| connection.id == target.connection).map(|connection| connection.kind).ok_or_else(|| t!("data_compare.err_no_target").into_owned())?;
        let options = self.pair_options(names_of(&self.key_input.read(cx).value()), cx)?;
        let dialect_of = |connection: &str, kind: ConnectionKind| self.root.read_with(cx, |root, _| root.sql_dialect_for_connection(connection)).ok().flatten().unwrap_or_else(|| SqlDialect::for_kind(kind));
        let connection_name = |id: &str| self.connections.iter().find(|connection| connection.id == id).map(|connection| connection.name.to_string()).unwrap_or_default();
        let (source_name, target_name) = (connection_name(&self.source.connection), connection_name(&target.connection));
        let source_side = pair::SideSpec { namespace: &self.source, kind: self.source_kind, dialect: dialect_of(&self.source.connection, self.source_kind), connection_name: &source_name };
        let target_side = pair::SideSpec { namespace: &target, kind: target_kind, dialect: dialect_of(&target.connection, target_kind), connection_name: &target_name };
        pair::build(source_side, &self.source_table, source_info, target_side, &target_table, target_info, &options)
    }

    /// "Save as Task…": the two tables, the key and the options, compared when the task runs; the report is a file, nothing is applied.
    fn save_as_task(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.scope != Scope::Table {
            return self.save_scope_as_task(window, cx);
        }
        let (mapping, setup) = match self.prepare(cx) {
            Ok(prepared) => prepared,
            Err(message) => {
                self.notice = Some((message, true));
                return cx.notify();
            }
        };
        let key: Vec<String> = mapping.plan.key.iter().map(|at| mapping.plan.columns[*at].source_name.clone()).collect();
        let body = crate::app::tasks::spec::CompareBody {
            source: crate::app::tasks::spec::NsJson::from(&setup.source),
            target: crate::app::tasks::spec::NsJson::from(&setup.target),
            source_table: setup.source_table.clone(),
            target_table: setup.target_table.clone(),
            key,
            ignore: names_of(&self.ignore_input.read(cx).value()),
            tolerance: mapping.plan.tolerance,
            ..Default::default()
        };
        let draft = crate::app::tasks::TaskDraft {
            kind: crate::app::tasks::spec::TaskKind::CompareData,
            connection_id: setup.source.connection.clone(),
            name: t!("tasks.default_name_data_compare", source = setup.source_table, target = setup.target_table).into_owned(),
            writes: None,
            body: serde_json::to_value(&body).unwrap_or_default(),
            existing: None,
            asks_folder: true,
            asks_script: false,
        };
        let tab_id = self.tab_id;
        let _ = self.root.update(cx, |root, cx| root.open_save_task_from_wizard(tab_id, draft, window, cx));
    }

    /// The Compare button: checks the options, asks a Production connection first, then reads both tables.
    fn compare(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.running() {
            return;
        }
        if self.scope == Scope::Tables {
            return self.compare_many(window, cx);
        }
        self.notice = None;
        let prepared = if self.scope == Scope::Queries { self.prepare_queries(cx) } else { self.prepare(cx) };
        let (mapping, setup) = match prepared {
            Ok(prepared) => prepared,
            Err(message) => {
                self.phase = Phase::Failed(message);
                return cx.notify();
            }
        };
        let gates: Vec<_> = [&setup.source.connection, &setup.target.connection].into_iter().filter_map(|connection| self.root.read_with(cx, |root, _| root.data_compare_gate(connection)).ok()).filter(|gate| gate.confirm).collect();
        let then: Then = Box::new(move |this, cx| this.begin(mapping, setup, cx));
        match gates.into_iter().next() {
            Some(gate) => self.confirm(gate.subject, then, window, cx),
            None => then(self, cx),
        }
    }

    /// The question a Production connection (or one that confirms executions) is asked first: the compare reads every row of both tables.
    fn confirm(&mut self, subject: String, then: Then, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.entity().downgrade();
        let pending = std::rc::Rc::new(std::cell::RefCell::new(Some(then)));
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let (view, pending) = (view.clone(), pending.clone());
            dialog
                .width(px(480.0))
                .title(t!("data_compare.confirm_title").into_owned())
                .child(div().debug_selector(|| "data-compare-confirm-subject".into()).child(t!("data_compare.confirm_body", subject = subject.clone()).into_owned()))
                .button_props(DialogButtonProps::default().ok_text(t!("data_compare.confirm_run").into_owned()))
                .confirm()
                .footer(
                    DialogFooter::new()
                        .child(div().debug_selector(|| "data-compare-confirm-cancel".into()).child(DialogClose::new().trigger(|button| button.label(t!("data_compare.confirm_cancel").into_owned()))))
                        .child(div().debug_selector(|| "data-compare-confirm-run".into()).child(DialogAction::new().child(Button::new("data-compare-confirm-run").label(t!("data_compare.confirm_run").into_owned()).primary()))),
                )
                .on_ok(move |_, _, cx| {
                    if let Some(then) = pending.borrow_mut().take() {
                        let _ = view.update(cx, |this, cx| then(this, cx));
                    }
                    true
                })
        });
    }

    fn job_of(&self, plan: Plan, setup: &Setup, mode: Mode, control: Arc<ApplyControl>, cx: &gpui::App) -> Result<Job, String> {
        let feed = |namespace: &Namespace, table: &str| -> Result<run::FeedSource, String> { Ok(self.access(&namespace.connection, cx)?.feed(namespace, table)) };
        Ok(Job {
            plan,
            source: SideJob { source: feed(&setup.source, &setup.source_table)?, query: setup.source_query.clone() },
            target: SideJob { source: feed(&setup.target, &setup.target_table)?, query: setup.target_query.clone() },
            mode,
            control,
            spill_dir: super::core::spill::default_parent(),
            keep: self.keep,
        })
    }

    /// Reads both sides on sessions of their own and walks them, off the UI thread.
    fn begin(&mut self, mapping: super::core::Mapping, setup: Setup, cx: &mut Context<Self>) {
        if self.running() {
            return;
        }
        let control = Arc::new(ApplyControl::default());
        let job = match self.job_of(mapping.plan.clone(), &setup, self.mode, Arc::clone(&control), cx) {
            Ok(job) => job,
            Err(message) => {
                self.phase = Phase::Failed(message);
                return cx.notify();
            }
        };
        let _ = self.root.update(cx, |root, _| root.remember_data_compare_options(RememberedOptions { mode: self.mode, guard_updates: self.guard_updates }));
        self.spawn_walk(control, move |progress| run::run(job, progress), move |this, run, result, cx| this.compared_arrived(run, result.map(|done| (done, mapping, setup)), cx), cx);
    }

    /// Runs `work` off the UI thread (it hears the tally after each page, shown at most every 120 ms), then `arrived` with its result
    /// and the number of the run, which is dropped by whoever starts another.
    fn spawn_walk<T: Send + 'static>(
        &mut self,
        control: Arc<ApplyControl>,
        work: impl FnOnce(&(dyn Fn(&Tally) + Sync)) -> Result<T, CompareError> + Send + 'static,
        arrived: impl FnOnce(&mut Self, u64, Result<T, CompareError>, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) {
        self.run += 1;
        let run = self.run;
        self.control = Some(control);
        self.phase = Phase::Running(Tally::default());
        self.stale = false;
        self.preview = None;
        let (sender, receiver) = smol::channel::unbounded::<Tally>();
        let progress_task = cx.spawn(async move |this, cx| {
            while let Ok(mut tally) = receiver.recv().await {
                while let Ok(newer) = receiver.try_recv() {
                    tally = newer;
                }
                if this.update(cx, |this, cx| this.progress(run, tally, cx)).is_err() {
                    break;
                }
                cx.background_executor().timer(Duration::from_millis(120)).await;
            }
        });
        let work = cx.background_executor().spawn(async move {
            smol::unblock(move || {
                work(&|tally| {
                    let _ = sender.send_blocking(*tally);
                })
            })
            .await
        });
        let task = cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| arrived(this, run, result, cx));
        });
        self.tasks = vec![progress_task, task];
        cx.notify();
    }

    fn progress(&mut self, run: u64, tally: Tally, cx: &mut Context<Self>) {
        if run == self.run && self.running() {
            self.phase = Phase::Running(tally);
            cx.notify();
        }
    }

    fn compared_arrived(&mut self, run: u64, result: Result<(run::Done, super::core::Mapping, Setup), CompareError>, cx: &mut Context<Self>) {
        if run != self.run || !self.running() {
            return;
        }
        self.tasks.clear();
        self.control = None;
        match result {
            Ok((done, mapping, setup)) => {
                let included: Vec<bool> = done.store.rows.iter().map(|row| row.status != Status::OnlyTarget).collect();
                let compared = Arc::new(Compared {
                    store: done.store,
                    tally: done.tally,
                    plan: mapping.plan,
                    mode: done.mode,
                    fell_back: done.fell_back,
                    snapshots: done.snapshots,
                    only_source: mapping.only_source,
                    only_target: mapping.only_target,
                    setup,
                });
                self.compared = Some(Arc::clone(&compared));
                self.phase = Phase::Ready;
                self.preview = None;
                self.table.update(cx, |table, cx| {
                    let delegate = table.delegate_mut();
                    delegate.compared = Some(compared);
                    delegate.included = included;
                    table.refresh(cx);
                });
                self.apply_filters(cx);
            }
            Err(CompareError::Cancelled) => {
                self.phase = if self.compared.is_some() { Phase::Ready } else { Phase::Idle };
                self.notice = Some((t!("data_compare.cancelled").into_owned(), false));
            }
            Err(error) => self.phase = Phase::Failed(error.to_string()),
        }
        cx.notify();
    }

    /// The Cancel button: the walk stops before its next page, the statement in flight is cancelled and both sessions go.
    fn cancel(&mut self, cx: &mut Context<Self>) {
        if let Some(control) = self.control.take() {
            run::cancel_off_thread(control);
        }
        if self.running() {
            self.run += 1;
            self.tasks.clear();
            self.many.progress = None;
            for row in self.many.rows.iter_mut().filter(|row| row.status == super::core::pairing::PairStatus::Running) {
                row.status = super::core::pairing::PairStatus::Pending;
            }
            self.phase = if self.compared.is_some() { Phase::Ready } else { Phase::Idle };
            self.notice = Some((t!("data_compare.cancelled").into_owned(), false));
        }
        cx.notify();
    }

    // ---- the grid ----------------------------------------------------------------------------------------------

    /// What the empty grid says: to pick the target table until one is picked, then to press Compare.
    fn empty_text(&self) -> std::borrow::Cow<'static, str> {
        match (&self.compared, &self.phase) {
            (None, Phase::Failed(_)) => t!("data_compare.failed"),
            (None, _) if self.scope == Scope::Tables => t!("data_compare.pick_pair"),
            (None, _) if self.scope == Scope::Queries => t!("data_compare.press_compare_queries"),
            (None, _) if self.target_table.is_some() => t!("data_compare.press_compare"),
            (None, _) => t!("data_compare.not_compared"),
            (Some(compared), _) if compared.tally.differences() == 0 => t!("data_compare.no_differences"),
            _ => t!("data_compare.nothing_shown"),
        }
    }

    fn apply_filters(&mut self, cx: &mut Context<Self>) {
        let show = self.show;
        let empty = self.empty_text();
        self.table.update(cx, |table, cx| {
            let delegate = table.delegate_mut();
            delegate.shown = match &delegate.compared {
                Some(compared) => compared.store.rows.iter().enumerate().filter(|(_, row)| show[STATUSES.iter().position(|status| *status == row.status).unwrap_or(0)]).map(|(index, _)| index).collect(),
                None => Vec::new(),
            };
            delegate.empty = empty.into_owned().into();
            cx.notify();
        });
    }

    fn set_show(&mut self, status: Status, shown: bool, cx: &mut Context<Self>) {
        if let Some(at) = STATUSES.iter().position(|candidate| *candidate == status) {
            self.show[at] = shown;
            self.apply_filters(cx);
            cx.notify();
        }
    }

    fn set_included(&mut self, rows: &[usize], included: bool, cx: &mut Context<Self>) {
        self.table.update(cx, |table, cx| {
            let delegate = table.delegate_mut();
            for index in rows {
                if let Some(flag) = delegate.included.get_mut(*index) {
                    *flag = included;
                }
            }
            cx.notify();
        });
        self.refresh_preview(cx);
        cx.notify();
    }

    /// Select all / none: the rows the grid shows.
    fn include_shown(&mut self, included: bool, cx: &mut Context<Self>) {
        if self.scope == Scope::Tables {
            return self.tick_all(included, cx);
        }
        let shown = self.table.read(cx).delegate().shown.clone();
        self.set_included(&shown, included, cx);
    }

    fn included(&self, cx: &gpui::App) -> Vec<bool> {
        self.table.read(cx).delegate().included.clone()
    }

    // ---- the script --------------------------------------------------------------------------------------------

    fn options(&self, guard: bool) -> ScriptOptions {
        ScriptOptions { guard_updates: guard }
    }

    /// The statements of the checked rows, built off the UI thread.
    fn build(compared: Arc<Compared>, included: Vec<bool>, options: ScriptOptions, cx: &mut Context<Self>) -> Task<Result<(Vec<Statement>, ScriptCounts), String>> {
        cx.background_executor().spawn(async move {
            smol::unblock(move || {
                let rows = compared.store.rows.iter().zip(&included).filter(|(_, included)| **included).map(|(row, _)| row);
                script_statements(&compared.plan, &compared.setup.script_target, options, rows)
            })
            .await
        })
    }

    fn header(compared: &Compared, source_label: &str) -> String {
        let mut header = format!("-- tablex data compare\n-- source: {}\n-- target: {}\n", one_line(source_label), one_line(&compared.setup.target_label));
        if compared.setup.script_target.kind == ConnectionKind::Postgres && compared.plan.columns.iter().any(|column| column.writable && column.identity) {
            header.push_str("-- identity columns are written with OVERRIDING SYSTEM VALUE: their sequences are not advanced (setval them if the table goes on growing)\n");
        }
        header
    }

    fn preview_script(&mut self, cx: &mut Context<Self>) {
        if self.scope == Scope::Tables {
            return self.preview_many(cx);
        }
        let Some(compared) = self.compared.clone() else { return };
        let work = Self::build(compared, self.included(cx), self.options(self.guard_updates), cx);
        self.preview_task = Some(cx.spawn(async move |this, cx| {
            let built = work.await;
            let _ = this.update(cx, |this, cx| {
                match built {
                    Ok((statements, counts)) => {
                        this.preview = Some(Preview::of(&text_of(&statements), counts));
                    }
                    Err(message) => this.notice = Some((message, true)),
                }
                cx.notify();
            });
        }));
    }

    /// A preview that is open follows the checkboxes, rebuilt once the clicks have stopped for a moment.
    fn refresh_preview(&mut self, cx: &mut Context<Self>) {
        if self.preview.is_none() {
            return;
        }
        if self.scope == Scope::Tables {
            return self.preview_many(cx);
        }
        let Some(compared) = self.compared.clone() else { return };
        let work = Self::build(compared, self.included(cx), self.options(self.guard_updates), cx);
        self.preview_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(120)).await;
            let built = work.await;
            let _ = this.update(cx, |this, cx| {
                if let (Ok((statements, counts)), true) = (built, this.preview.is_some()) {
                    this.preview = Some(Preview::of(&text_of(&statements), counts));
                    cx.notify();
                }
            });
        }));
    }

    /// The whole script (header included) of the checked rows, then `then` with it.
    fn with_script(&mut self, then: impl FnOnce(&mut Self, String, ScriptCounts, &mut Context<Self>) + 'static, cx: &mut Context<Self>) {
        let Some(compared) = self.compared.clone() else { return };
        let header = Self::header(&compared, &self.source_label);
        let work = Self::build(compared, self.included(cx), self.options(self.guard_updates), cx);
        self.tasks.push(cx.spawn(async move |this, cx| {
            let built = work.await;
            let _ = this.update(cx, |this, cx| match built {
                Ok((statements, counts)) => then(this, format!("{header}{}", text_of(&statements)), counts, cx),
                Err(message) => {
                    this.notice = Some((message, true));
                    cx.notify();
                }
            });
        }));
    }

    fn copy_script(&mut self, cx: &mut Context<Self>) {
        if self.scope == Scope::Tables {
            return self.copy_many_script(cx);
        }
        self.with_script(
            |this, text, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                this.notice = Some((t!("data_compare.copied").into_owned(), false));
                cx.notify();
            },
            cx,
        );
    }

    fn open_in_editor(&mut self, cx: &mut Context<Self>) {
        if self.scope == Scope::Tables {
            return self.open_many_in_editor(cx);
        }
        let Some(target) = self.compared.as_ref().map(|compared| compared.setup.target.clone()) else { return };
        self.with_script(
            move |this, text, _, cx| {
                let _ = this.root.update(cx, |root, cx| root.open_schema_compare_script(&target, text, cx));
            },
            cx,
        );
    }

    /// Save: the script of the checked rows; a diff too big to keep is made by a second pass that streams it to the file.
    fn save_script(&mut self, cx: &mut Context<Self>) {
        if self.scope == Scope::Tables {
            return self.save_many_script(cx);
        }
        let Some(compared) = self.compared.clone() else { return };
        let directory = dirs::document_dir().or_else(dirs::home_dir).unwrap_or_default();
        let prompt = crate::platform::prompt_for_new_path(cx, &directory, "data-compare.sql");
        let included = self.included(cx);
        let header = Self::header(&compared, &self.source_label);
        let options = self.options(self.guard_updates);
        let second_pass = compared.store.truncated;
        let job = if second_pass {
            let control = Arc::new(ApplyControl::default());
            match self.job_of(compared.plan.clone(), &compared.setup, compared.mode, Arc::clone(&control), cx) {
                Ok(job) => Some((job, control)),
                Err(message) => {
                    self.notice = Some((message, true));
                    return cx.notify();
                }
            }
        } else {
            None
        };
        self.tasks.push(cx.spawn(async move |this, cx| {
            let path = match prompt.await {
                Ok(Ok(Some(path))) => path,
                _ => return,
            };
            let shown = path.display().to_string();
            if let Some((_, control)) = &job {
                let control = Arc::clone(control);
                let _ = this.update(cx, |this, cx| {
                    this.control = Some(control);
                    this.notice = Some((t!("data_compare.saving").into_owned(), false));
                    cx.notify();
                });
            }
            let write_path = path.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    smol::unblock(move || -> Result<ScriptCounts, String> {
                        use std::io::Write as _;
                        let file = std::fs::File::create(&write_path).map_err(|error| error.to_string())?;
                        let mut out = std::io::BufWriter::new(file);
                        out.write_all(header.as_bytes()).map_err(|error| error.to_string())?;
                        let failure: std::cell::RefCell<Option<String>> = std::cell::RefCell::new(None);
                        // The sections of the script that are too big for memory wait in a private folder.
                        let spill = Spill::create(&super::core::spill::default_parent()).map_err(|error| error.to_string())?;
                        let mut writer = super::core::script::ScriptWriter::new(&compared.plan, &compared.setup.script_target, options, Some(&spill))?;
                        match job {
                            Some((job, _)) => {
                                let mode = compared.mode;
                                // The kinds of difference the checked rows are of: the second pass writes every one of them.
                                let wanted = STATUSES.map(|status| compared.store.rows.iter().zip(&included).any(|(row, included)| *included && row.status == status));
                                run::stream(
                                    job,
                                    mode,
                                    wanted,
                                    &mut |row| match writer.add(&row) {
                                        Ok(()) => true,
                                        Err(error) => {
                                            *failure.borrow_mut() = Some(error.to_string());
                                            false
                                        }
                                    },
                                    &|_| {},
                                )
                                .map_err(|error| error.to_string())?;
                            }
                            None => {
                                for (row, _) in compared.store.rows.iter().zip(&included).filter(|(_, included)| **included) {
                                    writer.add(row).map_err(|error| error.to_string())?;
                                }
                            }
                        }
                        if let Some(error) = failure.into_inner() {
                            return Err(error);
                        }
                        let counts = writer.finish(&mut |statement| writeln!(out, "{};", statement.sql)).map_err(|error| error.to_string())?;
                        out.flush().map_err(|error| error.to_string())?;
                        Ok(counts)
                    })
                    .await
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.control = None;
                this.notice = Some(match result {
                    Ok(_) => (t!("data_compare.saved", path = shown).into_owned(), false),
                    Err(error) => (t!("data_compare.not_saved", path = shown, error = error).into_owned(), true),
                });
                cx.notify();
            });
        }));
    }

    /// Execute: the checked rows go to the structure editor's review of the target as one change, which runs nothing until Apply is
    /// pressed there. Updates then also require the target's old values, so a row that changed since the compare is left alone.
    fn execute(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(compared) = self.compared.clone() else { return };
        // The grid holds only some of the differences: what Execute would run is a part of the script, and which part is not for
        // the user to guess. Save writes the whole of it.
        if compared.store.truncated {
            self.notice = Some((t!("data_compare.err_truncated").into_owned(), true));
            return cx.notify();
        }
        // ClickHouse changes rows with mutations that report no row count, which the review checks its statements against.
        if compared.setup.script_target.kind == ConnectionKind::Clickhouse {
            self.notice = Some((t!("data_compare.err_clickhouse_execute").into_owned(), true));
            return cx.notify();
        }
        let work = Self::build(Arc::clone(&compared), self.included(cx), self.options(true), cx);
        self.tasks.push(cx.spawn_in(window, async move |this, cx| {
            let built = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                let (statements, counts) = match built {
                    Ok(built) => built,
                    Err(message) => {
                        this.notice = Some((message, true));
                        return cx.notify();
                    }
                };
                let rows = counts.deletes + counts.updates + counts.inserts;
                if rows == 0 {
                    this.notice = Some((t!("data_compare.nothing_to_run").into_owned(), true));
                    return cx.notify();
                }
                if rows > EXECUTE_LIMIT {
                    this.notice = Some((t!("data_compare.too_many", limit = EXECUTE_LIMIT, s = crate::i18n::inflect(EXECUTE_LIMIT, "", "s")).into_owned(), true));
                    return cx.notify();
                }
                let target = compared.setup.target.clone();
                let table = TableId { schema: Some(target.schema.clone()).filter(|schema| !schema.is_empty()), name: compared.setup.target_table.clone() };
                let expected = statements.iter().map(|statement| statement.rows).collect();
                let statements = statements.into_iter().map(|statement| statement.sql).collect();
                let change = Change::SyncRows { table, statements, expected, deletes: counts.deletes, updates: counts.updates, inserts: counts.inserts, overrides_identity: counts.overrides_identity, no_rollback: compared.setup.no_rollback.clone() };
                let origin = TableOrigin { connection: target.connection, database: target.database, schema: target.schema, object: compared.setup.target_table.clone() };
                let opened = this.root.update(cx, |root, cx| root.open_object_review(origin, move |_, _| vec![change], window, cx)).unwrap_or(false);
                // The review is the one that changes the target: what this grid says is out of date once it is open.
                if opened {
                    this.mark_stale();
                }
                cx.notify();
            });
        }));
    }

    /// A test scrolls the script sideways, as far as the pane allows.
    #[cfg(test)]
    pub(in crate::app) fn scroll_script_sideways(&mut self, by: f32, cx: &mut Context<Self>) {
        let base = self.script_scroll.0.borrow().base_handle.clone();
        base.set_offset(gpui::point(px(-by), base.offset().y));
        cx.notify();
    }

    /// A test makes the grid keep few rows, so the cap is reached.
    #[cfg(test)]
    pub(in crate::app) fn keep_at_most(&mut self, rows: usize) {
        self.keep = rows;
    }

    // ---- what the tests read -----------------------------------------------------------------------------------

    #[cfg(test)]
    pub(in crate::app) fn snapshot(&self, cx: &gpui::App) -> Snapshot {
        let delegate = self.table.read(cx).delegate();
        let rows = self.compared.as_ref().map(|compared| compared.store.rows.clone()).unwrap_or_default();
        Snapshot {
            source_ready: self.source_info.ready().is_some(),
            namespaces: self.namespaces.iter().map(|namespace| namespace.label().to_string()).collect(),
            target: self.target.clone(),
            target_ready: self.target_info.ready().is_some(),
            tables: self.tables.clone(),
            tables_loading: self.tables_loading,
            target_table: self.target_table.clone(),
            key: self.key_input.read(cx).value().to_string(),
            truncated: self.compared.as_ref().is_some_and(|compared| compared.store.truncated),
            empty: self.table.read(cx).delegate().empty.to_string(),
            script_overflow: self.script_scroll.0.borrow().base_handle.max_offset().x.as_f32(),
            script_offset: self.script_scroll.0.borrow().base_handle.offset().x.as_f32(),
            running: self.running(),
            progress: match &self.phase {
                Phase::Running(tally) => Some(*tally),
                _ => None,
            },
            failed: match &self.phase {
                Phase::Failed(message) => Some(message.clone()),
                _ => None,
            },
            ready: matches!(self.phase, Phase::Ready),
            stale: self.stale,
            tally: self.compared.as_ref().map(|compared| compared.tally),
            mode_used: self.compared.as_ref().map(|compared| compared.mode),
            fell_back: self.compared.as_ref().is_some_and(|compared| compared.fell_back),
            mode: self.mode,
            rows,
            shown: delegate.shown.clone(),
            included: delegate.included.iter().enumerate().filter(|(_, included)| **included).map(|(index, _)| index).collect(),
            script: self.preview.as_ref().map(|preview| preview.lines.iter().map(|line| line.to_string()).collect()),
            notice: self.notice.clone(),
            scope: self.scope,
            pairs: self.many.rows.iter().map(|row| (row.pair.source.clone(), row.pair.target.clone(), row.ticked, row.status.clone())).collect(),
            selected_pair: self.many.selected,
            source_tables: self.many.tables.clone(),
            pairs_loading: self.many.loading || self.tables_loading,
            query_columns: self.many.columns.as_ref().map(|columns| columns.shared.clone()),
            query_texts: (self.many.source_query.read(cx).value().to_string(), self.many.target_query.read(cx).value().to_string()),
        }
    }
}

/// What the tests read of a tab.
#[cfg(test)]
#[derive(Debug, Clone)]
pub(in crate::app) struct Snapshot {
    pub(in crate::app) source_ready: bool,
    pub(in crate::app) namespaces: Vec<String>,
    pub(in crate::app) target: Option<Namespace>,
    pub(in crate::app) target_ready: bool,
    pub(in crate::app) tables: Vec<String>,
    pub(in crate::app) tables_loading: bool,
    pub(in crate::app) target_table: Option<String>,
    pub(in crate::app) key: String,
    pub(in crate::app) truncated: bool,
    /// What the empty grid says.
    pub(in crate::app) empty: String,
    /// How far the script can scroll sideways (the width of its longest line past the pane), and how far it has.
    pub(in crate::app) script_overflow: f32,
    pub(in crate::app) script_offset: f32,
    pub(in crate::app) running: bool,
    pub(in crate::app) progress: Option<Tally>,
    pub(in crate::app) failed: Option<String>,
    pub(in crate::app) ready: bool,
    pub(in crate::app) stale: bool,
    pub(in crate::app) tally: Option<Tally>,
    pub(in crate::app) mode_used: Option<Mode>,
    pub(in crate::app) fell_back: bool,
    pub(in crate::app) mode: Mode,
    pub(in crate::app) rows: Vec<super::core::DiffRow>,
    pub(in crate::app) shown: Vec<usize>,
    pub(in crate::app) included: Vec<usize>,
    pub(in crate::app) script: Option<Vec<String>>,
    pub(in crate::app) notice: Option<(String, bool)>,
    pub(in crate::app) scope: Scope,
    /// The list of pairs: source table, target table, ticked, status.
    pub(in crate::app) pairs: Vec<(Option<String>, Option<String>, bool, super::core::pairing::PairStatus)>,
    pub(in crate::app) selected_pair: Option<usize>,
    pub(in crate::app) source_tables: Vec<String>,
    pub(in crate::app) pairs_loading: bool,
    /// The columns the queries share and whether each is in the key; `None`: not read.
    pub(in crate::app) query_columns: Option<Vec<(String, bool)>>,
    pub(in crate::app) query_texts: (String, String),
}

mod scopes;

// Only the offscreen sweep (`bench`) uses it.
#[cfg(all(test, feature = "bench"))]
mod scenario;

impl Drop for DataCompareView {
    /// Closing the tab stops the walk before its next page and cancels the statement in flight; its sessions, and the snapshot they hold,
    /// go with the worker that ends.
    fn drop(&mut self) {
        if let Some(control) = self.control.take() {
            run::cancel_off_thread(control);
        }
    }
}

impl Render for DataCompareView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_id = self.tab_id;
        let running = self.running();
        let compared = self.compared.clone();
        let (included_count, shown_count) = {
            let delegate = self.table.read(cx).delegate();
            (delegate.included.iter().filter(|included| **included).count(), delegate.shown.len())
        };
        let scope = self.scope;
        let ticked = self.many.rows.iter().filter(|row| row.ticked).count();
        let can_compare = !running
            && match scope {
                Scope::Table => self.source_info.ready().is_some() && self.target_info.ready().is_some(),
                Scope::Tables => ticked > 0 && !self.many.loading && !self.tables_loading,
                Scope::Queries => self.many.columns.is_some() && self.many.columns.as_ref().is_some_and(|columns| columns.shared.iter().any(|(_, chosen)| *chosen)),
            };
        let can_act = !running
            && match scope {
                Scope::Table => compared.is_some() && !self.stale && included_count > 0,
                Scope::Tables => ticked > 0,
                Scope::Queries => false,
            };
        let can_export = !running && compared.is_some() && !self.stale && shown_count > 0;
        let progress = match (&self.phase, &self.many.progress) {
            (Phase::Running(_), Some((done, total, name))) => Some(t!("data_compare.many_progress", done = *done, total = *total, table = name.clone()).into_owned()),
            (Phase::Running(tally), _) => Some(t!("data_compare.progress", source = tally.source_rows, s = crate::i18n::inflect(tally.source_rows, "", "s"), target = tally.target_rows, t = crate::i18n::inflect(tally.target_rows, "", "s"), differences = tally.differences(), d = crate::i18n::inflect(tally.differences(), "", "s")).into_owned()),
            _ => None,
        };
        let message = match (&self.phase, &self.notice) {
            (Phase::Failed(error), _) => Some((error.clone(), true)),
            _ if self.stale => Some((t!("data_compare.stale").into_owned(), false)),
            (_, Some(notice)) => Some(notice.clone()),
            _ => match (&self.source_info, &self.target_info) {
                (Load::Failed(error), _) | (_, Load::Failed(error)) => Some((error.clone(), true)),
                _ => None,
            },
        };
        let field = |label: std::borrow::Cow<'static, str>, width: f32, body: Div| div().flex().items_center().gap(px(6.0)).child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(label)).child(body.w(px(width)));
        let chips = div().flex().items_center().gap(px(10.0)).children(STATUSES.iter().enumerate().map(|(at, status)| {
            let status = *status;
            let count = compared.as_ref().map(|compared| match status {
                Status::Different => compared.tally.different,
                Status::OnlySource => compared.tally.only_source,
                Status::OnlyTarget => compared.tally.only_target,
            });
            let label = match count {
                Some(count) => format!("{} ({count})", status_label(status)),
                None => status_label(status).into_owned(),
            };
            div().debug_selector(move || format!("data-compare-filter-{at}")).child(Checkbox::new(("data-compare-filter-box", at)).label(label).checked(self.show[at]).on_click(cx.listener(move |this, value: &bool, _, cx| this.set_show(status, *value, cx))))
        }));
        let summary = compared.as_ref().map(|compared| {
            let mut parts = vec![t!("data_compare.summary_same", same = compared.tally.same, s = crate::i18n::inflect(compared.tally.same, "", "s")).into_owned(), t!("data_compare.summary_mode", mode = mode_label(compared.mode)).into_owned()];
            if compared.fell_back {
                parts.push(t!("data_compare.summary_fell_back").into_owned());
            }
            if compared.store.truncated {
                let (kept, total) = (compared.store.rows.len(), compared.tally.differences());
                let cause = if compared.store.cut_by_bytes() { t!("data_compare.cut_bytes") } else { t!("data_compare.cut_rows") };
                parts.push(t!("data_compare.summary_truncated", kept = kept, total = total, s = crate::i18n::inflect(total, "", "s"), cause = cause).into_owned());
            }
            if !compared.only_source.is_empty() || !compared.only_target.is_empty() {
                parts.push(t!("data_compare.summary_columns", count = compared.only_source.len() + compared.only_target.len()).into_owned());
            }
            for (side, reason) in &compared.snapshots {
                parts.push(t!("data_compare.summary_no_snapshot", side = if *side == Side::Source { t!("data_compare.source") } else { t!("data_compare.target") }, reason = *reason).into_owned());
            }
            parts.join(" \u{00B7} ")
        });
        let toolbar = div()
            .flex_shrink_0()
            .px(px(12.0))
            .py(px(8.0))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .bg(theme::chrome())
            .border_b_1()
            .border_color(theme::border())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(Icon::empty().path("icons/git-compare.svg").size(px(16.0)).text_color(theme::accent()))
                    .child(self.scope_switch(cx))
                    .children((scope == Scope::Table).then(|| {
                        let full = SharedString::from(format!("{}: {}", t!("data_compare.source"), self.source_label));
                        let tip = full.clone();
                        div()
                            .id(("data-compare-source-text", tab_id))
                            .debug_selector(|| "data-compare-source".into())
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(full)
                            .tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(tip.clone()).build(window, cx))
                    })),
            )
            .children((scope != Scope::Table).then(|| self.source_pickers()))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x(px(14.0))
                    .gap_y(px(6.0))
                    .child(field(t!("data_compare.target"), 180.0, div().debug_selector(|| "data-compare-connection".into()).child(Select::new(&self.connection_select).small().w_full().menu_max_h(px(260.0)))))
                    .child(div().debug_selector(|| "data-compare-namespace".into()).w(px(200.0)).child(Select::new(&self.namespace_select).small().w_full().menu_max_h(px(260.0))))
                    .children((scope == Scope::Table).then(|| div().debug_selector(|| "data-compare-table-select".into()).w(px(220.0)).child(Select::new(&self.table_select).small().w_full().menu_max_h(px(260.0)).placeholder(t!("data_compare.pick_table").into_owned()))))
                    .child(
                        Button::new(("data-compare-run", tab_id))
                            .debug_selector(|| "data-compare-run".into())
                            .label(t!("data_compare.compare"))
                            .compact()
                            .primary()
                            .disabled(!can_compare)
                            .on_click(cx.listener(|this, _, window, cx| this.compare(window, cx))),
                    )
                    .child(
                        Button::new(("data-compare-save-task", tab_id))
                            .debug_selector(|| "data-compare-save-task".into())
                            .label(t!("tasks.save_as_task"))
                            .compact()
                            .ghost()
                            .disabled(!can_compare)
                            .on_click(cx.listener(|this, _, window, cx| this.save_as_task(window, cx))),
                    )
                    .child(
                        Button::new(("data-compare-cancel", tab_id))
                            .debug_selector(|| "data-compare-cancel".into())
                            .label(t!("data_compare.cancel"))
                            .compact()
                            .disabled(self.control.is_none())
                            .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
                    )
                    .children(progress.map(|text| div().debug_selector(|| "data-compare-progress".into()).text_size(px(11.5)).text_color(theme::text_muted()).child(text))),
            )
            .children((scope == Scope::Queries).then(|| self.queries_panel(cx)))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x(px(14.0))
                    .gap_y(px(6.0))
                    .children((scope == Scope::Table).then(|| field(t!("data_compare.key"), 200.0, div().debug_selector(|| "data-compare-key".into()).child(Input::new(&self.key_input).small()))))
                    .child(field(t!("data_compare.ignore"), 200.0, div().debug_selector(|| "data-compare-ignore".into()).child(Input::new(&self.ignore_input).small())))
                    .child(field(t!("data_compare.tolerance"), 70.0, div().debug_selector(|| "data-compare-tolerance".into()).child(Input::new(&self.tolerance_input).small())))
                    .child(field(t!("data_compare.mode"), 150.0, div().debug_selector(|| "data-compare-mode".into()).child(Select::new(&self.mode_select).small().w_full().menu_max_h(px(200.0)))))
                    .children((scope != Scope::Queries).then(|| div().debug_selector(|| "data-compare-guard".into()).child(Checkbox::new(("data-compare-guard-box", tab_id)).label(t!("data_compare.guard").into_owned()).checked(self.guard_updates).on_click(cx.listener(|this, value: &bool, _, cx| {
                        this.guard_updates = *value;
                        this.refresh_preview(cx);
                        cx.notify();
                    })))))
                    .children((scope == Scope::Tables).then(|| {
                        div().debug_selector(|| "data-compare-delete-extra".into()).child(Checkbox::new(("data-compare-delete-extra-box", tab_id)).label(t!("data_compare.delete_extra").into_owned()).checked(self.many.delete_extra).on_click(cx.listener(|this, value: &bool, _, cx| {
                            this.many.delete_extra = *value;
                            this.refresh_preview(cx);
                            cx.notify();
                        })))
                    })),
            );
        let list_bar = div()
            .debug_selector(|| "data-compare-list-bar".into())
            .flex_shrink_0()
            .min_h(px(36.0))
            .px(px(12.0))
            .py(px(2.0))
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(px(12.0))
            .border_b_1()
            .border_color(theme::border())
            .child(chips)
            .children(summary.map(|text| div().debug_selector(|| "data-compare-summary".into()).text_size(px(11.0)).text_color(theme::text_muted()).child(text)))
            .child(
                div()
                    .ml_auto()
                    .flex()
                    .items_center()
                    .gap(px(12.0))
                    .child(div().debug_selector(|| "data-compare-count".into()).text_size(px(11.0)).text_color(theme::text_muted()).child(if scope == Scope::Table { t!("data_compare.counts", checked = included_count, shown = shown_count, s = crate::i18n::inflect(shown_count, "", "s")).into_owned() } else { t!("data_compare.shown_count", shown = shown_count, s = crate::i18n::inflect(shown_count, "", "s")).into_owned() }))
                    .children((scope != Scope::Queries).then(|| Button::new(("data-compare-all", tab_id)).debug_selector(|| "data-compare-all".into()).label(t!("data_compare.select_all")).compact().ghost().on_click(cx.listener(|this, _, _, cx| this.include_shown(true, cx)))))
                    .children((scope != Scope::Queries).then(|| Button::new(("data-compare-none", tab_id)).debug_selector(|| "data-compare-none".into()).label(t!("data_compare.select_none")).compact().ghost().on_click(cx.listener(|this, _, _, cx| this.include_shown(false, cx))))),
            );
        let script: Option<gpui::AnyElement> = self.preview.as_ref().map(|preview| {
            let lines = preview.lines.clone();
            let count = lines.len();
            let (counts, widest) = (&preview.counts, preview.widest);
            div()
                .debug_selector(|| "data-compare-script".into())
                // Gives way to the grid in a small window (down to its counts and a few lines).
                .h(px(180.0))
                .min_h(px(72.0))
                .flex()
                .flex_col()
                .border_t_1()
                .border_color(theme::border())
                .font_family("Menlo")
                .text_size(px(12.0))
                .child(
                    div()
                        .flex_shrink_0()
                        .px(px(8.0))
                        .py(px(2.0))
                        .text_size(px(11.0))
                        .text_color(theme::text_muted())
                        .child(t!(
                            "data_compare.script_counts",
                            deletes = counts.deletes,
                            d = crate::i18n::inflect(counts.deletes, "", "s"),
                            updates = counts.updates,
                            u = crate::i18n::inflect(counts.updates, "", "s"),
                            inserts = counts.inserts,
                            i = crate::i18n::inflect(counts.inserts, "", "s"),
                            skipped = counts.skipped
                        ).into_owned())
                        .children(counts.reasons.first().map(|reason| format!(" \u{00B7} {reason}")))
                        .children(preview.cut.then(|| format!(" \u{00B7} {}", t!("data_compare.script_cut", lines = PREVIEW_LINES)))),
                )
                .child(
                    div().relative().flex_1().min_h_0().w_full().child(
                        uniform_list("data-compare-script-lines", count, cx.processor(move |_this, range: Range<usize>, _, _| range.map(|at| div().h(px(18.0)).px(px(8.0)).whitespace_nowrap().child(lines[at].clone())).collect::<Vec<_>>()))
                            // As wide as the longest line: a long UPDATE scrolls sideways, and only the lines in view are built.
                            .with_horizontal_sizing_behavior(gpui::ListHorizontalSizingBehavior::Unconstrained)
                            .with_width_from_item(widest)
                            .track_scroll(&self.script_scroll)
                            .size_full(),
                    )
                    .child(Scrollbar::new(&self.script_scroll)),
                )
                .into_any_element()
        });
        let button = |id: &'static str, label: std::borrow::Cow<'static, str>| Button::new((id, tab_id)).debug_selector(move || id.into()).label(label).compact().disabled(!can_act);
        let actions = div()
            .flex_shrink_0()
            .h(px(44.0))
            .px(px(12.0))
            .flex()
            .items_center()
            .gap(px(8.0))
            .border_t_1()
            .border_color(theme::border())
            .children((scope != Scope::Queries).then(|| button("data-compare-preview", t!("data_compare.preview")).on_click(cx.listener(|this, _, _, cx| this.preview_script(cx)))))
            // The sync of many tables is a script to read and run, not a run: Execute is the one table's.
            .children((scope == Scope::Table).then(|| button("data-compare-execute", t!("data_compare.execute")).danger().on_click(cx.listener(|this, _, window, cx| this.execute(window, cx)))))
            .children((scope != Scope::Queries).then(|| button("data-compare-editor", t!("data_compare.open_editor")).on_click(cx.listener(|this, _, _, cx| this.open_in_editor(cx)))))
            .children((scope != Scope::Queries).then(|| button("data-compare-copy", t!("data_compare.copy")).on_click(cx.listener(|this, _, _, cx| this.copy_script(cx)))))
            .children((scope != Scope::Queries).then(|| button("data-compare-save", t!("data_compare.save")).on_click(cx.listener(|this, _, _, cx| this.save_script(cx)))))
            .child(Button::new(("data-compare-export", tab_id)).debug_selector(|| "data-compare-export".into()).label(t!("data_compare.export_diff")).compact().disabled(!can_export).on_click(cx.listener(|this, _, _, cx| this.export_diff(cx))))
            .child(div().flex_1())
            .children(message.map(|(text, failed)| {
                div().debug_selector(|| "data-compare-message".into()).max_w(px(640.0)).truncate().text_size(px(11.5)).text_color(if failed { theme::danger() } else { theme::text_muted() }).child(text)
            }));
        div()
            .id(("data-compare-view", tab_id))
            .debug_selector(|| "data-compare-view".into())
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme::background())
            .text_size(px(12.0))
            .text_color(theme::text())
            .child(toolbar)
            .child(list_bar)
            .children((scope == Scope::Tables).then(|| self.pair_list(cx)))
            .child(div().debug_selector(|| "data-compare-table".into()).flex_1().min_h(px(170.0)).child(DataTable::new(&self.table).stripe(false)))
            .children(script)
            .child(actions)
    }
}

impl DataCompareView {
    /// The table this compare started from ("Reopen Closed Tab" opens it again on it).
    pub(in crate::app) fn source(&self) -> (&Namespace, &str) {
        (&self.source, &self.source_table)
    }
}

/// The hooks of the soak driver (`--features soak`): the same pickers and Compare button the user uses.
#[cfg(feature = "soak")]
impl DataCompareView {
    /// Picks the target connection (its same-named table is picked when the schema lists it); `false` when it is not offered.
    pub(in crate::app) fn soak_target(&mut self, connection: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(row) = self.connections.iter().position(|candidate| candidate.id == connection) else { return false };
        self.choose_connection(row, window, cx);
        true
    }

    pub(in crate::app) fn soak_compare(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.compare(window, cx);
    }

    /// `loading` (the tables are being read), `ready` (Compare can be pressed), `running`, `done`, or the failure.
    pub(in crate::app) fn soak_phase(&self) -> String {
        match &self.phase {
            Phase::Running(_) => "running".into(),
            Phase::Ready => "done".into(),
            Phase::Failed(message) => format!("failed: {message}"),
            Phase::Idle => match (&self.source_info, &self.target_info) {
                (Load::Failed(message), _) | (_, Load::Failed(message)) => format!("failed: {message}"),
                (Load::Ready(_), Load::Ready(_)) => "ready".into(),
                _ => "loading".into(),
            },
        }
    }
}
