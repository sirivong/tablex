//! "Dependencies…" on a table, view or column row of the tree: what the object uses, what uses it, and for a column the columns of the
//! same name elsewhere and the statements of the query history that name it (see `crate::dependencies`, which has no GPUI).
//!
//! The answer is made off the UI thread from three places: the object's own description (foreign keys in and out, triggers: the same
//! `describe_object` Properties reads), the server's dependency catalogs and a text search of definitions, read on a session of its own
//! (the one the sidebar's table sizes use: never a SQL tab's), and the local query history. Each item is graded certain, likely or
//! possible, and a click opens it (a table or view in a data tab, a routine, trigger or statement in a SQL editor). The answers are kept
//! until the tree refreshes; a catalog view a server lacks is said, and the text search goes on. Closing the dialog drops the read.

use std::sync::Arc;

use gpui::{uniform_list, Task, UniformListScrollHandle, WeakEntity};
use gpui_component::dialog::DialogFooter;

use super::data_transfer::Namespace;
use super::object_actions::ObjectKind;
use super::table_stats::StatsSource;
use super::*;
use crate::dependencies::{self, sql::Gap, Direction, Grade, HistoryStatement, Item, Kind, Open, Subject};
use crate::properties_model::PropertiesKey;
use crate::sql_ddl::dialect_for;

const ROW_HEIGHT: f32 = 26.0;
/// The most statements of the history looked at.
const HISTORY_LIMIT: u32 = 300;

#[cfg(test)]
thread_local! {
    static LAST_DIALOG: std::cell::RefCell<Option<WeakEntity<DependenciesDialog>>> = const { std::cell::RefCell::new(None) };
}

/// The dialog opened last (tests read it and drive it).
#[cfg(test)]
pub(in crate::app) fn last_dialog() -> Option<gpui::Entity<DependenciesDialog>> {
    LAST_DIALOG.with(|last| last.borrow().as_ref().and_then(WeakEntity::upgrade))
}

/// What the dialog says besides the items.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) enum Note {
    /// A catalog this server lacks (or may not read): what is lost, and the server's words.
    Gap(Gap, String),
    /// No session to read the catalogs with.
    NoSession(String),
    /// The history could not be read.
    History,
}

/// An answer: the graded items and what could not be read.
#[derive(Debug, Default, PartialEq, Eq)]
pub(in crate::app) struct Report {
    pub(in crate::app) items: Vec<Item>,
    pub(in crate::app) notes: Vec<Note>,
}

/// What a dependencies dialog was asked about: the row of the tree it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct Origin {
    pub(in crate::app) connection: String,
    pub(in crate::app) kind: ConnectionKind,
    pub(in crate::app) database: String,
    pub(in crate::app) schema: String,
    pub(in crate::app) object: String,
    pub(in crate::app) column: Option<String>,
}

type Key = (String, u64, String, String, String, Option<String>);

/// The answers kept until the tree refreshes.
#[derive(Default)]
pub(super) struct DependenciesState {
    cache: Vec<(Key, Arc<Report>)>,
    /// Answers made (tests count them).
    #[cfg(test)]
    pub(super) reads: usize,
}

impl DependenciesState {
    fn cached(&self, key: &Key) -> Option<Arc<Report>> {
        self.cache.iter().find(|(cached, _)| cached == key).map(|(_, report)| Arc::clone(report))
    }

    fn remember(&mut self, key: Key, report: Arc<Report>) {
        self.cache.retain(|(cached, _)| *cached != key);
        self.cache.push((key, report));
        if self.cache.len() > 32 {
            self.cache.remove(0);
        }
    }

    /// The tree refreshed (a node, a connection, a structure change): what was read may be out of date.
    pub(super) fn forget(&mut self) {
        self.cache.clear();
    }
}

enum Phase {
    Loading,
    Ready(Arc<Report>),
    Failed(String),
}

/// A line of the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Row {
    Header(Direction, usize),
    Item(usize),
}

pub(in crate::app) struct DependenciesDialog {
    root: WeakEntity<AppRoot>,
    origin: Origin,
    phase: Phase,
    show_possible: bool,
    rows: Vec<Row>,
    scroll: UniformListScrollHandle,
    /// The read in flight; dropped with the dialog.
    task: Option<Task<()>>,
}

fn grade_label(grade: Grade) -> String {
    match grade {
        Grade::Certain => t!("deps.grade_certain"),
        Grade::Likely => t!("deps.grade_likely"),
        Grade::Possible => t!("deps.grade_possible"),
    }
    .into_owned()
}

fn grade_color(grade: Grade) -> gpui::Rgba {
    match grade {
        Grade::Certain => theme::success(),
        Grade::Likely => theme::warning(),
        Grade::Possible => theme::text_faint(),
    }
}

fn kind_label(kind: Kind) -> String {
    match kind {
        Kind::ForeignKey => t!("deps.kind_foreign_key"),
        Kind::Table => t!("deps.kind_table"),
        Kind::View => t!("deps.kind_view"),
        Kind::MaterializedView => t!("deps.kind_materialized_view"),
        Kind::Routine => t!("deps.kind_routine"),
        Kind::Trigger => t!("deps.kind_trigger"),
        Kind::Column => t!("deps.kind_column"),
        Kind::History => t!("deps.kind_history"),
    }
    .into_owned()
}

fn direction_label(direction: Direction) -> String {
    match direction {
        Direction::Uses => t!("deps.uses"),
        Direction::UsedBy => t!("deps.used_by"),
        Direction::Related => t!("deps.related"),
    }
    .into_owned()
}

fn note_text(note: &Note) -> String {
    match note {
        Note::Gap(Gap::CatalogViews, error) => t!("deps.note_catalog_views", error = error).into_owned(),
        Note::Gap(Gap::SameName, error) => t!("deps.note_same_name", error = error).into_owned(),
        Note::NoSession(error) => t!("deps.note_no_session", error = error).into_owned(),
        Note::History => t!("deps.note_history").into_owned(),
    }
}

impl Origin {
    fn subject_label(&self) -> String {
        let place = if self.schema.is_empty() { &self.database } else { &self.schema };
        let table = if place.is_empty() { self.object.clone() } else { format!("{place}.{}", self.object) };
        match &self.column {
            Some(column) => format!("{table}.{column}"),
            None => table,
        }
    }
}

impl DependenciesDialog {
    fn new(root: WeakEntity<AppRoot>, origin: Origin) -> Self {
        Self { root, origin, phase: Phase::Loading, show_possible: true, rows: Vec::new(), scroll: UniformListScrollHandle::new(), task: None }
    }

    fn finish(&mut self, result: Result<Arc<Report>, String>, cx: &mut Context<Self>) {
        self.phase = match result {
            Ok(report) => Phase::Ready(report),
            Err(error) => Phase::Failed(error),
        };
        self.rebuild();
        cx.notify();
    }

    /// The flat list: a header per direction that has items, then its items (the possible ones only when asked for).
    fn rebuild(&mut self) {
        self.rows.clear();
        let Phase::Ready(report) = &self.phase else { return };
        for direction in [Direction::Uses, Direction::UsedBy, Direction::Related] {
            let shown: Vec<usize> = report.items.iter().enumerate().filter(|(_, item)| item.direction == direction && (self.show_possible || item.grade != Grade::Possible)).map(|(at, _)| at).collect();
            if !shown.is_empty() {
                self.rows.push(Row::Header(direction, shown.len()));
                self.rows.extend(shown.into_iter().map(Row::Item));
            }
        }
    }

    fn open(&mut self, at: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Phase::Ready(report) = &self.phase else { return };
        let Some(item) = report.items.get(at) else { return };
        if item.open == Open::Nothing {
            return;
        }
        let (origin, open) = (self.origin.clone(), item.open.clone());
        window.close_dialog(cx);
        let _ = self.root.update(cx, |root, cx| root.open_dependency(&origin, open, window, cx));
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.phase = Phase::Loading;
        self.rows.clear();
        let (origin, dialog) = (self.origin.clone(), cx.weak_entity());
        self.task = self.root.update(cx, |root, root_cx| root.read_dependencies(&origin, dialog, true, root_cx)).ok().flatten();
        cx.notify();
    }

    #[cfg(test)]
    pub(in crate::app) fn snapshot(&self) -> Snapshot {
        let report = match &self.phase {
            Phase::Ready(report) => Some(Arc::clone(report)),
            _ => None,
        };
        Snapshot { loading: matches!(self.phase, Phase::Loading), report, shown: self.rows.iter().filter(|row| matches!(row, Row::Item(_))).count(), show_possible: self.show_possible }
    }
}

/// What a test reads of the dialog.
#[cfg(test)]
pub(in crate::app) struct Snapshot {
    pub(in crate::app) loading: bool,
    pub(in crate::app) report: Option<Arc<Report>>,
    /// The items on screen (the possible ones are hidden when the box is off).
    pub(in crate::app) shown: usize,
    pub(in crate::app) show_possible: bool,
}

impl Render for DependenciesDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let toolbar = div()
            .flex()
            .items_center()
            .gap(px(10.0))
            .child(div().flex_1().min_w_0().truncate().text_size(px(12.0)).font_weight(gpui::FontWeight::SEMIBOLD).child(self.origin.subject_label()))
            .child(div().debug_selector(|| "deps-possible".into()).child(Checkbox::new("deps-possible-box").label(ts!("deps.show_possible")).checked(self.show_possible).on_click(cx.listener(|this, checked: &bool, _, cx| {
                this.show_possible = *checked;
                this.rebuild();
                cx.notify();
            }))))
            .child(Button::new("deps-refresh").label(t!("deps.refresh")).compact().small().ghost().debug_selector(|| "deps-refresh".into()).disabled(matches!(self.phase, Phase::Loading)).on_click(cx.listener(|this, _, _, cx| this.refresh(cx))));
        let body: gpui::AnyElement = match &self.phase {
            Phase::Loading => div().debug_selector(|| "deps-loading".into()).p(px(12.0)).text_size(px(12.0)).text_color(theme::text_muted()).child(t!("deps.loading")).into_any_element(),
            Phase::Failed(error) => div().debug_selector(|| "deps-error".into()).p(px(12.0)).text_size(px(12.0)).text_color(theme::danger()).child(t!("deps.failed", error = error).into_owned()).into_any_element(),
            Phase::Ready(report) if !report.items.iter().any(|item| self.show_possible || item.grade != Grade::Possible) => {
                let _ = report;
                div().debug_selector(|| "deps-empty".into()).p(px(12.0)).text_size(px(12.0)).text_color(theme::text_muted()).child(t!("deps.empty")).into_any_element()
            }
            Phase::Ready(report) => {
                let report = Arc::clone(report);
                let rows = self.rows.clone();
                uniform_list(
                    "deps-list",
                    rows.len(),
                    cx.processor(move |_, range: std::ops::Range<usize>, _, cx| {
                        range
                            .map(|index| match rows[index] {
                                Row::Header(direction, count) => div()
                                    .debug_selector(move || format!("deps-header-{index}"))
                                    .h(px(ROW_HEIGHT))
                                    .flex()
                                    .items_center()
                                    .px(px(8.0))
                                    .text_size(px(11.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme::text_muted())
                                    .child(format!("{} ({count})", direction_label(direction)))
                                    .into_any_element(),
                                Row::Item(at) => {
                                    let item = &report.items[at];
                                    let openable = item.open != Open::Nothing;
                                    let qualified = if item.schema.is_empty() { item.name.clone() } else { format!("{}.{}", item.schema, item.name) };
                                    div()
                                        .id(("deps-row", index))
                                        .debug_selector(move || format!("deps-row-{index}"))
                                        .h(px(ROW_HEIGHT))
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .px(px(8.0))
                                        .text_size(px(12.0))
                                        .child(div().debug_selector(move || format!("deps-grade-{index}")).w(px(92.0)).flex_shrink_0().text_size(px(10.5)).font_weight(gpui::FontWeight::SEMIBOLD).text_color(grade_color(item.grade)).child(grade_label(item.grade)))
                                        .child(div().w(px(104.0)).flex_shrink_0().truncate().text_color(theme::text_muted()).child(kind_label(item.kind)))
                                        .child(div().flex_shrink_0().max_w(px(300.0)).truncate().child(qualified))
                                        .child(div().flex_1().min_w_0().truncate().text_size(px(11.0)).text_color(theme::text_faint()).child(item.detail.clone()))
                                        .when(openable, |this| {
                                            this.cursor_pointer().hover(|style| style.bg(theme::hover())).on_click(cx.listener(move |this: &mut Self, _, window, cx| this.open(at, window, cx)))
                                        })
                                        .into_any_element()
                                }
                            })
                            .collect()
                    }),
                )
                .track_scroll(&self.scroll)
                .h_full()
                .into_any_element()
            }
        };
        // What could not be read is said above the list, where a long list does not push it out of sight.
        let notes: Vec<gpui::AnyElement> = match &self.phase {
            Phase::Ready(report) => report.notes.iter().enumerate().map(|(at, note)| div().debug_selector(move || format!("deps-note-{at}")).text_size(px(11.0)).text_color(theme::warning()).child(note_text(note)).into_any_element()).collect(),
            _ => Vec::new(),
        };
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .w_full()
            .child(toolbar)
            .children(notes)
            .child(div().debug_selector(|| "deps-body".into()).h(px(380.0)).w_full().border_1().border_color(theme::border()).rounded(px(4.0)).child(body))
            .child(div().text_size(px(11.0)).text_color(theme::text_faint()).child(t!("deps.legend")))
    }
}

impl AppRoot {
    /// The row `id` as what a dependencies dialog is asked about: a table, view or materialized view of a SQL connection whose driver
    /// describes tables, or one of its columns.
    pub(in crate::app) fn dependencies_origin_of(&self, id: &NavigatorNodeId) -> Option<Origin> {
        let (connection, database, schema, object, column) = match id {
            NavigatorNodeId::Object { connection, database, schema, object } if ObjectKind::of(self.navigator.object_kind(id)).is_some() => (connection, database, schema, object, None),
            NavigatorNodeId::Column { connection, database, schema, object, column } => (connection, database, schema, object, Some(column.clone())),
            _ => return None,
        };
        let saved = self.saved_connections.iter().find(|saved| saved.matches_id(connection))?;
        let kind = saved.kind;
        (!saved.has_quirk(engine_connect::preset::Quirk::NoDependencies) && dialect_for(kind).is_some() && self.schema_compare_supported(connection)).then(|| Origin { connection: connection.clone(), kind, database: database.clone(), schema: schema.clone(), object: object.clone(), column })
    }

    /// Whether the row `id` is a view or a materialized view (its columns are not a table's).
    fn dependencies_subject(&self, origin: &Origin) -> Subject {
        let table = NavigatorNodeId::Object { connection: origin.connection.clone(), database: origin.database.clone(), schema: origin.schema.clone(), object: origin.object.clone() };
        let is_view = matches!(ObjectKind::of(self.navigator.object_kind(&table)), Some(ObjectKind::View | ObjectKind::MaterializedView));
        // The catalogs of MySQL, MariaDB and ClickHouse name a table by its database; the others by its schema.
        let by_database = matches!(origin.kind, ConnectionKind::Mysql | ConnectionKind::Mariadb | ConnectionKind::Clickhouse);
        let place = if by_database || origin.schema.is_empty() { origin.database.clone() } else { origin.schema.clone() };
        Subject { kind: origin.kind, place, name: origin.object.clone(), is_view, column: origin.column.clone() }
    }

    /// "Dependencies…" on the row `id`.
    pub(in crate::app) fn open_dependencies(&mut self, id: &NavigatorNodeId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(origin) = self.dependencies_origin_of(id) else { return };
        let title = t!("deps.title", name = origin.subject_label()).into_owned();
        let root = cx.weak_entity();
        let dialog = cx.new(|_| DependenciesDialog::new(root, origin.clone()));
        #[cfg(test)]
        LAST_DIALOG.with(|last| *last.borrow_mut() = Some(dialog.downgrade()));
        let task = self.read_dependencies(&origin, dialog.downgrade(), false, cx);
        dialog.update(cx, |dialog, _| dialog.task = task);
        window.open_dialog(cx, move |shell, _, _| {
            shell
                .title(title.clone())
                .w(px(860.0))
                .child(dialog.clone())
                .footer(DialogFooter::new().child(Button::new("deps-close").label(t!("common.close")).compact().ghost().debug_selector(|| "deps-close".into()).on_click(|_, window, cx| window.close_dialog(cx))))
        });
    }

    /// Starts the read for `dialog`: from the answers kept until the tree refreshes unless `refresh`, else off the UI thread. The task
    /// belongs to the dialog.
    fn read_dependencies(&mut self, origin: &Origin, dialog: WeakEntity<DependenciesDialog>, refresh: bool, cx: &mut Context<Self>) -> Option<Task<()>> {
        let subject = self.dependencies_subject(origin);
        let session = self.driver_runtime.connection_ids.get(&origin.connection).copied().unwrap_or(0);
        let key: Key = (origin.connection.clone(), session, origin.database.clone(), subject.place.clone(), origin.object.clone(), origin.column.clone());
        if !refresh {
            if let Some(found) = self.object_dependencies.cached(&key) {
                let _ = dialog.update(cx, |dialog, cx| dialog.finish(Ok(found), cx));
                return None;
            }
        }
        #[cfg(test)]
        {
            self.object_dependencies.reads += 1;
        }
        let properties_key = PropertiesKey { connection: origin.connection.clone(), database: origin.database.clone(), schema: origin.schema.clone(), object: origin.object.clone(), session };
        // The description: the fixture's, or the driver's off the UI thread.
        let (now, later) = match self.scenario_ui.service.as_ref() {
            Some(service) => (Some(crate::ui_fixture_properties::table_properties(service.scenario().fixture, &properties_key.connection, &properties_key.schema, &properties_key.object)), None),
            None => match self.spawn_describe(&properties_key, cx) {
                Ok(work) => (None, Some(work)),
                Err(error) => (Some(Err(error.to_string())), None),
            },
        };
        let database = matches!(origin.kind, ConnectionKind::Postgres | ConnectionKind::Mssql).then(|| origin.database.clone());
        let source = self.table_stats_source(&origin.connection, database);
        let connection = origin.connection.clone();
        Some(cx.spawn(async move |this, cx| {
            let properties = match (now, later) {
                (Some(result), _) => result.ok(),
                (None, Some(work)) => work.await.ok(),
                (None, None) => None,
            };
            let job_subject = subject.clone();
            let found = cx.background_executor().spawn(async move { smol::unblock(move || read_catalogs(source, &job_subject, &connection)).await }).await;
            let _ = this.update(cx, |this, cx| {
                let result = found.map(|(rows_items, statements, mut notes)| {
                    let mut items = properties.map(|properties| dependencies::items_from_properties(&subject, &properties)).unwrap_or_default();
                    items.extend(rows_items);
                    match statements {
                        Some(statements) => items.extend(dependencies::items_from_history(&subject, &statements)),
                        None => notes.push(Note::History),
                    }
                    Arc::new(Report { items: dependencies::merge(items), notes })
                });
                if let Ok(report) = &result {
                    this.object_dependencies.remember(key, Arc::clone(report));
                }
                let _ = dialog.update(cx, |dialog, cx| dialog.finish(result, cx));
            });
        }))
    }

    /// An item was clicked: a table or view opens in a data tab, a definition or a statement in a SQL editor on the subject's namespace.
    pub(in crate::app) fn open_dependency(&mut self, origin: &Origin, open: Open, window: &mut Window, cx: &mut Context<Self>) {
        match open {
            Open::Nothing => {}
            Open::Table { schema, name } => {
                // The catalogs of MySQL, MariaDB and ClickHouse put a table in a database; the others in a schema of this database.
                let by_database = matches!(origin.kind, ConnectionKind::Mysql | ConnectionKind::Mariadb | ConnectionKind::Clickhouse);
                let namespace = if schema.is_empty() {
                    Namespace { connection: origin.connection.clone(), database: origin.database.clone(), schema: origin.schema.clone() }
                } else if by_database {
                    let schema = self.default_schema_of_database(&origin.connection, &schema);
                    Namespace { connection: origin.connection.clone(), database: schema.clone(), schema }
                } else {
                    Namespace { connection: origin.connection.clone(), database: origin.database.clone(), schema }
                };
                self.open_found_row(&namespace, &name, "", window, cx);
            }
            Open::Text { text, .. } => {
                let id = NavigatorNodeId::Object { connection: origin.connection.clone(), database: origin.database.clone(), schema: origin.schema.clone(), object: origin.object.clone() };
                if self.open_new_query_for_node(&id, cx) {
                    if let Some(tab) = self.workspace.active_tab_mut() {
                        tab.sql = text;
                    }
                    cx.notify();
                }
            }
        }
    }
}

/// Runs the catalog reads of `subject` on a session of its own and the search of the history (blocking: off the UI thread). The items
/// of the rows, the statements of the history (`None` when it could not be read) and what could not be read.
#[allow(clippy::type_complexity)]
fn read_catalogs(source: Result<StatsSource, String>, subject: &Subject, connection: &str) -> Result<(Vec<Item>, Option<Vec<HistoryStatement>>, Vec<Note>), String> {
    let mut notes = Vec::new();
    let mut rows = Vec::new();
    match source {
        Err(message) => notes.push(Note::NoSession(message)),
        Ok(source) => {
            let mut session = source.open().map_err(|error| error.to_string())?;
            for query in dependencies::sql::queries(subject) {
                match session.rows(&query.sql) {
                    Ok(found) => rows.extend(found),
                    Err(error) => match query.gap {
                        Some(gap) => notes.push(Note::Gap(gap, error.to_string())),
                        None => return Err(error.to_string()),
                    },
                }
            }
        }
    }
    let items = dependencies::items_from_rows(subject, &rows);
    let words = [Some(subject.name.as_str()), subject.column.as_deref()].into_iter().flatten().collect::<Vec<_>>().join(" ");
    let filter = engine_storage::history::HistoryFilter { text: words, scopes: vec![engine_storage::history::Scope { conn_uuid: connection.to_owned(), databases: Vec::new() }], ..Default::default() };
    let statements = engine_storage::history::search(&filter, None, HISTORY_LIMIT).ok().map(|entries| entries.into_iter().map(|entry| HistoryStatement { text: entry.filter }).collect());
    Ok((items, statements, notes))
}
