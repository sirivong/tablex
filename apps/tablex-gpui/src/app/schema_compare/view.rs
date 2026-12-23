//! The Schema Compare tab: its entity, what its controls do, and how it looks.
//!
//! Top to bottom: the source and the target (a connection `Select` and a schema `Select`), the compare options, the list of objects
//! (a `gpui-component` `DataTable`: it builds only the rows in view; a row is cells of text and a checkbox element, with no entity,
//! listener or timer of its own), the selected object's source and target DDL as a line diff next to its item differences (or the
//! script, once Preview script was pressed), and the actions.
//!
//! The two sides are read (and the diff made) on a worker thread; the tab hears "N of M tables" over a channel and a Cancel is a flag
//! the worker looks at between two calls. The diff, its two snapshots and the options they were made with are one `Arc`.
//! "Include in the script" is a `Vec<bool>` owned by the table's delegate.

use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use gpui::{uniform_list, ClipboardItem, Entity, SharedString, Subscription, Task, UniformListScrollHandle, WeakEntity};
use gpui_component::diff::{Diff, DiffFile, DiffState};
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::table::{Column, DataTable, TableDelegate, TableEvent, TableState};
use gpui_component::IndexPath;

use super::super::data_transfer::{Namespace, TargetConnection};
use super::super::structure_edit::apply::TableOrigin;
use super::super::*;
use super::read::{read_sides, Progress, ReadFail, Side, SideRead};
use crate::connections::ConnectionKind;
use crate::sql_ddl::compare::{self, assemble, ddl_text, CompareOptions, ItemKind, ItemStatus, ObjectDiff, SchemaDiff, SchemaSnapshot, Script, Status};
use crate::sql_ddl::{dialect_for, dialect_in_mode, NameRules};

/// The filters of the list, in the order of [`Status`].
const STATUSES: [Status; 4] = [Status::OnlySource, Status::OnlyTarget, Status::Different, Status::Identical];

fn status_label(status: Status) -> std::borrow::Cow<'static, str> {
    match status {
        Status::OnlySource => t!("schema_compare.only_source"),
        Status::OnlyTarget => t!("schema_compare.only_target"),
        Status::Different => t!("schema_compare.different"),
        Status::Identical => t!("schema_compare.identical"),
    }
}

fn status_color(status: Status) -> gpui::Rgba {
    match status {
        Status::OnlySource => theme::success(),
        Status::OnlyTarget => theme::danger(),
        Status::Different => theme::accent(),
        Status::Identical => theme::text_muted(),
    }
}

/// What a compare found: both snapshots (kept for the DDL pane and the script), the diff and what they were made with.
struct Compared {
    source: SchemaSnapshot,
    target: SchemaSnapshot,
    diff: SchemaDiff,
    options: CompareOptions,
    target_kind: ConnectionKind,
    /// The schema the target was read from and how it is called: what Execute, Open in editor and the script's header use, whatever
    /// the Selects say by then.
    target_ns: Namespace,
    target_label: String,
}

/// The script of the checked objects, and the changes of it that became SQL.
fn build_script(compared: &Compared, included: &[bool], source_label: &str) -> Option<(Script, Vec<crate::sql_ddl::Change>)> {
    let dialect = dialect_in_mode(compared.target_kind, "")?;
    let assembly = assemble(&compared.diff, included, &compared.source, &compared.target, &*dialect);
    let script = assembly.script(&*dialect, (source_label, &compared.target_label));
    Some((script, assembly.executable_changes()))
}

enum Phase {
    Idle,
    Reading(Progress),
    Ready,
    Failed(String),
}

/// The rows the table draws.
struct CompareDelegate {
    view: WeakEntity<SchemaCompareView>,
    compared: Option<Arc<Compared>>,
    /// Positions in `compared.diff.objects` that pass the filters.
    shown: Vec<usize>,
    /// Whether each object (by position in the diff) is part of the script.
    included: Vec<bool>,
    empty: SharedString,
}

/// "3 columns, 1 index" of an object's item differences.
fn summary(object: &ObjectDiff) -> String {
    let count = |kind: ItemKind| object.items.iter().filter(|item| item.kind == kind).count();
    let mut parts = Vec::new();
    for kind in [ItemKind::Column, ItemKind::PrimaryKey, ItemKind::Index, ItemKind::ForeignKey, ItemKind::Constraint] {
        let text = match (kind, count(kind)) {
            (_, 0) => continue,
            (ItemKind::Column, 1) => t!("schema_compare.sum_column"),
            (ItemKind::Column, count) => t!("schema_compare.sum_columns", count = count),
            (ItemKind::PrimaryKey, 1) => t!("schema_compare.sum_primary_key"),
            (ItemKind::PrimaryKey, count) => t!("schema_compare.sum_primary_keys", count = count),
            (ItemKind::Index, 1) => t!("schema_compare.sum_index"),
            (ItemKind::Index, count) => t!("schema_compare.sum_indexes", count = count),
            (ItemKind::ForeignKey, 1) => t!("schema_compare.sum_foreign_key"),
            (ItemKind::ForeignKey, count) => t!("schema_compare.sum_foreign_keys", count = count),
            (_, 1) => t!("schema_compare.sum_constraint"),
            (_, count) => t!("schema_compare.sum_constraints", count = count),
        };
        parts.push(text.into_owned());
    }
    if object.items.iter().any(|item| item.kind == ItemKind::Definition) {
        parts.push(t!("schema_compare.sum_definition").into_owned());
    }
    if object.items.iter().any(|item| item.kind == ItemKind::ColumnOrder) {
        parts.push(t!("schema_compare.sum_column_order").into_owned());
    }
    if object.risky {
        parts.push(t!("schema_compare.sum_may_lose_data").into_owned());
    }
    parts.join(", ")
}

impl TableDelegate for CompareDelegate {
    fn columns_count(&self, _: &gpui::App) -> usize {
        5
    }

    fn rows_count(&self, _: &gpui::App) -> usize {
        self.shown.len()
    }

    fn column(&self, ix: usize, _: &gpui::App) -> Column {
        let (key, title, width): (&str, String, f32) = match ix {
            0 => ("include", String::new(), 40.0),
            1 => ("status", t!("schema_compare.column_status").into_owned(), 130.0),
            2 => ("kind", t!("schema_compare.column_type").into_owned(), 70.0),
            3 => ("name", t!("schema_compare.column_name").into_owned(), 280.0),
            _ => ("differences", t!("schema_compare.column_differences").into_owned(), 520.0),
        };
        Column::new(key, title).width(px(width)).movable(false).resizable(ix != 0)
    }

    fn render_tr(&mut self, row_ix: usize, _: &mut Window, _: &mut Context<TableState<Self>>) -> gpui::Stateful<Div> {
        let row = div().id(("schema-compare-row", row_ix));
        // The table also draws filler rows past the last object.
        if row_ix < self.shown.len() {
            row.debug_selector(move || format!("schema-compare-row-{row_ix}"))
        } else {
            row
        }
    }

    fn render_td(&mut self, row_ix: usize, col_ix: usize, _: &mut Window, _: &mut Context<TableState<Self>>) -> impl IntoElement {
        let Some((index, compared)) = self.shown.get(row_ix).copied().zip(self.compared.as_ref()) else { return div().into_any_element() };
        let object = &compared.diff.objects[index];
        let cell = div().size_full().truncate().text_size(px(12.0)).text_color(theme::text()).debug_selector(move || format!("schema-compare-cell-{row_ix}-{col_ix}"));
        match col_ix {
            0 => {
                let view = self.view.clone();
                div()
                    .debug_selector(move || format!("schema-compare-include-{row_ix}"))
                    // Centred in its cell, as the cell of the data compare grid is (it sat a few pixels high).
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(Checkbox::new(("schema-compare-include-box", index)).checked(self.included.get(index).copied().unwrap_or(false)).on_click(move |checked: &bool, _, cx| {
                        let checked = *checked;
                        let _ = view.update(cx, |this, cx| this.set_included(&[index], checked, cx));
                    }))
                    .into_any_element()
            }
            1 => cell.text_color(status_color(object.status)).child(status_label(object.status)).into_any_element(),
            2 => cell.text_color(theme::text_muted()).child(if object.view { t!("schema_compare.kind_view") } else { t!("schema_compare.kind_table") }).into_any_element(),
            3 => cell.child(object.name.clone()).into_any_element(),
            _ => cell.text_color(if object.risky { theme::warning() } else { theme::text_muted() }).child(summary(object)).into_any_element(),
        }
    }

    fn render_empty(&mut self, _: &mut Window, _: &mut Context<TableState<Self>>) -> impl IntoElement {
        div().size_full().flex().items_center().justify_center().text_size(px(12.0)).text_color(theme::text_muted()).child(self.empty.clone())
    }
}

pub(in crate::app) struct SchemaCompareView {
    root: WeakEntity<AppRoot>,
    tab_id: u64,
    source: Namespace,
    source_kind: ConnectionKind,
    /// `connection · database.schema`.
    source_label: String,
    connections: Vec<TargetConnection>,
    namespaces: Vec<Namespace>,
    target: Option<Namespace>,
    connection_select: Entity<SelectState<Vec<SharedString>>>,
    namespace_select: Entity<SelectState<Vec<SharedString>>>,
    options: CompareOptions,
    /// Which statuses the list shows (identical objects are hidden until asked for).
    show: [bool; 4],
    table: Entity<TableState<CompareDelegate>>,
    phase: Phase,
    /// Set by Cancel (and by the tab closing): the read stops before its next call.
    cancel: Arc<AtomicBool>,
    /// Orders compares: the answer of an older one is dropped.
    run: u64,
    compared: Option<Arc<Compared>>,
    /// The options changed since the list was made.
    stale: bool,
    selected: Option<usize>,
    diff_state: Option<Entity<DiffState>>,
    /// The selected object has nothing to show side by side (only in the target, or identical).
    diff_note: Option<String>,
    preview: Option<Preview>,
    /// The rebuild of an open preview after a checkbox (replaced, so cancelled, by the next one).
    preview_task: Option<Task<()>>,
    script_scroll: UniformListScrollHandle,
    notice: Option<(String, bool)>,
    tasks: Vec<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

/// The script as shown: its text and its lines (what the virtual list draws).
struct Preview {
    script: Script,
    lines: Vec<SharedString>,
}

fn select_of(labels: Vec<SharedString>, selected: Option<usize>, window: &mut Window, cx: &mut Context<SchemaCompareView>) -> Entity<SelectState<Vec<SharedString>>> {
    cx.new(|cx| SelectState::new(labels, selected.map(|row| IndexPath::default().row(row)), window, cx))
}

impl SchemaCompareView {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        root: WeakEntity<AppRoot>,
        tab_id: u64,
        source: Namespace,
        source_kind: ConnectionKind,
        connection_name: String,
        connections: Vec<TargetConnection>,
        namespaces: Vec<Namespace>,
        target: Option<Namespace>,
        options: CompareOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let delegate = CompareDelegate { view: cx.entity().downgrade(), compared: None, shown: Vec::new(), included: Vec::new(), empty: t!("schema_compare.not_compared").into_owned().into() };
        let table = cx.new(|cx| TableState::new(delegate, window, cx).col_resizable(true).col_movable(false).sortable(false).row_header(false));
        let connection_labels: Vec<SharedString> = connections.iter().map(|connection| connection.name.clone()).collect();
        let selected_connection = target.as_ref().and_then(|target| connections.iter().position(|connection| connection.id == target.connection));
        let connection_select = select_of(connection_labels, selected_connection, window, cx);
        let namespace_labels: Vec<SharedString> = namespaces.iter().map(Namespace::label).collect();
        let selected_namespace = target.as_ref().and_then(|target| namespaces.iter().position(|namespace| namespace == target));
        let namespace_select = select_of(namespace_labels, selected_namespace, window, cx);
        let subscriptions = vec![
            cx.subscribe_in(&connection_select, window, |this: &mut Self, select, event: &SelectEvent<Vec<SharedString>>, window, cx| {
                if matches!(event, SelectEvent::Confirm(Some(_))) {
                    let row = select.read(cx).selected_index(cx).map_or(0, |index| index.row);
                    this.choose_connection(row, window, cx);
                }
            }),
            cx.subscribe_in(&namespace_select, window, |this: &mut Self, select, event: &SelectEvent<Vec<SharedString>>, _, cx| {
                if matches!(event, SelectEvent::Confirm(Some(_))) {
                    let row = select.read(cx).selected_index(cx).map_or(0, |index| index.row);
                    if let Some(namespace) = this.namespaces.get(row) {
                        this.target = Some(namespace.clone());
                        this.mark_stale();
                        cx.notify();
                    }
                }
            }),
            cx.subscribe_in(&table, window, |this: &mut Self, table, event: &TableEvent, window, cx| {
                if let TableEvent::SelectRow(row) = event {
                    let at = table.read(cx).delegate().shown.get(*row).copied();
                    this.select(at, window, cx);
                }
            }),
        ];
        let source_label = format!("{connection_name} \u{00B7} {}", source.label());
        Self {
            root,
            tab_id,
            source,
            source_kind,
            source_label,
            connections,
            namespaces,
            target,
            connection_select,
            namespace_select,
            options,
            show: [true, true, true, false],
            table,
            phase: Phase::Idle,
            cancel: Arc::new(AtomicBool::new(false)),
            run: 0,
            compared: None,
            stale: false,
            selected: None,
            diff_state: None,
            diff_note: None,
            preview: None,
            preview_task: None,
            script_scroll: UniformListScrollHandle::new(),
            notice: None,
            tasks: Vec::new(),
            _subscriptions: subscriptions,
        }
    }

    // ---- the target ------------------------------------------------------------------------------------------

    fn choose_connection(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(connection) = self.connections.get(row).cloned() else { return };
        let namespaces = self.root.read_with(cx, |root, _| root.schema_compare_namespaces(&connection.id, &self.source)).unwrap_or_default();
        self.target = namespaces.first().cloned();
        let labels: Vec<SharedString> = namespaces.iter().map(Namespace::label).collect();
        let selected = self.target.as_ref().map(|_| IndexPath::default().row(0));
        self.namespaces = namespaces;
        self.namespace_select.update(cx, |select, cx| {
            select.set_items(labels, window, cx);
            select.set_selected_index(selected, window, cx);
        });
        self.mark_stale();
        cx.notify();
    }

    fn mark_stale(&mut self) {
        self.stale = self.compared.is_some();
    }

    // ---- comparing -------------------------------------------------------------------------------------------

    fn reading(&self) -> bool {
        matches!(self.phase, Phase::Reading(_))
    }

    /// The Compare button: reads both sides on sessions of their own and diffs them, off the UI thread.
    fn compare(&mut self, cx: &mut Context<Self>) {
        if self.reading() {
            return;
        }
        let Some(target) = self.target.clone() else { return };
        let Some(target_kind) = self.connections.iter().find(|connection| connection.id == target.connection).map(|connection| connection.kind) else { return };
        if let Some(refusal) = super::compare_refusal(&self.source, self.source_kind, &target, target_kind) {
            self.phase = Phase::Failed(refusal);
            return cx.notify();
        }
        let target_label = self.target_label();
        let sources = self.root.read_with(cx, |root, _| (root.schema_compare_reader(&self.source), root.schema_compare_reader(&target))).ok();
        let Some((Ok(source_reader), Ok(target_reader))) = sources else {
            let message = self.root.read_with(cx, |root, _| [root.schema_compare_reader(&self.source), root.schema_compare_reader(&target)].into_iter().find_map(Result::err)).ok().flatten();
            self.phase = Phase::Failed(message.unwrap_or_else(|| "The window is closing.".to_owned()));
            return cx.notify();
        };
        let options = self.options;
        let _ = self.root.update(cx, |root, _| root.remember_schema_compare_options(options));
        self.run += 1;
        let run = self.run;
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Arc::clone(&cancel);
        self.phase = Phase::Reading(Progress { side: Side::Source, done: 0, total: 0 });
        self.stale = false;
        self.notice = None;
        self.preview = None;
        let (source, source_kind) = (self.source.clone(), self.source_kind);
        let (sender, receiver) = smol::channel::unbounded::<Progress>();
        let progress_task = cx.spawn(async move |this, cx| {
            while let Ok(progress) = receiver.recv().await {
                if this.update(cx, |this, cx| this.progress(run, progress, cx)).is_err() {
                    break;
                }
            }
        });
        let target_for_job = target.clone();
        let target_ns = target.clone();
        let work = cx.background_executor().spawn(async move {
            smol::unblock(move || {
                let dialect = dialect_for(target_kind).ok_or_else(|| ReadFail::Failed("This connection has no SQL dialect.".into()))?;
                let rules = if options.ignore_case { NameRules { ignore_case: true } } else { dialect.name_rules() };
                let (source_snapshot, target_snapshot) = read_sides(
                    SideRead { source: source_reader, namespace: source, kind: source_kind },
                    SideRead { source: target_reader, namespace: target_for_job, kind: target_kind },
                    rules,
                    &options,
                    &cancel,
                    &mut |progress| {
                        let _ = sender.send_blocking(progress);
                    },
                )?;
                compare::check_names(&source_snapshot, &target_snapshot, dialect, &options).map_err(ReadFail::Failed)?;
                let diff = compare::diff(&source_snapshot, &target_snapshot, dialect, &options);
                Ok::<_, ReadFail>(Compared { source: source_snapshot, target: target_snapshot, diff, options, target_kind, target_ns, target_label })
            })
            .await
        });
        let task = cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| this.compared_arrived(run, result, cx));
        });
        self.tasks = vec![progress_task, task];
        cx.notify();
    }

    /// "Save as Task…": these two schemas and the options, compared when the task runs; the report is a file, nothing is applied.
    fn save_as_task(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self.target.clone() else { return };
        let body = crate::app::tasks::spec::CompareBody {
            source: crate::app::tasks::spec::NsJson::from(&self.source),
            target: crate::app::tasks::spec::NsJson::from(&target),
            options: crate::app::tasks::schema_options_json(&self.options),
            ..Default::default()
        };
        let draft = crate::app::tasks::TaskDraft {
            kind: crate::app::tasks::spec::TaskKind::CompareSchema,
            connection_id: self.source.connection.clone(),
            name: t!("tasks.default_name_schema_compare", source = self.source.label(), target = target.label()).into_owned(),
            writes: None,
            body: serde_json::to_value(&body).unwrap_or_default(),
            existing: None,
            asks_folder: true,
            asks_script: false,
        };
        let tab_id = self.tab_id;
        let _ = self.root.update(cx, |root, cx| root.open_save_task_from_wizard(tab_id, draft, window, cx));
    }

    fn progress(&mut self, run: u64, progress: Progress, cx: &mut Context<Self>) {
        if run == self.run && self.reading() {
            self.phase = Phase::Reading(progress);
            cx.notify();
        }
    }

    fn compared_arrived(&mut self, run: u64, result: Result<Compared, ReadFail>, cx: &mut Context<Self>) {
        if run != self.run || !self.reading() {
            return;
        }
        self.tasks.clear();
        match result {
            Ok(compared) => {
                let included: Vec<bool> = compared.diff.objects.iter().map(ObjectDiff::default_included).collect();
                let compared = Arc::new(compared);
                self.compared = Some(Arc::clone(&compared));
                self.phase = Phase::Ready;
                self.selected = None;
                self.diff_state = None;
                self.diff_note = None;
                self.preview = None;
                self.table.update(cx, |table, _| {
                    let delegate = table.delegate_mut();
                    delegate.compared = Some(compared);
                    delegate.included = included;
                });
                self.apply_filters(cx);
            }
            Err(ReadFail::Cancelled) => {
                self.phase = Phase::Idle;
                self.notice = Some((t!("schema_compare.cancelled").into_owned(), false));
            }
            Err(ReadFail::Failed(message)) => {
                self.phase = Phase::Failed(message);
            }
        }
        cx.notify();
    }

    /// The Cancel button: the read stops before its next call and its sessions go; what the list showed stays.
    fn cancel_compare(&mut self, cx: &mut Context<Self>) {
        if !self.reading() {
            return;
        }
        self.cancel.store(true, Ordering::Release);
        self.run += 1;
        self.tasks.clear();
        self.phase = if self.compared.is_some() { Phase::Ready } else { Phase::Idle };
        self.notice = Some((t!("schema_compare.cancelled").into_owned(), false));
        cx.notify();
    }

    // ---- the list --------------------------------------------------------------------------------------------

    fn apply_filters(&mut self, cx: &mut Context<Self>) {
        let show = self.show;
        let selected = self.selected;
        let empty = match (&self.compared, &self.phase) {
            (None, Phase::Failed(_)) => t!("schema_compare.failed"),
            (None, _) => t!("schema_compare.not_compared"),
            (Some(compared), _) if compared.diff.objects.is_empty() => t!("schema_compare.nothing_found"),
            _ => t!("schema_compare.nothing_shown"),
        };
        self.table.update(cx, |table, cx| {
            let delegate = table.delegate_mut();
            delegate.shown = match &delegate.compared {
                Some(compared) => compared.diff.objects.iter().enumerate().filter(|(_, object)| show[STATUSES.iter().position(|status| *status == object.status).unwrap_or(0)]).map(|(index, _)| index).collect(),
                None => Vec::new(),
            };
            delegate.empty = empty.into_owned().into();
            match selected.and_then(|selected| delegate.shown.iter().position(|shown| *shown == selected)) {
                Some(at) if table.selected_row() != Some(at) => table.set_selected_row(at, cx),
                Some(_) => {}
                None => table.clear_selection(cx),
            }
            cx.notify();
        });
        if selected.is_some_and(|selected| !self.table.read(cx).delegate().shown.contains(&selected)) {
            self.selected = None;
            self.diff_state = None;
            self.diff_note = None;
        }
    }

    fn set_show(&mut self, status: Status, shown: bool, cx: &mut Context<Self>) {
        if let Some(at) = STATUSES.iter().position(|candidate| *candidate == status) {
            self.show[at] = shown;
            self.apply_filters(cx);
            cx.notify();
        }
    }

    fn set_included(&mut self, objects: &[usize], included: bool, cx: &mut Context<Self>) {
        self.table.update(cx, |table, cx| {
            let delegate = table.delegate_mut();
            for index in objects {
                if let Some(flag) = delegate.included.get_mut(*index) {
                    *flag = included;
                }
            }
            cx.notify();
        });
        self.refresh_preview(cx);
        cx.notify();
    }

    /// Select all / none: the objects the list shows.
    fn include_shown(&mut self, included: bool, cx: &mut Context<Self>) {
        let shown = self.table.read(cx).delegate().shown.clone();
        self.set_included(&shown, included, cx);
    }

    fn included(&self, cx: &gpui::App) -> Vec<bool> {
        self.table.read(cx).delegate().included.clone()
    }

    fn set_option(&mut self, change: impl FnOnce(&mut CompareOptions), cx: &mut Context<Self>) {
        change(&mut self.options);
        self.mark_stale();
        cx.notify();
    }

    // ---- the selected object ---------------------------------------------------------------------------------

    /// Shows the source's and the target's DDL of the object `at` side by side (as a line diff), and its item differences.
    fn select(&mut self, at: Option<usize>, _window: &mut Window, cx: &mut Context<Self>) {
        self.selected = at;
        self.preview = None;
        let Some((compared, at)) = self.compared.clone().zip(at) else {
            self.diff_state = None;
            self.diff_note = None;
            return cx.notify();
        };
        let object = &compared.diff.objects[at];
        let Some(dialect) = dialect_for(compared.target_kind) else { return };
        // Each side by the exact name the compare matched, never by a guess at case.
        let text = |snapshot: &SchemaSnapshot, name: Option<&str>| match name.and_then(|name| snapshot.objects.get_key_value(name)) {
            Some((name, found)) if found.properties.is_some() => Some(ddl_text(found, name, snapshot.qualifier.as_deref(), dialect, &compared.options)),
            _ => None,
        };
        let (source, target) = (text(&compared.source, (object.status != Status::OnlyTarget).then_some(object.name.as_str())), text(&compared.target, object.target_name.as_deref()));
        self.diff_note = match (&source, &target, object.status) {
            (_, _, Status::OnlyTarget) => Some(t!("schema_compare.note_only_target").into_owned()),
            (Some(a), Some(b), _) if a == b => Some(t!("schema_compare.note_same_ddl").into_owned()),
            _ => None,
        };
        let patch = match (source, target, object.status) {
            (_, _, Status::OnlyTarget) => None,
            (source, target, _) => super::super::ddl_compare::unified_patch(target.as_deref().unwrap_or(""), source.as_deref().unwrap_or("")),
        };
        let files: Vec<DiffFile> = patch.as_deref().and_then(|patch| DiffFile::parse(patch).ok()).into_iter().flatten().map(|file| file.with_language("sql")).collect();
        match (&self.diff_state, files.is_empty()) {
            (_, true) => self.diff_state = None,
            (Some(state), false) => state.update(cx, |state, cx| state.set_files(files, cx)),
            (None, false) => self.diff_state = Some(cx.new(|cx| DiffState::new(files, cx))),
        }
        cx.notify();
    }

    // ---- the script ------------------------------------------------------------------------------------------

    /// `connection · database.schema` of the target as the Selects have it now.
    fn target_label(&self) -> String {
        let Some(target) = &self.target else { return String::new() };
        let name = self.connections.iter().find(|connection| connection.id == target.connection).map(|connection| connection.name.to_string()).unwrap_or_default();
        format!("{name} \u{00B7} {}", target.label())
    }

    /// The script of the objects that are checked, for the target that was compared.
    fn script(&self, cx: &gpui::App) -> Option<(Script, Vec<crate::sql_ddl::Change>)> {
        build_script(self.compared.as_ref()?, &self.included(cx), &self.source_label)
    }

    fn preview_of(script: Script) -> Preview {
        let lines = script.text.lines().map(|line| SharedString::from(line.to_owned())).collect();
        Preview { script, lines }
    }

    fn preview_script(&mut self, cx: &mut Context<Self>) {
        let Some((script, _)) = self.script(cx) else { return };
        self.preview = Some(Self::preview_of(script));
        cx.notify();
    }

    /// A preview that is open follows the checkboxes: rebuilt on a worker thread once the clicks have stopped for a moment, so a
    /// big schema does not stall each click.
    fn refresh_preview(&mut self, cx: &mut Context<Self>) {
        if self.preview.is_none() {
            return;
        }
        let Some(compared) = self.compared.clone() else { return };
        let (included, source_label) = (self.included(cx), self.source_label.clone());
        self.preview_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_millis(120)).await;
            let built = cx.background_executor().spawn(async move { smol::unblock(move || build_script(&compared, &included, &source_label).map(|(script, _)| script)).await }).await;
            let _ = this.update(cx, |this, cx| {
                if let (Some(script), true) = (built, this.preview.is_some()) {
                    this.preview = Some(Self::preview_of(script));
                    cx.notify();
                }
            });
        }));
    }

    fn script_text(&self, cx: &gpui::App) -> Option<String> {
        self.script(cx).map(|(script, _)| script.text)
    }

    fn copy_script(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = self.script_text(cx) {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            self.notice = Some((t!("schema_compare.copied").into_owned(), false));
            cx.notify();
        }
    }

    fn open_in_editor(&mut self, cx: &mut Context<Self>) {
        let (Some(text), Some(target)) = (self.script_text(cx), self.compared.as_ref().map(|compared| compared.target_ns.clone())) else { return };
        let _ = self.root.update(cx, |root, cx| root.open_schema_compare_script(&target, text, cx));
    }

    fn save_script(&mut self, cx: &mut Context<Self>) {
        let Some(text) = self.script_text(cx) else { return };
        let directory = dirs::document_dir().or_else(dirs::home_dir).unwrap_or_default();
        let prompt = crate::platform::prompt_for_new_path(cx, &directory, "schema-compare.sql");
        cx.spawn(async move |this, cx| {
            let path = match prompt.await {
                Ok(Ok(Some(path))) => path,
                _ => return,
            };
            let shown = path.display().to_string();
            let write_path = path.clone();
            let result = cx.background_executor().spawn(async move { smol::unblock(move || std::fs::write(&write_path, text.as_bytes())).await }).await;
            let _ = this.update(cx, |this, cx| {
                this.notice = Some(match result {
                    Ok(()) => (t!("schema_compare.saved", path = shown).into_owned(), false),
                    Err(error) => (t!("schema_compare.not_saved", path = shown, error = error.to_string()).into_owned(), true),
                });
                cx.notify();
            });
        })
        .detach();
    }

    /// Execute: the checked changes go to the structure editor's review of the target, which runs nothing until Apply is pressed there.
    fn execute(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some((_, changes)), Some(target)) = (self.script(cx), self.compared.as_ref().map(|compared| compared.target_ns.clone())) else { return };
        if changes.is_empty() {
            self.notice = Some((t!("schema_compare.nothing_to_run").into_owned(), true));
            return cx.notify();
        }
        let origin = TableOrigin { connection: target.connection, database: target.database, schema: target.schema, object: String::new() };
        let opened = self.root.update(cx, |root, cx| root.open_object_review(origin, move |_, _| changes, window, cx)).unwrap_or(false);
        // The review is the one that changes the target: what this list says is out of date once it is open (so it cannot be run twice).
        if opened {
            self.mark_stale();
            cx.notify();
        }
    }

    /// A scenario's result in place of a read: the two snapshots diffed as a compare would, and one object selected.
    #[cfg(feature = "ui-scenarios")]
    pub(super) fn show_snapshots(&mut self, source: SchemaSnapshot, target: SchemaSnapshot, select: &str, window: &mut Window, cx: &mut Context<Self>) {
        let target_kind = target.kind;
        let Some(dialect) = dialect_for(target_kind) else { return };
        let options = self.options;
        let diff = compare::diff(&source, &target, dialect, &options);
        self.run += 1;
        self.phase = Phase::Reading(Progress { side: Side::Target, done: 0, total: 0 });
        let target_ns = self.target.clone().unwrap_or_else(|| self.source.clone());
        let target_label = self.target_label();
        self.compared_arrived(self.run, Ok(Compared { source, target, diff, options, target_kind, target_ns, target_label }), cx);
        let at = self.table.read(cx).delegate().shown.iter().position(|index| self.compared.as_ref().is_some_and(|compared| compared.diff.objects[*index].name == select));
        if let Some(at) = at {
            self.table.update(cx, |table, cx| table.set_selected_row(at, cx));
            let index = self.table.read(cx).delegate().shown[at];
            self.select(Some(index), window, cx);
        }
    }

    // ---- what the tests read -----------------------------------------------------------------------------------

    #[cfg(test)]
    pub(in crate::app) fn snapshot(&self, cx: &gpui::App) -> Snapshot {
        let delegate = self.table.read(cx).delegate();
        let name = |index: usize| self.compared.as_ref().map(|compared| compared.diff.objects[index].name.clone()).unwrap_or_default();
        Snapshot {
            target: self.target.clone(),
            namespaces: self.namespaces.iter().map(|namespace| namespace.label().to_string()).collect(),
            connections: self.connections.iter().map(|connection| connection.name.to_string()).collect(),
            reading: self.reading(),
            progress: match &self.phase {
                Phase::Reading(progress) => Some(*progress),
                _ => None,
            },
            failed: match &self.phase {
                Phase::Failed(message) => Some(message.clone()),
                _ => None,
            },
            ready: matches!(self.phase, Phase::Ready),
            stale: self.stale,
            objects: self.compared.as_ref().map(|compared| compared.diff.objects.iter().map(|object| (object.name.clone(), object.status)).collect()).unwrap_or_default(),
            shown: delegate.shown.iter().map(|index| name(*index)).collect(),
            risky: self.compared.as_ref().map(|compared| compared.diff.objects.iter().filter(|object| object.risky).map(|object| object.name.clone()).collect()).unwrap_or_default(),
            included: delegate.included.iter().enumerate().filter(|(_, included)| **included).map(|(index, _)| name(index)).collect(),
            selected: self.selected.map(name),
            has_diff: self.diff_state.is_some(),
            diff_note: self.diff_note.clone(),
            script: self.preview.as_ref().map(|preview| preview.script.text.clone()),
            notice: self.notice.clone(),
            options: self.options,
        }
    }
}

/// What the tests read of a tab.
#[cfg(test)]
#[derive(Debug, Clone)]
pub(in crate::app) struct Snapshot {
    pub(in crate::app) target: Option<Namespace>,
    pub(in crate::app) namespaces: Vec<String>,
    pub(in crate::app) connections: Vec<String>,
    pub(in crate::app) reading: bool,
    pub(in crate::app) progress: Option<Progress>,
    pub(in crate::app) failed: Option<String>,
    pub(in crate::app) ready: bool,
    pub(in crate::app) stale: bool,
    pub(in crate::app) objects: Vec<(String, Status)>,
    pub(in crate::app) shown: Vec<String>,
    pub(in crate::app) included: Vec<String>,
    /// The objects with a change that may lose data.
    pub(in crate::app) risky: Vec<String>,
    pub(in crate::app) selected: Option<String>,
    pub(in crate::app) has_diff: bool,
    pub(in crate::app) diff_note: Option<String>,
    pub(in crate::app) script: Option<String>,
    pub(in crate::app) notice: Option<(String, bool)>,
    pub(in crate::app) options: CompareOptions,
}

impl Drop for SchemaCompareView {
    /// Closing the tab stops the read before its next call (its sessions go with it).
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

fn item_icon(status: ItemStatus) -> (&'static str, gpui::Rgba) {
    match status {
        ItemStatus::Added => ("+", theme::success()),
        ItemStatus::Removed => ("\u{2212}", theme::danger()),
        ItemStatus::Changed => ("~", theme::accent()),
    }
}

impl Render for SchemaCompareView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_id = self.tab_id;
        let reading = self.reading();
        let compared = self.compared.clone();
        let (included_count, checked_names) = {
            let delegate = self.table.read(cx).delegate();
            (delegate.included.iter().filter(|included| **included).count(), delegate.shown.len())
        };
        let can_compare = !reading && self.target.is_some();
        let can_act = !reading && compared.is_some() && !self.stale && included_count > 0;
        let option = |id: &'static str, label: std::borrow::Cow<'static, str>, checked: bool, cx: &mut Context<Self>, set: fn(&mut CompareOptions, bool)| {
            div().debug_selector(move || id.into()).child(Checkbox::new((id, tab_id)).label(label.into_owned()).checked(checked).on_click(cx.listener(move |this, value: &bool, _, cx| {
                let value = *value;
                this.set_option(|options| set(options, value), cx);
            })))
        };
        let progress = match &self.phase {
            Phase::Reading(progress) => Some(t!(
                "schema_compare.progress",
                side = if progress.side == Side::Source { t!("schema_compare.source") } else { t!("schema_compare.target") },
                done = progress.done,
                total = progress.total
            )
            .into_owned()),
            _ => None,
        };
        let counts = compared.as_ref().map(|compared| {
            STATUSES.iter().map(|status| (*status, compared.diff.count(*status))).collect::<Vec<_>>()
        });
        let message = match &self.phase {
            Phase::Failed(error) => Some((error.clone(), true)),
            _ if self.stale => Some((t!("schema_compare.stale").into_owned(), false)),
            _ => self.notice.clone(),
        };
        let selected_object = self.selected.zip(compared.as_ref()).map(|(at, compared)| compared.diff.objects[at].clone());
        let field = |label: std::borrow::Cow<'static, str>, width: f32, body: Div| {
            div().flex().items_center().gap(px(6.0)).child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(label)).child(body.w(px(width)))
        };
        let status_filters = div().flex().items_center().gap(px(10.0)).children(STATUSES.iter().enumerate().map(|(at, status)| {
            let status = *status;
            let count = counts.as_ref().and_then(|counts| counts.iter().find(|(candidate, _)| *candidate == status).map(|(_, count)| *count));
            let label = match count {
                Some(count) => format!("{} ({count})", status_label(status)),
                None => status_label(status).into_owned(),
            };
            div().debug_selector(move || format!("schema-compare-filter-{at}")).child(Checkbox::new(("schema-compare-filter-box", at)).label(label).checked(self.show[at]).on_click(cx.listener(move |this, value: &bool, _, cx| this.set_show(status, *value, cx))))
        }));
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
                // The whole source on a row of its own: it is cut (and shown whole in a tooltip) only when the tab is really narrow.
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(Icon::empty().path("icons/git-compare.svg").size(px(16.0)).text_color(theme::accent()))
                    .child({
                        let full = SharedString::from(format!("{}: {}", t!("schema_compare.source"), self.source_label));
                        let tip = full.clone();
                        div()
                            .id(("schema-compare-source-text", tab_id))
                            .debug_selector(|| "schema-compare-source".into())
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(full)
                            .tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(tip.clone()).build(window, cx))
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(14.0))
                    .child(field(t!("schema_compare.target"), 200.0, div().debug_selector(|| "schema-compare-connection".into()).child(Select::new(&self.connection_select).small().w_full().menu_max_h(px(260.0)))))
                    .child(div().debug_selector(|| "schema-compare-namespace".into()).w(px(220.0)).child(Select::new(&self.namespace_select).small().w_full().menu_max_h(px(260.0))))
                    .child(
                        Button::new(("schema-compare-run", tab_id))
                            .debug_selector(|| "schema-compare-run".into())
                            .label(t!("schema_compare.compare"))
                            .compact()
                            .primary()
                            .disabled(!can_compare)
                            .on_click(cx.listener(|this, _, _, cx| this.compare(cx))),
                    )
                    .child(
                        Button::new(("schema-compare-save-task", tab_id))
                            .debug_selector(|| "schema-compare-save-task".into())
                            .label(t!("tasks.save_as_task"))
                            .compact()
                            .ghost()
                            .disabled(!can_compare)
                            .on_click(cx.listener(|this, _, window, cx| this.save_as_task(window, cx))),
                    )
                    .child(
                        Button::new(("schema-compare-cancel", tab_id))
                            .debug_selector(|| "schema-compare-cancel".into())
                            .label(t!("schema_compare.cancel"))
                            .compact()
                            .disabled(!reading)
                            .on_click(cx.listener(|this, _, _, cx| this.cancel_compare(cx))),
                    )
                    .children(progress.map(|text| div().debug_selector(|| "schema-compare-progress".into()).text_size(px(11.5)).text_color(theme::text_muted()).child(text))),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x(px(14.0))
                    .gap_y(px(4.0))
                    .child(option("schema-compare-opt-tables", t!("schema_compare.opt_tables"), self.options.tables, cx, |o, v| o.tables = v))
                    .child(option("schema-compare-opt-views", t!("schema_compare.opt_views"), self.options.views, cx, |o, v| o.views = v))
                    .child(option("schema-compare-opt-indexes", t!("schema_compare.opt_indexes"), self.options.indexes, cx, |o, v| o.indexes = v))
                    .child(option("schema-compare-opt-foreign-keys", t!("schema_compare.opt_foreign_keys"), self.options.foreign_keys, cx, |o, v| o.foreign_keys = v))
                    .child(option("schema-compare-opt-primary-keys", t!("schema_compare.opt_primary_keys"), self.options.primary_keys, cx, |o, v| o.primary_keys = v))
                    .child(option("schema-compare-opt-comments", t!("schema_compare.opt_comments"), self.options.column_comments, cx, |o, v| o.column_comments = v))
                    .child(option("schema-compare-opt-ignore-case", t!("schema_compare.opt_ignore_case"), self.options.ignore_case, cx, |o, v| o.ignore_case = v))
                    .child(option("schema-compare-opt-ignore-order", t!("schema_compare.opt_ignore_order"), self.options.ignore_column_order, cx, |o, v| o.ignore_column_order = v))
                    .child(option("schema-compare-opt-drop", t!("schema_compare.opt_drop"), self.options.drop_target_only, cx, |o, v| o.drop_target_only = v)),
            );
        // Wraps instead of running past the tab: the count and the select buttons drop to a second line, still at the right.
        let list_bar = div()
            .debug_selector(|| "schema-compare-list-bar".into())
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
            .child(status_filters)
            .child(
                div()
                    .ml_auto()
                    .flex()
                    .items_center()
                    .gap(px(12.0))
                    .child(div().debug_selector(|| "schema-compare-count".into()).text_size(px(11.0)).text_color(theme::text_muted()).child(t!("schema_compare.counts", checked = included_count, shown = checked_names).into_owned()))
                    .child(Button::new(("schema-compare-all", tab_id)).debug_selector(|| "schema-compare-all".into()).label(t!("schema_compare.select_all")).compact().ghost().on_click(cx.listener(|this, _, _, cx| this.include_shown(true, cx))))
                    .child(Button::new(("schema-compare-none", tab_id)).debug_selector(|| "schema-compare-none".into()).label(t!("schema_compare.select_none")).compact().ghost().on_click(cx.listener(|this, _, _, cx| this.include_shown(false, cx)))),
            );
        let items = selected_object.as_ref().map(|object| {
            let notes = object.notes.clone();
            div()
                .debug_selector(|| "schema-compare-items".into())
                .w(px(300.0))
                .flex_shrink_0()
                .h_full()
                .overflow_hidden()
                .border_r_1()
                .border_color(theme::border())
                .p(px(8.0))
                .flex()
                .flex_col()
                .gap(px(3.0))
                .text_size(px(11.5))
                .child(div().text_size(px(12.5)).child(object.name.clone()))
                .children(object.items.iter().take(200).map(|item| {
                    let (sign, color) = item_icon(item.status);
                    div().flex().gap(px(6.0)).child(div().text_color(color).child(sign)).child(div().min_w_0().truncate().child(format!("{}: {}", item.name, item.detail)))
                }))
                .children(notes.into_iter().take(20).map(|note| div().text_color(theme::text_muted()).child(note)))
        });
        let right: gpui::AnyElement = if let Some(preview) = &self.preview {
            let lines = preview.lines.clone();
            let count = lines.len();
            div()
                .debug_selector(|| "schema-compare-script".into())
                .flex_1()
                .min_w_0()
                .h_full()
                .font_family("Menlo")
                .text_size(px(12.0))
                .child(
                    uniform_list("schema-compare-script-lines", count, cx.processor(move |_this, range: Range<usize>, _, _| {
                        range.map(|at| div().h(px(18.0)).px(px(8.0)).whitespace_nowrap().child(lines[at].clone())).collect::<Vec<_>>()
                    }))
                    .track_scroll(&self.script_scroll)
                    .size_full(),
                )
                .into_any_element()
        } else if let Some(state) = self.diff_state.clone() {
            div().debug_selector(|| "schema-compare-diff".into()).flex_1().min_w_0().h_full().font_family("Menlo").text_size(px(12.0)).child(Diff::new(&state).header_visible(false).hunk_separator(gpui_component::diff::DiffHunkSeparator::Simple).h_full()).into_any_element()
        } else {
            let text = self.diff_note.clone().unwrap_or_else(|| t!("schema_compare.select_object").into_owned());
            div().debug_selector(|| "schema-compare-diff-note".into()).flex_1().p(px(16.0)).text_size(px(12.0)).text_color(theme::text_muted()).child(text).into_any_element()
        };
        let actions = div()
            .flex_shrink_0()
            .h(px(44.0))
            .px(px(12.0))
            .flex()
            .items_center()
            .gap(px(8.0))
            .border_t_1()
            .border_color(theme::border())
            .child(Button::new(("schema-compare-preview", tab_id)).debug_selector(|| "schema-compare-preview".into()).label(t!("schema_compare.preview")).compact().disabled(!can_act).on_click(cx.listener(|this, _, _, cx| this.preview_script(cx))))
            .child(Button::new(("schema-compare-execute", tab_id)).debug_selector(|| "schema-compare-execute".into()).label(t!("schema_compare.execute")).compact().danger().disabled(!can_act).on_click(cx.listener(|this, _, window, cx| this.execute(window, cx))))
            .child(Button::new(("schema-compare-editor", tab_id)).debug_selector(|| "schema-compare-editor".into()).label(t!("schema_compare.open_editor")).compact().disabled(!can_act).on_click(cx.listener(|this, _, _, cx| this.open_in_editor(cx))))
            .child(Button::new(("schema-compare-copy", tab_id)).debug_selector(|| "schema-compare-copy".into()).label(t!("schema_compare.copy")).compact().disabled(!can_act).on_click(cx.listener(|this, _, _, cx| this.copy_script(cx))))
            .child(Button::new(("schema-compare-save", tab_id)).debug_selector(|| "schema-compare-save".into()).label(t!("schema_compare.save")).compact().disabled(!can_act).on_click(cx.listener(|this, _, _, cx| this.save_script(cx))))
            .children(self.preview.as_ref().map(|preview| {
                div().debug_selector(|| "schema-compare-script-counts".into()).text_size(px(11.0)).text_color(theme::text_muted()).child(
                    t!("schema_compare.script_counts", statements = preview.script.statements, skipped = preview.script.not_generated, destructive = preview.script.destructive).into_owned(),
                )
            }))
            .child(div().flex_1())
            .children(message.map(|(text, failed)| {
                div().debug_selector(|| "schema-compare-message".into()).max_w(px(640.0)).truncate().text_size(px(11.5)).text_color(if failed { theme::danger() } else { theme::text_muted() }).child(text)
            }));
        div()
            .id(("schema-compare-view", tab_id))
            .debug_selector(|| "schema-compare-view".into())
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme::background())
            .text_size(px(12.0))
            .text_color(theme::text())
            .child(toolbar)
            .child(list_bar)
            .child(div().debug_selector(|| "schema-compare-table".into()).flex_1().min_h_0().child(DataTable::new(&self.table).stripe(false)))
            .child(div().flex_1().min_h_0().flex().border_t_1().border_color(theme::border()).children(items).child(right))
            .child(actions)
    }
}

impl SchemaCompareView {
    /// The schema this compare started from ("Reopen Closed Tab" opens it again on it).
    pub(in crate::app) fn source(&self) -> &Namespace {
        &self.source
    }
}

/// The hooks of the soak driver (`--features soak`): the same Compare button the user presses.
#[cfg(feature = "soak")]
impl SchemaCompareView {
    pub(in crate::app) fn soak_compare(&mut self, cx: &mut Context<Self>) {
        self.compare(cx);
    }

    /// `idle`, `reading`, `ready`, or the failure.
    pub(in crate::app) fn soak_phase(&self) -> String {
        match &self.phase {
            Phase::Idle => "idle".into(),
            Phase::Reading(_) => "reading".into(),
            Phase::Ready => "ready".into(),
            Phase::Failed(message) => format!("failed: {message}"),
        }
    }
}
