//! The two other things the tab compares: many tables of a source schema with their namesakes of a target schema, and the results of a
//! query on each side. They share the grid of differences, the chips and the options with the tab's first scope (one table of each
//! side); what is added here is the choice of the source side, the list of pairs (virtualised, a row is text and a checkbox) with the
//! status of each, the script of the ticked pairs, the two query boxes with the choice of the key among the result columns, and the
//! export of what the grid holds.
//!
//! Nothing here keeps more than counts per pair, and the rows of the pair on show: see `multi`.

use std::collections::HashSet;
use std::sync::Arc;

use engine_driver_api::sql::TableColumn;
use gpui::{uniform_list, ClipboardItem, Entity, SharedString, Subscription};
use gpui_component::button::ButtonGroup;
use gpui_component::input::{InputEvent, Textarea, TextareaState};

use super::super::core::pairing::{self, Pair, PairStatus};
use super::super::core::{CompareError, Tally};
use super::super::multi::{self, Event, Item, ScriptJob};
use super::super::pair::{self, End, Options};
use super::*;

/// What a tab compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(in crate::app) enum Scope {
    /// One table of each side (the tab's first form).
    #[default]
    Table,
    /// The tables of a source schema and their namesakes of a target schema.
    Tables,
    /// A query on each side.
    Queries,
}

pub(super) const SCOPES: [Scope; 3] = [Scope::Table, Scope::Tables, Scope::Queries];

pub(super) fn scope_label(scope: Scope) -> std::borrow::Cow<'static, str> {
    match scope {
        Scope::Table => t!("data_compare.scope_table"),
        Scope::Tables => t!("data_compare.scope_tables"),
        Scope::Queries => t!("data_compare.scope_queries"),
    }
}

/// A pair of the list: the tables, whether it is ticked, where it stands.
pub(super) struct PairRow {
    pub(super) pair: Pair,
    pub(super) ticked: bool,
    pub(super) status: PairStatus,
}

/// The columns two queries returned and the ones the user keys the compare by.
pub(super) struct QueryColumns {
    pub(super) source: Vec<TableColumn>,
    pub(super) target: Vec<TableColumn>,
    /// The columns both have (by name, in the source's order) and whether each is part of the key.
    pub(super) shared: Vec<(String, bool)>,
}

/// The source side of the two scopes, the list of pairs and the two queries.
pub(super) struct Many {
    pub(super) source: Namespace,
    pub(super) source_kind: ConnectionKind,
    pub(super) connection_select: Entity<SelectState<Vec<SharedString>>>,
    pub(super) namespace_select: Entity<SelectState<Vec<SharedString>>>,
    pub(super) namespaces: Vec<Namespace>,
    /// The tables of the source schema.
    pub(super) tables: Vec<String>,
    pub(super) loading: bool,
    /// Orders the reads of the source's tables.
    pub(super) load_run: u64,
    pub(super) rows: Vec<PairRow>,
    /// The pair whose differences the grid shows.
    pub(super) selected: Option<usize>,
    /// The script also deletes the rows only the target has.
    pub(super) delete_extra: bool,
    /// The pairs finished and to do in the run in flight, and the table it is on.
    pub(super) progress: Option<(usize, usize, String)>,
    pub(super) list_scroll: gpui::UniformListScrollHandle,
    pub(super) source_query: Entity<TextareaState>,
    pub(super) target_query: Entity<TextareaState>,
    pub(super) columns: Option<QueryColumns>,
    pub(super) reading: bool,
}

impl Many {
    pub(super) fn new(source: Namespace, source_kind: ConnectionKind, names: Vec<SharedString>, selected: Option<usize>, window: &mut Window, cx: &mut Context<DataCompareView>) -> Self {
        let query = |window: &mut Window, cx: &mut Context<DataCompareView>| cx.new(|cx| TextareaState::new(window, cx).auto_grow(4, 8).placeholder("SELECT \u{2026}"));
        Self {
            source,
            source_kind,
            connection_select: select_of(names, selected, window, cx),
            namespace_select: select_of(Vec::new(), None, window, cx),
            namespaces: Vec::new(),
            tables: Vec::new(),
            loading: false,
            load_run: 0,
            rows: Vec::new(),
            selected: None,
            delete_extra: false,
            progress: None,
            list_scroll: gpui::UniformListScrollHandle::new(),
            source_query: query(window, cx),
            target_query: query(window, cx),
            columns: None,
            reading: false,
        }
    }

    fn ticked(&self) -> usize {
        self.rows.iter().filter(|row| row.ticked).count()
    }
}

pub(super) fn subscribe(many: &Many, window: &mut Window, cx: &mut Context<DataCompareView>) -> Vec<Subscription> {
    let confirmed = |select: &Entity<SelectState<Vec<SharedString>>>, cx: &gpui::App| select.read(cx).selected_index(cx).map_or(0, |index| index.row);
    vec![
        cx.subscribe_in(&many.connection_select, window, move |this: &mut DataCompareView, select, event: &SelectEvent<Vec<SharedString>>, window, cx| {
            if matches!(event, SelectEvent::Confirm(Some(_))) {
                let row = confirmed(select, cx);
                this.choose_many_connection(row, window, cx);
            }
        }),
        cx.subscribe_in(&many.namespace_select, window, move |this: &mut DataCompareView, select, event: &SelectEvent<Vec<SharedString>>, window, cx| {
            if matches!(event, SelectEvent::Confirm(Some(_))) {
                let row = confirmed(select, cx);
                this.choose_many_namespace(row, window, cx);
            }
        }),
        // A change in either query makes the columns that were read stale.
        cx.subscribe(&many.source_query, |this: &mut DataCompareView, _, event: &InputEvent, cx| this.query_edited(event, cx)),
        cx.subscribe(&many.target_query, |this: &mut DataCompareView, _, event: &InputEvent, cx| this.query_edited(event, cx)),
    ]
}

/// A script as far as the preview shows it: everything after its lines are used up is dropped as it is written.
struct CappedLines {
    text: Vec<u8>,
    lines: usize,
    cap: usize,
}

impl std::io::Write for CappedLines {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.lines <= self.cap {
            self.text.extend_from_slice(bytes);
            self.lines += bytes.iter().filter(|byte| **byte == b'\n').count();
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The most of a script that Copy and Open in Editor hold in memory; a bigger one goes to a file with Save, which streams.
const MAX_SCRIPT_BYTES: usize = 32 * 1024 * 1024;

/// A script held whole in memory, up to `cap` bytes: the write that would pass it fails with the way out.
struct CappedBytes {
    bytes: Vec<u8>,
    cap: usize,
}

impl std::io::Write for CappedBytes {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.bytes.len() + bytes.len() > self.cap {
            return Err(std::io::Error::other(t!("data_compare.script_too_large").into_owned()));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// What a script of the ticked pairs is made of, owned, to go to a worker.
struct ManyScript {
    source: End,
    target: End,
    items: Vec<Item>,
    options: Options,
    mode: Mode,
    guard_updates: bool,
    delete_extra: bool,
}

impl ManyScript {
    fn write(&self, out: &mut dyn std::io::Write, control: &Arc<ApplyControl>) -> Result<ScriptCounts, String> {
        let job = ScriptJob { source: &self.source, target: &self.target, items: &self.items, options: &self.options, mode: self.mode, guard_updates: self.guard_updates, delete_extra: self.delete_extra, control };
        multi::write_script(&job, out, &|_, _| {})
    }
}

impl DataCompareView {
    fn end_of(&self, namespace: &Namespace, cx: &gpui::App) -> Result<End, String> {
        self.root.read_with(cx, |root, _| root.data_compare_end(namespace)).unwrap_or_else(|_| Err(t!("data_compare.closing").into_owned()))
    }

    /// The columns left out and the tolerance the controls say, with `key`.
    pub(super) fn pair_options(&self, key: Vec<String>, cx: &gpui::App) -> Result<Options, String> {
        let tolerance_text = self.tolerance_input.read(cx).value().trim().to_owned();
        let tolerance = if tolerance_text.is_empty() { 0.0 } else { tolerance_text.parse::<f64>().ok().filter(|value| value.is_finite() && *value >= 0.0).ok_or_else(|| t!("data_compare.err_tolerance").into_owned())? };
        Ok(Options { key, excluded: names_of(&self.ignore_input.read(cx).value()).into_iter().collect(), tolerance })
    }

    /// Forgets what the grid shows (a scope or a side changed).
    fn reset_result(&mut self, cx: &mut Context<Self>) {
        self.compared = None;
        self.preview = None;
        self.stale = false;
        self.notice = None;
        if !self.running() {
            self.phase = Phase::Idle;
        }
        let selectable = self.scope == Scope::Table;
        self.table.update(cx, |table, cx| {
            let delegate = table.delegate_mut();
            delegate.compared = None;
            delegate.included.clear();
            delegate.selectable = selectable;
            table.refresh(cx);
        });
        self.apply_filters(cx);
    }

    // ---- the scope and the source side -------------------------------------------------------------------------

    pub(super) fn set_scope(&mut self, scope: Scope, window: &mut Window, cx: &mut Context<Self>) {
        if self.scope == scope || self.running() {
            return;
        }
        self.scope = scope;
        self.many.selected = None;
        self.reset_result(cx);
        if scope != Scope::Table && self.many.namespaces.is_empty() {
            self.start_many(window, cx);
        } else {
            self.rebuild_pairs(cx);
        }
        cx.notify();
    }

    /// The source side's schemas and tables, the first time a scope that has a source side is shown.
    fn start_many(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (connection, current) = (self.many.source.connection.clone(), self.many.source.clone());
        let namespaces = self.root.read_with(cx, |root, _| root.data_compare_namespaces(&connection, &current)).unwrap_or_default();
        self.apply_many_namespaces(namespaces, Some(current), window, cx);
        let access = self.access(&self.many.source.connection, cx);
        self.load_many_tables(access, window, cx);
    }

    fn apply_many_namespaces(&mut self, namespaces: Vec<Namespace>, prefer: Option<Namespace>, window: &mut Window, cx: &mut Context<Self>) {
        let source = prefer.filter(|prefer| namespaces.contains(prefer)).or_else(|| namespaces.first().cloned());
        if let Some(source) = source {
            self.many.source = source;
        }
        let labels: Vec<SharedString> = namespaces.iter().map(Namespace::label).collect();
        let selected = namespaces.iter().position(|namespace| *namespace == self.many.source).map(|row| IndexPath::default().row(row));
        self.many.namespaces = namespaces;
        self.many.namespace_select.update(cx, |select, cx| {
            select.set_items(labels, window, cx);
            select.set_selected_index(selected, window, cx);
        });
    }

    fn choose_many_connection(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(connection) = self.connections.get(row).cloned() else { return };
        let current = Namespace { connection: connection.id.clone(), database: String::new(), schema: String::new() };
        self.many.source_kind = connection.kind;
        self.many.source = current.clone();
        let namespaces = self.root.read_with(cx, |root, _| root.data_compare_namespaces(&connection.id, &current)).unwrap_or_default();
        self.apply_many_namespaces(namespaces, None, window, cx);
        let access = self.access(&self.many.source.connection, cx);
        self.load_many_tables(access, window, cx);
        self.many_side_changed(cx);
    }

    fn choose_many_namespace(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(namespace) = self.many.namespaces.get(row).cloned() {
            self.many.source = namespace;
            let access = self.access(&self.many.source.connection, cx);
            self.load_many_tables(access, window, cx);
            self.many_side_changed(cx);
        }
    }

    /// A side was picked again: what was read of the other one is no longer about these.
    pub(super) fn many_side_changed(&mut self, cx: &mut Context<Self>) {
        self.many.columns = None;
        self.many.selected = None;
        self.reset_result(cx);
        cx.notify();
    }

    fn load_many_tables(&mut self, access: Result<super::super::Access, String>, window: &mut Window, cx: &mut Context<Self>) {
        self.many.load_run += 1;
        let run = self.many.load_run;
        self.many.tables.clear();
        self.many.rows.clear();
        self.many.loading = true;
        let source = self.many.source.clone();
        let work = cx.background_executor().spawn(async move { smol::unblock(move || access?.catalog(&source)?.tables()).await });
        self.tasks.push(cx.spawn_in(window, async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                if run != this.many.load_run {
                    return;
                }
                this.many.loading = false;
                match result {
                    Ok(names) => this.many.tables = names,
                    Err(message) => this.notice = Some((message, true)),
                }
                this.rebuild_pairs(cx);
                cx.notify();
            });
        }));
    }

    /// The list of pairs from the two lists of tables, once both are there; what was ticked stays ticked.
    pub(super) fn rebuild_pairs(&mut self, cx: &mut Context<Self>) {
        if self.scope != Scope::Tables || self.many.loading || self.tables_loading {
            return;
        }
        let mut ticked: HashSet<String> = self.many.rows.iter().filter(|row| row.ticked).map(|row| row.pair.name().to_owned()).collect();
        ticked.extend(std::mem::take(&mut self.restore_ticks));
        self.many.rows = pairing::pair_tables(&self.many.tables, &self.tables).into_iter().map(|pair| PairRow { ticked: pair.both() && ticked.contains(pair.name()), pair, status: PairStatus::Pending }).collect();
        self.many.selected = None;
        self.reset_result(cx);
        cx.notify();
    }

    pub(super) fn tick_pair(&mut self, at: usize, ticked: bool, cx: &mut Context<Self>) {
        if let Some(row) = self.many.rows.get_mut(at).filter(|row| row.pair.both()) {
            row.ticked = ticked;
            cx.notify();
        }
    }

    pub(super) fn tick_all(&mut self, ticked: bool, cx: &mut Context<Self>) {
        for row in self.many.rows.iter_mut().filter(|row| row.pair.both()) {
            row.ticked = ticked;
        }
        cx.notify();
    }

    // ---- comparing many tables -----------------------------------------------------------------------------------

    /// The ticked pairs to compare: with a table on each side.
    fn ticked_items(&self) -> Vec<Item> {
        self.many.rows.iter().enumerate().filter(|(_, row)| row.ticked).filter_map(|(index, row)| Some(Item { index, source: row.pair.source.clone()?, target: row.pair.target.clone()? })).collect()
    }

    /// The Compare button of the tab of many tables: asks a Production side first, then walks the ticked pairs one after another.
    pub(super) fn compare_many(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.running() {
            return;
        }
        self.notice = None;
        let items = self.ticked_items();
        let target = self.target.clone();
        let prepared = (|| {
            let target = target.ok_or_else(|| t!("data_compare.err_no_target").into_owned())?;
            if items.is_empty() {
                return Err(t!("data_compare.err_nothing_ticked").into_owned());
            }
            if target == self.many.source {
                return Err(t!("data_compare.err_same_schema").into_owned());
            }
            Ok((self.end_of(&self.many.source, cx)?, self.end_of(&target, cx)?, self.pair_options(Vec::new(), cx)?))
        })();
        let (source, target, options) = match prepared {
            Ok(prepared) => prepared,
            Err(message) => {
                self.phase = Phase::Failed(message);
                return cx.notify();
            }
        };
        let gates: Vec<_> = [&source.namespace.connection, &target.namespace.connection].into_iter().filter_map(|connection| self.root.read_with(cx, |root, _| root.data_compare_gate(connection)).ok()).filter(|gate| gate.confirm).collect();
        let then: super::Then = Box::new(move |this, cx| this.begin_many(items, source, target, options, cx));
        match gates.into_iter().next() {
            Some(gate) => self.confirm(gate.subject, then, window, cx),
            None => then(self, cx),
        }
    }

    fn begin_many(&mut self, items: Vec<Item>, source: End, target: End, options: Options, cx: &mut Context<Self>) {
        if self.running() {
            return;
        }
        let control = Arc::new(ApplyControl::default());
        let total = items.len();
        for item in &items {
            if let Some(row) = self.many.rows.get_mut(item.index) {
                row.status = PairStatus::Pending;
            }
        }
        self.many.progress = Some((0, total, String::new()));
        self.reset_result(cx);
        self.run += 1;
        let run = self.run;
        self.control = Some(Arc::clone(&control));
        self.phase = Phase::Running(Tally::default());
        let mode = self.mode;
        let _ = self.root.update(cx, |root, _| root.remember_data_compare_options(RememberedOptions { mode, guard_updates: self.guard_updates }));
        let (sender, receiver) = smol::channel::unbounded::<Event>();
        let rest = receiver.clone();
        let progress_task = cx.spawn(async move |this, cx| {
            while let Ok(first) = receiver.recv().await {
                let mut events = vec![first];
                while let Ok(more) = receiver.try_recv() {
                    events.push(more);
                }
                if this.update(cx, |this, cx| this.many_events(run, events, cx)).is_err() {
                    break;
                }
                cx.background_executor().timer(Duration::from_millis(120)).await;
            }
        });
        let work = cx.background_executor().spawn(async move {
            smol::unblock(move || {
                multi::run_pairs(&source, &target, &items, &options, mode, &control, &|event| {
                    let _ = sender.send_blocking(event);
                })
            })
            .await
        });
        let task = cx.spawn(async move |this, cx| {
            let result = work.await;
            // What the worker said last may not have been heard yet.
            let events: Vec<Event> = std::iter::from_fn(|| rest.try_recv().ok()).collect();
            let _ = this.update(cx, |this, cx| {
                this.many_events(run, events, cx);
                this.many_done(run, result, cx);
            });
        });
        self.tasks = vec![progress_task, task];
        cx.notify();
    }

    fn many_events(&mut self, run: u64, events: Vec<Event>, cx: &mut Context<Self>) {
        if run != self.run {
            return;
        }
        for event in events {
            match event {
                Event::Started(index) => {
                    let name = self.many.rows.get(index).map(|row| row.pair.name().to_owned()).unwrap_or_default();
                    if let Some(row) = self.many.rows.get_mut(index) {
                        row.status = PairStatus::Running;
                    }
                    if let Some(progress) = &mut self.many.progress {
                        progress.2 = name;
                    }
                }
                Event::Progress(tally) => self.phase = Phase::Running(tally),
                Event::Finished(index, result) => {
                    if let Some(row) = self.many.rows.get_mut(index) {
                        row.status = multi::status_of(result);
                    }
                    if let Some(progress) = &mut self.many.progress {
                        progress.0 += 1;
                    }
                }
            }
        }
        cx.notify();
    }

    fn many_done(&mut self, run: u64, result: Result<(), CompareError>, cx: &mut Context<Self>) {
        if run != self.run {
            return;
        }
        self.tasks.clear();
        self.control = None;
        self.phase = Phase::Idle;
        self.many.progress = None;
        for row in self.many.rows.iter_mut().filter(|row| row.status == PairStatus::Running) {
            row.status = PairStatus::Pending;
        }
        match result {
            Ok(()) => {}
            Err(CompareError::Cancelled) => self.notice = Some((t!("data_compare.cancelled").into_owned(), false)),
            Err(error) => self.phase = Phase::Failed(error.to_string()),
        }
        cx.notify();
    }

    /// A click on a pair: its differences are read again (the run kept only the counts) and shown in the grid.
    pub(super) fn show_pair(&mut self, at: usize, cx: &mut Context<Self>) {
        if self.running() {
            return;
        }
        let Some((source_table, target_table)) = self.many.rows.get(at).and_then(|row| row.pair.source.clone().zip(row.pair.target.clone())) else { return };
        let Some(target) = self.target.clone() else { return };
        let ends = self.end_of(&self.many.source, cx).and_then(|source| Ok((source, self.end_of(&target, cx)?))).and_then(|ends| Ok((ends, self.pair_options(Vec::new(), cx)?)));
        let ((source, target), options) = match ends {
            Ok(ends) => ends,
            Err(message) => {
                self.notice = Some((message, true));
                return cx.notify();
            }
        };
        self.many.selected = Some(at);
        let (mode, keep) = (self.mode, self.keep);
        let control = Arc::new(ApplyControl::default());
        let worker_control = Arc::clone(&control);
        self.spawn_walk(
            control,
            move |progress| pair::compare_tables(&source, &source_table, &target, &target_table, &options, mode, &worker_control, keep, progress),
            move |this, run, result, cx| {
                let status = match &result {
                    Ok((_, done)) => Some(PairStatus::of(&done.tally)),
                    Err(CompareError::Cancelled) => None,
                    Err(error) => Some(PairStatus::Error(error.to_string())),
                };
                this.compared_arrived(run, result.map(|(prepared, done)| (done, prepared.mapping, prepared.setup)), cx);
                if let (Some(status), Some(row)) = (status, this.many.rows.get_mut(at)) {
                    row.status = status;
                }
                // A failed pair is said in its row, not in a failure that hides the list.
                if matches!(this.phase, Phase::Failed(_)) {
                    this.phase = Phase::Idle;
                }
                cx.notify();
            },
            cx,
        );
    }

    // ---- the script of the ticked pairs --------------------------------------------------------------------------

    fn many_script(&self, cx: &gpui::App) -> Result<ManyScript, String> {
        let target = self.target.clone().ok_or_else(|| t!("data_compare.err_no_target").into_owned())?;
        // A pair already found identical has nothing to write.
        let items: Vec<Item> = self.ticked_items().into_iter().filter(|item| self.many.rows.get(item.index).is_some_and(|row| row.status != PairStatus::Identical)).collect();
        if items.is_empty() {
            return Err(t!("data_compare.err_nothing_ticked").into_owned());
        }
        Ok(ManyScript {
            source: self.end_of(&self.many.source, cx)?,
            target: self.end_of(&target, cx)?,
            items,
            options: self.pair_options(Vec::new(), cx)?,
            mode: self.mode,
            guard_updates: self.guard_updates,
            delete_extra: self.many.delete_extra,
        })
    }

    /// Runs the script of the ticked pairs off the UI thread into `sink`, then `then` with what it made.
    fn run_many_script<T: Send + 'static>(
        &mut self,
        sink: impl FnOnce(&ManyScript, &Arc<ApplyControl>) -> Result<(T, ScriptCounts), String> + Send + 'static,
        then: impl FnOnce(&mut Self, Result<(T, ScriptCounts), String>, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) {
        // A compare that runs owns the Cancel button: a second job would take it over.
        if self.running() {
            return;
        }
        let script = match self.many_script(cx) {
            Ok(script) => script,
            Err(message) => {
                self.notice = Some((message, true));
                return cx.notify();
            }
        };
        let control = Arc::new(ApplyControl::default());
        self.control = Some(Arc::clone(&control));
        self.notice = Some((t!("data_compare.script_working").into_owned(), false));
        let work = cx.background_executor().spawn(async move { smol::unblock(move || sink(&script, &control)).await });
        self.tasks.push(cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.control = None;
                this.notice = None;
                then(this, result, cx);
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub(super) fn preview_many(&mut self, cx: &mut Context<Self>) {
        self.run_many_script(
            |script, control| {
                let mut out = CappedLines { text: Vec::new(), lines: 0, cap: PREVIEW_LINES };
                let counts = script.write(&mut out, control)?;
                Ok((String::from_utf8_lossy(&out.text).into_owned(), counts))
            },
            |this, result, _| match result {
                Ok((text, counts)) => this.preview = Some(Preview::of(&text, counts)),
                Err(message) => this.notice = Some((message, true)),
            },
            cx,
        );
    }

    /// The whole script, then `then` with it.
    pub(super) fn with_many_script(&mut self, then: impl FnOnce(&mut Self, String, ScriptCounts, &mut Context<Self>) + 'static, cx: &mut Context<Self>) {
        self.run_many_script(
            |script, control| {
                let mut out = CappedBytes { bytes: Vec::new(), cap: MAX_SCRIPT_BYTES };
                let counts = script.write(&mut out, control)?;
                // Valid UTF-8 moves into the String without a second copy.
                Ok((String::from_utf8(out.bytes).unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()), counts))
            },
            |this, result, cx| match result {
                Ok((text, counts)) => then(this, text, counts, cx),
                Err(message) => this.notice = Some((message, true)),
            },
            cx,
        );
    }

    pub(super) fn save_many_script(&mut self, cx: &mut Context<Self>) {
        let directory = dirs::document_dir().or_else(dirs::home_dir).unwrap_or_default();
        if self.running() {
            return;
        }
        let prompt = crate::platform::prompt_for_new_path(cx, &directory, "data-compare.sql");
        let script = match self.many_script(cx) {
            Ok(script) => script,
            Err(message) => {
                self.notice = Some((message, true));
                return cx.notify();
            }
        };
        let control = Arc::new(ApplyControl::default());
        self.control = Some(Arc::clone(&control));
        self.tasks.push(cx.spawn(async move |this, cx| {
            let path = match prompt.await {
                Ok(Ok(Some(path))) => path,
                _ => {
                    let _ = this.update(cx, |this, cx| {
                        this.control = None;
                        cx.notify();
                    });
                    return;
                }
            };
            let shown = path.display().to_string();
            let _ = this.update(cx, |this, cx| {
                this.notice = Some((t!("data_compare.saving").into_owned(), false));
                cx.notify();
            });
            let result = cx
                .background_executor()
                .spawn(async move {
                    smol::unblock(move || {
                        let file = std::fs::File::create(&path).map_err(|error| error.to_string())?;
                        let mut out = std::io::BufWriter::new(file);
                        script.write(&mut out, &control)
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
        cx.notify();
    }

    pub(super) fn copy_many_script(&mut self, cx: &mut Context<Self>) {
        self.with_many_script(
            |this, text, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                this.notice = Some((t!("data_compare.copied").into_owned(), false));
            },
            cx,
        );
    }

    pub(super) fn open_many_in_editor(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.target.clone() else { return };
        self.with_many_script(
            move |this, text, _, cx| {
                let _ = this.root.update(cx, |root, cx| root.open_schema_compare_script(&target, text, cx));
            },
            cx,
        );
    }

    // ---- two queries ---------------------------------------------------------------------------------------------

    pub(super) fn query_edited(&mut self, event: &InputEvent, cx: &mut Context<Self>) {
        if matches!(event, InputEvent::Change) && self.many.columns.is_some() {
            self.many.columns = None;
            self.reset_result(cx);
            cx.notify();
        }
    }

    /// "Read columns": each query is run for its first row, on a session of its own, to learn the columns it returns.
    pub(super) fn read_query_columns(&mut self, cx: &mut Context<Self>) {
        if self.many.reading || self.running() {
            return;
        }
        self.notice = None;
        let (source_sql, target_sql) = (self.many.source_query.read(cx).value().to_string(), self.many.target_query.read(cx).value().to_string());
        let ends = self.target.clone().ok_or_else(|| t!("data_compare.err_no_target").into_owned()).and_then(|target| Ok((self.end_of(&self.many.source, cx)?, self.end_of(&target, cx)?)));
        let (source, target) = match ends {
            Ok(ends) => ends,
            Err(message) => {
                self.phase = Phase::Failed(message);
                return cx.notify();
            }
        };
        self.phase = Phase::Idle;
        self.many.reading = true;
        let control = Arc::new(ApplyControl::default());
        self.control = Some(Arc::clone(&control));
        let work = cx.background_executor().spawn(async move {
            smol::unblock(move || -> Result<(Vec<TableColumn>, Vec<TableColumn>), String> { Ok((pair::query_columns(&source, &source_sql, &control)?, pair::query_columns(&target, &target_sql, &control)?)) }).await
        });
        self.tasks.push(cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.many.reading = false;
                this.control = None;
                match result {
                    Ok((source, target)) => {
                        let shared: Vec<String> = source.iter().filter(|column| target.iter().any(|other| other.name.eq_ignore_ascii_case(&column.name))).map(|column| column.name.clone()).collect();
                        if shared.is_empty() {
                            this.notice = Some((t!("data_compare.err_query_no_shared").into_owned(), true));
                        } else {
                            // The key is a guess the user changes: a column called id, else the first one.
                            let guess = shared.iter().position(|name| name.eq_ignore_ascii_case("id")).unwrap_or(0);
                            let saved = std::mem::take(&mut this.restore_key);
                            let saved = Some(saved).filter(|saved| !saved.is_empty() && saved.iter().all(|key| shared.contains(key)));
                            let shared = shared.into_iter().enumerate().map(|(at, name)| (if let Some(saved) = &saved { saved.contains(&name) } else { at == guess }, name)).map(|(chosen, name)| (name, chosen)).collect();
                            this.many.columns = Some(QueryColumns { source, target, shared });
                        }
                    }
                    Err(message) => this.notice = Some((message, true)),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub(super) fn set_query_key(&mut self, at: usize, chosen: bool, cx: &mut Context<Self>) {
        if let Some(entry) = self.many.columns.as_mut().and_then(|columns| columns.shared.get_mut(at)) {
            entry.1 = chosen;
            self.mark_stale();
            cx.notify();
        }
    }

    fn query_key(&self) -> Vec<String> {
        self.many.columns.as_ref().map(|columns| columns.shared.iter().filter(|(_, chosen)| *chosen).map(|(name, _)| name.clone()).collect()).unwrap_or_default()
    }

    /// Everything the compare of the two queries is made of, from the controls as they are now.
    pub(super) fn prepare_queries(&self, cx: &gpui::App) -> Result<(super::super::core::Mapping, Setup), String> {
        let columns = self.many.columns.as_ref().ok_or_else(|| t!("data_compare.err_columns_not_read").into_owned())?;
        let target = self.target.clone().ok_or_else(|| t!("data_compare.err_no_target").into_owned())?;
        let (source_end, target_end) = (self.end_of(&self.many.source, cx)?, self.end_of(&target, cx)?);
        let options = self.pair_options(self.query_key(), cx)?;
        let (source_sql, target_sql) = (self.many.source_query.read(cx).value().to_string(), self.many.target_query.read(cx).value().to_string());
        pair::build_queries(source_end.spec(), &source_sql, &columns.source, target_end.spec(), &target_sql, &columns.target, &options)
    }

    // ---- saving as a task --------------------------------------------------------------------------------------

    /// "Save as Task…" for many tables or two queries: the sides, what is compared and the options, run again when the task runs.
    pub(super) fn save_scope_as_task(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use crate::app::tasks::spec::{CompareBody, NsJson, TablePair, TaskKind};
        let Some(target) = self.target.clone() else {
            self.notice = Some((t!("data_compare.err_no_target").into_owned(), true));
            return cx.notify();
        };
        let source = self.many.source.clone();
        let tables = self.scope == Scope::Tables;
        let key = if tables { Vec::new() } else { self.query_key() };
        let options = match self.pair_options(key.clone(), cx) {
            Ok(options) => options,
            Err(message) => {
                self.notice = Some((message, true));
                return cx.notify();
            }
        };
        let mut body = CompareBody { source: NsJson::from(&source), target: NsJson::from(&target), key, ignore: names_of(&self.ignore_input.read(cx).value()), tolerance: options.tolerance, ..Default::default() };
        let name = if tables {
            let pairs: Vec<TablePair> = self.ticked_items().into_iter().map(|item| TablePair { source: item.source, target: item.target }).collect();
            if pairs.is_empty() {
                self.notice = Some((t!("data_compare.err_nothing_ticked").into_owned(), true));
                return cx.notify();
            }
            let count = pairs.len();
            body.scope = "tables".into();
            body.pairs = pairs;
            t!("tasks.default_name_data_compare_tables", count = count, source = source.label(), target = target.label()).into_owned()
        } else {
            if self.many.columns.is_none() || body.key.is_empty() {
                self.notice = Some((t!("data_compare.err_columns_not_read").into_owned(), true));
                return cx.notify();
            }
            body.scope = "queries".into();
            body.source_query = self.many.source_query.read(cx).value().to_string();
            body.target_query = self.many.target_query.read(cx).value().to_string();
            t!("tasks.default_name_data_compare_queries", source = source.label(), target = target.label()).into_owned()
        };
        let draft = crate::app::tasks::TaskDraft {
            kind: TaskKind::CompareData,
            connection_id: source.connection.clone(),
            name,
            writes: None,
            body: serde_json::to_value(&body).unwrap_or_default(),
            existing: None,
            asks_folder: true,
            asks_script: false,
        };
        let tab_id = self.tab_id;
        let _ = self.root.update(cx, |root, cx| root.open_save_task_from_wizard(tab_id, draft, window, cx));
    }

    /// A task of this kind is edited: the tab opens in its scope with what it was saved with.
    pub(in crate::app) fn restore_scope(&mut self, body: &crate::app::tasks::spec::CompareBody, restore: super::super::Restore, window: &mut Window, cx: &mut Context<Self>) {
        let scope = match body.scope.as_str() {
            "tables" => Scope::Tables,
            "queries" => Scope::Queries,
            _ => return,
        };
        self.many.source = (&body.source).into();
        if let Some(kind) = self.connections.iter().find(|connection| connection.id == self.many.source.connection).map(|connection| connection.kind) {
            self.many.source_kind = kind;
        }
        if let Some(row) = self.connections.iter().position(|connection| connection.id == self.many.source.connection) {
            self.many.connection_select.update(cx, |select, cx| select.set_selected_index(Some(IndexPath::default().row(row)), window, cx));
        }
        let target: Namespace = (&body.target).into();
        if let Some(row) = self.connections.iter().position(|connection| connection.id == target.connection) {
            self.connection_select.update(cx, |select, cx| select.set_selected_index(Some(IndexPath::default().row(row)), window, cx));
        }
        self.apply_namespaces(restore.target_namespaces, Some(target), window, cx);
        self.load_tables(restore.target_access, window, cx);
        self.ignore_input.update(cx, |input, cx| input.set_value(body.ignore.join(", "), window, cx));
        if body.tolerance > 0.0 {
            self.tolerance_input.update(cx, |input, cx| input.set_value(body.tolerance.to_string(), window, cx));
        }
        self.scope = scope;
        self.reset_result(cx);
        let current = self.many.source.clone();
        self.apply_many_namespaces(restore.source_namespaces, Some(current), window, cx);
        self.load_many_tables(restore.source_access, window, cx);
        if scope == Scope::Tables {
            self.restore_ticks = body.pairs.iter().map(|pair| pair.source.clone()).collect();
        } else {
            self.many.source_query.update(cx, |input, cx| input.set_value(body.source_query.clone(), window, cx));
            self.many.target_query.update(cx, |input, cx| input.set_value(body.target_query.clone(), window, cx));
            self.restore_key = body.key.clone();
        }
        cx.notify();
    }

    // ---- exporting the differences ---------------------------------------------------------------------------------

    /// "Export diff…": the differences the grid shows (the chips apply) as a CSV file, through the exporter of the results grid.
    pub(super) fn export_diff(&mut self, cx: &mut Context<Self>) {
        use engine_export::{ExportCell, ExportDialect, ExportFormat, TableExporter};
        let Some(compared) = self.compared.clone() else { return };
        let shown = self.table.read(cx).delegate().shown.clone();
        let directory = dirs::document_dir().or_else(dirs::home_dir).unwrap_or_default();
        let prompt = crate::platform::prompt_for_new_path(cx, &directory, "data-compare-diff.csv");
        self.tasks.push(cx.spawn(async move |this, cx| {
            let path = match prompt.await {
                Ok(Ok(Some(path))) => path,
                _ => return,
            };
            let shown_path = path.display().to_string();
            let result = cx
                .background_executor()
                .spawn(async move {
                    smol::unblock(move || -> Result<usize, String> {
                        let mut columns = vec!["status".to_owned()];
                        columns.extend(compared.plan.columns.iter().map(|column| column.name.clone()));
                        let mut exporter = TableExporter::create(&path, ExportFormat::Csv, ExportDialect::Postgres, "data_compare".into(), columns)?;
                        for index in shown {
                            let Some(row) = compared.store.rows.get(index) else { continue };
                            let status = match row.status {
                                Status::Different => "different",
                                Status::OnlySource => "only_source",
                                Status::OnlyTarget => "only_target",
                            };
                            // As the grid shows a cell: where a value differs, the target's then the source's.
                            let cells: Vec<Option<String>> = (0..compared.plan.columns.len())
                                .map(|at| match (row.status, &row.source, &row.target) {
                                    (Status::Different, Some(source), Some(target)) if row.changed.contains(&(at as u32)) => Some(format!("{} \u{2192} {}", target[at].as_deref().unwrap_or("NULL"), source[at].as_deref().unwrap_or("NULL"))),
                                    (_, Some(source), _) => source[at].clone(),
                                    (_, None, Some(target)) => target[at].clone(),
                                    _ => None,
                                })
                                .collect();
                            let mut line = vec![ExportCell::Text(status)];
                            line.extend(cells.iter().map(|cell| cell.as_deref().map_or(ExportCell::Null, ExportCell::Text)));
                            exporter.write_cells(&line)?;
                        }
                        exporter.finish()
                    })
                    .await
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.notice = Some(match result {
                    Ok(rows) => (t!("data_compare.exported", rows = rows, path = shown_path).into_owned(), false),
                    Err(error) => (t!("data_compare.not_saved", path = shown_path, error = error).into_owned(), true),
                });
                cx.notify();
            });
        }));
    }

    // ---- what the scopes draw --------------------------------------------------------------------------------------

    /// The scope switch.
    pub(super) fn scope_switch(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let tab_id = self.tab_id;
        let current = self.scope;
        div()
            .debug_selector(|| "data-compare-scope".into())
            .child(
                ButtonGroup::new(("data-compare-scope-group", tab_id))
                    .outline()
                    .compact()
                    .with_size(gpui_component::Size::XSmall)
                    .children(SCOPES.iter().enumerate().map(|(at, scope)| {
                        Button::new(("data-compare-scope-option", at)).debug_selector(move || format!("data-compare-scope-{at}")).label(scope_label(*scope)).selected(current == *scope)
                    }))
                    .on_click(cx.listener(|this, selected: &Vec<usize>, window, cx| {
                        if let Some(scope) = selected.first().and_then(|at| SCOPES.get(*at)) {
                            this.set_scope(*scope, window, cx);
                        }
                    })),
            )
            .into_any_element()
    }

    /// The row with the source side's connection and schema (the target's are the ones the tab has).
    pub(super) fn source_pickers(&self) -> gpui::AnyElement {
        let field = |label: std::borrow::Cow<'static, str>, width: f32, body: Div| div().flex().items_center().gap(px(6.0)).child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(label)).child(body.w(px(width)));
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(px(14.0))
            .gap_y(px(6.0))
            .child(field(t!("data_compare.source"), 180.0, div().debug_selector(|| "data-compare-source-connection".into()).child(Select::new(&self.many.connection_select).small().w_full().menu_max_h(px(260.0)))))
            .child(div().debug_selector(|| "data-compare-source-namespace".into()).w(px(200.0)).child(Select::new(&self.many.namespace_select).small().w_full().menu_max_h(px(260.0))))
            .into_any_element()
    }

    /// The two query boxes and the key, chosen from the columns the queries return.
    pub(super) fn queries_panel(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let tab_id = self.tab_id;
        let column = |label: std::borrow::Cow<'static, str>, selector: &'static str, input: &Entity<TextareaState>| {
            div().flex_1().min_w_0().flex().flex_col().gap(px(3.0)).child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(label)).child(div().debug_selector(move || selector.into()).child(Textarea::new(input)))
        };
        let key: gpui::AnyElement = match &self.many.columns {
            Some(columns) => div()
                .debug_selector(|| "data-compare-query-key".into())
                .flex()
                .flex_wrap()
                .items_center()
                .gap_x(px(12.0))
                .child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(t!("data_compare.query_key")))
                .children(columns.shared.iter().enumerate().map(|(at, (name, chosen))| {
                    div().debug_selector(move || format!("data-compare-query-key-{at}")).child(Checkbox::new(("data-compare-query-key-box", at)).label(name.clone()).checked(*chosen).on_click(cx.listener(move |this, value: &bool, _, cx| this.set_query_key(at, *value, cx))))
                }))
                .into_any_element(),
            None => div().text_size(px(11.0)).text_color(theme::text_muted()).child(t!("data_compare.query_read_first")).into_any_element(),
        };
        div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(div().flex().gap(px(12.0)).child(column(t!("data_compare.source_query"), "data-compare-query-source", &self.many.source_query)).child(column(t!("data_compare.target_query"), "data-compare-query-target", &self.many.target_query)))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(12.0))
                    .child(
                        Button::new(("data-compare-read-columns", tab_id))
                            .debug_selector(|| "data-compare-read-columns".into())
                            .label(t!("data_compare.read_columns"))
                            .compact()
                            .disabled(self.many.reading || self.running())
                            .on_click(cx.listener(|this, _, _, cx| this.read_query_columns(cx))),
                    )
                    .child(key),
            )
            .into_any_element()
    }

    /// The pairs: a checkbox, the name, where the pair stands. The list builds only the rows in view.
    pub(super) fn pair_list(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let count = self.many.rows.len();
        let summary = pairing::summarize(self.many.rows.iter().map(|row| (&row.pair, &row.status)));
        let header = if self.many.loading || self.tables_loading {
            t!("data_compare.pairs_loading").into_owned()
        } else {
            t!("data_compare.pairs_summary", tables = count, ticked = self.many.ticked(), identical = summary.identical, differs = summary.differs, only_source = summary.only_source, only_target = summary.only_target, errors = summary.errors).into_owned()
        };
        div()
            .debug_selector(|| "data-compare-pairs".into())
            .flex_shrink_0()
            .h(px(190.0))
            .min_h(px(72.0))
            .flex()
            .flex_col()
            .border_b_1()
            .border_color(theme::border())
            .child(div().debug_selector(|| "data-compare-pairs-summary".into()).flex_shrink_0().px(px(12.0)).py(px(3.0)).text_size(px(11.0)).text_color(theme::text_muted()).child(header))
            .child(
                div().relative().flex_1().min_h_0().w_full().child(
                    uniform_list("data-compare-pair-rows", count, cx.processor(move |this, range: std::ops::Range<usize>, _, cx| range.map(|at| this.pair_row(at, cx)).collect::<Vec<_>>()))
                        .track_scroll(&self.many.list_scroll)
                        .size_full(),
                )
                .child(Scrollbar::new(&self.many.list_scroll)),
            )
            .into_any_element()
    }

    fn pair_row(&self, at: usize, cx: &mut Context<Self>) -> gpui::AnyElement {
        let Some(row) = self.many.rows.get(at) else { return div().into_any_element() };
        let both = row.pair.both();
        let name = match (&row.pair.source, &row.pair.target) {
            (Some(source), Some(target)) if source != target => format!("{source} \u{2192} {target}"),
            _ => row.pair.name().to_owned(),
        };
        let (status, color) = match (&row.pair.source, &row.pair.target, &row.status) {
            (Some(_), None, _) => (t!("data_compare.pair_only_source").into_owned(), theme::success()),
            (None, Some(_), _) => (t!("data_compare.pair_only_target").into_owned(), theme::danger()),
            (_, _, PairStatus::Pending) => (String::new(), theme::text_muted()),
            (_, _, PairStatus::Running) => (t!("data_compare.pair_running").into_owned(), theme::text_muted()),
            (_, _, PairStatus::Identical) => (t!("data_compare.pair_identical").into_owned(), theme::text_muted()),
            (_, _, PairStatus::Differs(count)) => (t!("data_compare.pair_differs", count = *count).into_owned(), theme::accent()),
            (_, _, PairStatus::Error(message)) => (t!("data_compare.pair_error", error = message.replace(['\n', '\r'], " ")).into_owned(), theme::danger()),
        };
        let running = self.running();
        div()
            .id(("data-compare-pair", at))
            .debug_selector(move || format!("data-compare-pair-{at}"))
            .h(px(26.0))
            .px(px(12.0))
            .flex()
            .items_center()
            .gap(px(10.0))
            .when(self.many.selected == Some(at), |row| row.bg(theme::selected()))
            .child(div().debug_selector(move || format!("data-compare-pair-tick-{at}")).child(Checkbox::new(("data-compare-pair-box", at)).checked(row.ticked).disabled(!both || running).on_click(cx.listener(move |this, value: &bool, _, cx| this.tick_pair(at, *value, cx)))))
            .child(
                div()
                    .id(("data-compare-pair-show", at))
                    .debug_selector(move || format!("data-compare-pair-show-{at}"))
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .when(both, |cell| cell.cursor_pointer().on_click(cx.listener(move |this, _, _, cx| this.show_pair(at, cx))))
                    .child(div().flex_1().min_w_0().truncate().text_size(px(12.0)).text_color(if both { theme::text() } else { theme::text_muted() }).child(name))
                    .child(div().max_w(px(380.0)).truncate().text_size(px(11.5)).text_color(color).child(status)),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn a_script_held_in_memory_stops_at_its_cap_and_says_to_use_save() {
        let mut out = CappedBytes { bytes: Vec::new(), cap: 8 };
        out.write_all(b"12345678").unwrap();
        let error = out.write_all(b"9").unwrap_err();
        assert!(error.to_string().contains("Use Save"), "{error}");
        assert_eq!(out.bytes, b"12345678");
    }
}
