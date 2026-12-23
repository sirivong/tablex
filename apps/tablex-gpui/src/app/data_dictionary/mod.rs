//! Export Data Dictionary: the tables and views of a schema (or the collections of a MongoDB database) written to one Markdown or HTML
//! file, with their columns, keys, foreign keys, indexes, views' sources and the server's row estimates and comments.
//!
//! * `job`: the read on sessions of its own and the write, off the UI thread (see there);
//! * this file: "Export Data Dictionary…" in the navigator menu of a schema or database and in the command palette, and the dialog:
//!   the objects (a filter, all checked), the format, what to include, the MongoDB sample size; then the native save panel. Export closes
//!   the dialog and starts the run in a tab of its own;
//! * `run`: that tab: the progress with Cancel, and Open / Reveal when the file is written, or the error (a run is a tab, so the rest of
//!   the app stays usable, and a second export is a second tab).
//!
//! The file is made of `crate::data_dictionary` (no GPUI): no host, port or user name is read into it. What cannot start (the window is
//! closing, the connection is gone) keeps the dialog open with the error. Nothing is sent to the server but the catalog reads Schema
//! Compare and the sidebar's table sizes already send.

pub(super) mod job;
mod run;
// In a `tests` folder: it opens a driver session itself, which `no_app_code_opens_a_driver_session_except_through_the_connector` allows only there.
#[cfg(test)]
#[path = "tests/live.rs"]
mod live;

use std::path::PathBuf;

use gpui::{uniform_list, Entity, SharedString, Subscription, Task, UniformListScrollHandle, WeakEntity};
use gpui_component::input::InputEvent;
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::IndexPath;

use super::data_transfer::Namespace;
use super::schema_compare::read::ReaderSource;
use super::table_stats::stats_sql;
use super::*;
use crate::data_dictionary::{Format, Include, Labels, ObjectKind};
use crate::mongo_sample;
use job::{chosen, Header, MongoWork, SessionMongo, Settings, SqlWork, Work};
use run::RunRequest;
#[cfg(test)]
pub(in crate::app) use run::{DictionaryRunView, RunSnapshot};
pub(in crate::app) use run::RunViews;

/// How the dialog gets the names of the objects.
enum Listing {
    /// The tree already has them.
    Known,
    Sql(Result<ReaderSource, String>),
    Mongo(Result<Box<dyn MongoSource>, String>),
}

pub(in crate::app) use job::MongoSource;
#[cfg(test)]
pub(in crate::app) type InjectedMongo = dyn Fn() -> Box<dyn MongoSource> + Send + Sync;

#[cfg(test)]
thread_local! {
    static LAST_DIALOG: std::cell::RefCell<Option<WeakEntity<DataDictionaryDialog>>> = const { std::cell::RefCell::new(None) };
}

/// The dialog opened last (tests read its model and drive it).
#[cfg(test)]
pub(in crate::app) fn last_dialog() -> Option<Entity<DataDictionaryDialog>> {
    LAST_DIALOG.with(|last| last.borrow().as_ref().and_then(WeakEntity::upgrade))
}

/// What a dictionary is of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) enum Scope {
    Sql(Namespace),
    /// A MongoDB database: its row in the tree, whose loaded children are the collections.
    Mongo { id: NavigatorNodeId, connection: String, database: String },
}

impl Scope {
    fn connection(&self) -> &str {
        match self {
            Self::Sql(namespace) => &namespace.connection,
            Self::Mongo { connection, .. } => connection,
        }
    }

    fn label(&self) -> String {
        match self {
            Self::Sql(namespace) => namespace.label().to_string(),
            Self::Mongo { database, .. } => database.clone(),
        }
    }
}

const ROW_HEIGHT: f32 = 24.0;

enum Objects {
    Loading,
    Failed(String),
    Ready { names: Vec<SharedString>, kinds: Vec<ObjectKind>, checked: Vec<bool> },
}

fn present(percent: u8) -> String {
    t!("data_dictionary.present", percent = percent).into_owned()
}

fn sampled(count: usize) -> String {
    t!("data_dictionary.sampled", count = count).into_owned()
}

/// The words of the file, in the language of the app now.
fn labels(scope_word: String) -> Labels {
    let word = |text: std::borrow::Cow<'_, str>| text.into_owned();
    Labels {
        lang: crate::i18n::code().to_owned(),
        title: word(t!("data_dictionary.h_title")),
        connection: word(t!("data_dictionary.h_connection")),
        scope: scope_word,
        generated: word(t!("data_dictionary.h_generated")),
        contents: word(t!("data_dictionary.h_contents")),
        empty: word(t!("data_dictionary.empty")),
        table: word(t!("data_dictionary.h_table")),
        view: word(t!("data_dictionary.h_view")),
        materialized_view: word(t!("data_dictionary.h_materialized_view")),
        collection: word(t!("data_dictionary.h_collection")),
        rows: word(t!("data_dictionary.h_rows")),
        columns: word(t!("data_dictionary.h_columns")),
        number: word(t!("data_dictionary.h_number")),
        name: word(t!("data_dictionary.h_name")),
        data_type: word(t!("data_dictionary.h_type")),
        nullable: word(t!("data_dictionary.h_nullable")),
        default: word(t!("data_dictionary.h_default")),
        primary_key: word(t!("data_dictionary.h_pk")),
        comment: word(t!("data_dictionary.h_comment")),
        keys: word(t!("data_dictionary.h_keys")),
        foreign_keys: word(t!("data_dictionary.h_fks")),
        indexes: word(t!("data_dictionary.h_indexes")),
        unique: word(t!("data_dictionary.h_unique")),
        method: word(t!("data_dictionary.h_method")),
        on_delete: word(t!("data_dictionary.h_on_delete")),
        on_update: word(t!("data_dictionary.h_on_update")),
        definition: word(t!("data_dictionary.h_definition")),
        validator: word(t!("data_dictionary.h_validator")),
        error: word(t!("data_dictionary.h_error")),
        yes: word(t!("data_dictionary.h_yes")),
        no: word(t!("data_dictionary.h_no")),
        key_primary: word(t!("data_dictionary.h_key_primary")),
        key_unique: word(t!("data_dictionary.h_key_unique")),
    }
}

/// A file name from a scope's label.
fn file_stem(label: &str) -> String {
    let stem: String = label.chars().map(|ch| if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') { ch } else { '_' }).collect();
    format!("{}-data-dictionary", stem.trim_matches('.'))
}

impl AppRoot {
    fn data_dictionary_connected(&self, connection: &str) -> bool {
        self.scenario_ui.service.is_some() || self.driver_runtime.sessions.contains_key(connection)
    }

    /// What a navigator row can be a dictionary of: a schema, a database (of an engine with schemas: its default one), a MongoDB database.
    pub(in crate::app) fn data_dictionary_scope_of(&self, id: &NavigatorNodeId) -> Option<Scope> {
        if let Some(namespace) = self.sql_describe_namespace_of(id) {
            return Some(Scope::Sql(namespace));
        }
        // A connection with one database to speak of (the one it connects to): its default schema.
        if let NavigatorNodeId::Connection { connection } = id {
            let database = self.connection_database(connection).filter(|database| !database.is_empty()).or_else(|| {
                // An engine whose address names none (a file): the only database the tree lists.
                let mut databases = self.navigator.openable_databases(connection);
                let only = databases.next()?;
                databases.next().is_none().then(|| only.to_owned())
            })?;
            return self
                .sql_describe_supported(connection)
                .then(|| Scope::Sql(Namespace { connection: connection.clone(), database: database.clone(), schema: self.default_schema_of_database(connection, &database) }));
        }
        if let NavigatorNodeId::Database { connection, database } = id {
            return self
                .sql_describe_supported(connection)
                .then(|| Scope::Sql(Namespace { connection: connection.clone(), database: database.clone(), schema: self.default_schema_of_database(connection, database) }));
        }
        let target = self.mongo_node_target(id).filter(|target| target.collection.is_none())?;
        Some(Scope::Mongo { id: id.clone(), connection: target.connection, database: target.database })
    }

    /// The collections of a MongoDB database the tree has loaded.
    fn mongo_collections_loaded(&self, id: &NavigatorNodeId) -> Option<Vec<String>> {
        let children = self.navigator.loaded_children(id)?;
        let mut names: Vec<String> = children.iter().filter_map(|child| self.mongo_node_target(child)).filter_map(|target| target.collection).collect();
        names.sort_by_key(|name| (name.to_lowercase(), name.clone()));
        Some(names)
    }

    /// The command palette's: the schema or database selected in the navigator, else the one of the active tab.
    pub(in crate::app) fn open_data_dictionary_from_context(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let from_tree = self.navigator.selected().and_then(|id| self.data_dictionary_scope_of(id));
        let from_tab = || {
            let tab = self.workspace.active_tab().filter(|tab| !tab.connection_id.is_empty() && !tab.database.is_empty())?;
            let schema = tab.schema.clone().unwrap_or_else(|| self.default_schema_of_database(&tab.connection_id, &tab.database));
            let namespace = Namespace { connection: tab.connection_id.clone(), database: tab.database.clone(), schema };
            self.sql_describe_supported(&namespace.connection).then_some(Scope::Sql(namespace))
        };
        match from_tree.or_else(from_tab) {
            Some(scope) => self.open_data_dictionary(scope, window, cx),
            None => {
                self.sidebar.notice = Some(t!("data_dictionary.pick_schema").into_owned());
                cx.notify();
            }
        }
    }

    /// "Export Data Dictionary…": the dialog for `scope`, its objects being read.
    pub(in crate::app) fn open_data_dictionary(&mut self, scope: Scope, window: &mut Window, cx: &mut Context<Self>) {
        if !self.data_dictionary_connected(scope.connection()) {
            self.sidebar.notice = Some(t!("data_dictionary.open_first").into_owned());
            return cx.notify();
        }
        let Some(saved) = self.saved_connections.iter().find(|saved| saved.matches_id(scope.connection())) else { return };
        let (connection_name, kind) = (saved.name.clone(), saved.kind);
        // The names: the tree's own when it has loaded them, else the session's (the call that expands the database in the tree).
        let (known, listing) = match &scope {
            Scope::Mongo { id, database, connection } => match self.mongo_collections_loaded(id) {
                Some(names) => (Some(names), Listing::Known),
                None => {
                    let request = self.navigator.provider_load_request(id, None).map(|request| super::navigator_ui::navigator_request_from_load(&request));
                    (None, Listing::Mongo(self.data_dictionary_mongo_source(connection, database, request)))
                }
            },
            Scope::Sql(namespace) => {
                if !self.sql_describe_supported(&namespace.connection) {
                    self.sidebar.notice = Some(t!("data_dictionary.not_supported").into_owned());
                    return cx.notify();
                }
                (None, Listing::Sql(self.schema_compare_reader(namespace)))
            }
        };
        let root = cx.entity().downgrade();
        let view = cx.new(|cx| DataDictionaryDialog::new(root, scope, connection_name, kind, known, window, cx));
        #[cfg(test)]
        LAST_DIALOG.with(|last| *last.borrow_mut() = Some(view.downgrade()));
        let (content, title) = (view.clone(), t!("data_dictionary.title", name = view.read(cx).label()).into_owned());
        window.open_dialog(cx, move |dialog, _, _| dialog.title(title.clone()).w(px(600.0)).child(content.clone()));
        view.update(cx, |view, cx| view.load(listing, cx));
    }

    /// A MongoDB session for the read of one database (`list_request`: how the tree lists its collections).
    pub(in crate::app) fn data_dictionary_mongo_source(&self, connection: &str, database: &str, list_request: Option<engine_driver_api::NavigatorRequest>) -> Result<Box<dyn MongoSource>, String> {
        #[cfg(test)]
        if let Some(make) = &self.data_dictionary_mongo_injected {
            return Ok(make());
        }
        let session = self.driver_runtime.sessions.get(connection).cloned().ok_or_else(|| t!("data_dictionary.open_first").into_owned())?;
        Ok(Box::new(SessionMongo::new(session, database.to_owned(), list_request)))
    }

    /// The work an export does, resolved on the UI thread (the sessions open on the worker).
    fn data_dictionary_work(&self, scope: &Scope, names: &[(String, ObjectKind)], listed: usize, collections: &[String], size: u32) -> Result<Work, String> {
        match scope {
            Scope::Sql(namespace) => {
                let reader = self.schema_compare_reader(namespace)?;
                let kind = self.saved_connections.iter().find(|saved| saved.matches_id(&namespace.connection)).map(|saved| saved.kind).ok_or("This connection no longer exists.")?;
                let stats = stats_sql(kind, &namespace.database, &namespace.schema)
                    .and_then(|sql| self.table_stats_source(&namespace.connection, (kind == ConnectionKind::Postgres).then(|| namespace.database.clone())).ok().map(|source| (source, sql)));
                Ok(Work::Sql(Box::new(SqlWork { reader, namespace: namespace.clone(), kind, names: names.to_vec(), listed, stats })))
            }
            Scope::Mongo { connection, database, .. } => Ok(Work::Mongo(MongoWork { source: self.data_dictionary_mongo_source(connection, database, None)?, collections: collections.to_vec(), size })),
        }
    }
}

pub(in crate::app) struct DataDictionaryDialog {
    root: WeakEntity<AppRoot>,
    scope: Scope,
    connection_name: String,
    kind: ConnectionKind,
    objects: Objects,
    /// The positions in `objects` the filter lets through.
    shown: Vec<usize>,
    filter: Entity<InputState>,
    scroll: UniformListScrollHandle,
    format: Format,
    format_select: Entity<SelectState<Vec<SharedString>>>,
    include: Include,
    sample: Entity<InputState>,
    /// Why the export could not start (the dialog stays).
    error: Option<String>,
    tasks: Vec<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

/// What a test reads of the dialog.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq)]
pub(in crate::app) struct Snapshot {
    pub(in crate::app) loading: bool,
    pub(in crate::app) names: Vec<(String, bool)>,
    pub(in crate::app) shown: usize,
    pub(in crate::app) error: Option<String>,
    pub(in crate::app) format: &'static str,
    pub(in crate::app) include: (bool, bool, bool, bool),
}

impl DataDictionaryDialog {
    fn new(root: WeakEntity<AppRoot>, scope: Scope, connection_name: String, kind: ConnectionKind, known: Option<Vec<String>>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder(if matches!(scope, Scope::Mongo { .. }) { t!("data_dictionary.filter_collections").into_owned() } else { t!("data_dictionary.filter").into_owned() }));
        let sample = cx.new(|cx| InputState::new(window, cx).default_value(mongo_sample::DEFAULT_SIZE.to_string()));
        let formats: Vec<SharedString> = vec!["Markdown".into(), "HTML".into()];
        let format_select = cx.new(|cx| SelectState::new(formats, Some(IndexPath::default().row(0)), window, cx));
        let subscriptions = vec![
            cx.subscribe(&filter, |this: &mut Self, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.apply_filter(cx);
                }
            }),
            cx.subscribe(&format_select, |this: &mut Self, select, event: &SelectEvent<Vec<SharedString>>, cx| {
                if matches!(event, SelectEvent::Confirm(Some(_))) {
                    this.format = if select.read(cx).selected_index(cx).is_some_and(|index| index.row == 1) { Format::Html } else { Format::Markdown };
                    cx.notify();
                }
            }),
        ];
        let objects = match known {
            Some(names) => Objects::Ready { kinds: vec![ObjectKind::Collection; names.len()], checked: vec![true; names.len()], names: names.into_iter().map(SharedString::from).collect() },
            None => Objects::Loading,
        };
        let mut this = Self {
            root,
            scope,
            connection_name,
            kind,
            objects,
            shown: Vec::new(),
            filter,
            scroll: UniformListScrollHandle::new(),
            format: Format::Markdown,
            format_select,
            include: Include::default(),
            sample,
            error: None,
            tasks: Vec::new(),
            _subscriptions: subscriptions,
        };
        this.apply_filter(cx);
        this
    }

    fn label(&self) -> String {
        self.scope.label()
    }

    /// Reads the names of the objects (unless the tree had them): the tables, views and materialized views of a SQL scope, the
    /// collections of a MongoDB database.
    fn load(&mut self, listing: Listing, cx: &mut Context<Self>) {
        let (namespace, kind) = match &self.scope {
            Scope::Sql(namespace) => (Some(namespace.clone()), self.kind),
            Scope::Mongo { .. } => (None, self.kind),
        };
        let work = match listing {
            Listing::Known => return,
            Listing::Sql(Err(message)) | Listing::Mongo(Err(message)) => {
                self.objects = Objects::Failed(message);
                return cx.notify();
            }
            Listing::Sql(Ok(source)) => {
                let Some(namespace) = namespace else { return };
                cx.background_executor().spawn(async move {
                    smol::unblock(move || -> Result<Vec<(String, ObjectKind)>, String> {
                        let mut reader = source.open(&namespace, kind)?;
                        reader.list_all()
                    })
                    .await
                })
            }
            Listing::Mongo(Ok(mut source)) => cx.background_executor().spawn(async move {
                smol::unblock(move || source.collections().map(|names| names.into_iter().map(|name| (name, ObjectKind::Collection)).collect())).await
            }),
        };
        self.tasks.push(cx.spawn(async move |this, cx| {
            let result = work.await.map(|mut listed| {
                listed.sort_by_key(|(name, _)| (name.to_lowercase(), name.clone()));
                listed
            });
            let _ = this.update(cx, |this, cx| {
                this.objects = match result {
                    Ok(listed) => Objects::Ready {
                        checked: vec![true; listed.len()],
                        kinds: listed.iter().map(|(_, kind)| *kind).collect(),
                        names: listed.into_iter().map(|(name, _)| SharedString::from(name)).collect(),
                    },
                    Err(message) => Objects::Failed(message),
                };
                this.apply_filter(cx);
            });
        }));
    }

    fn apply_filter(&mut self, cx: &mut Context<Self>) {
        let query = self.filter.read(cx).value().trim().to_lowercase();
        self.shown = match &self.objects {
            Objects::Ready { names, .. } => names.iter().enumerate().filter(|(_, name)| query.is_empty() || name.to_lowercase().contains(&query)).map(|(at, _)| at).collect(),
            _ => Vec::new(),
        };
        cx.notify();
    }

    fn set_object(&mut self, at: usize, on: bool, cx: &mut Context<Self>) {
        if let Objects::Ready { checked, .. } = &mut self.objects {
            if let Some(flag) = checked.get_mut(at) {
                *flag = on;
            }
        }
        cx.notify();
    }

    /// Select all / none: the objects the filter shows.
    fn set_all(&mut self, on: bool, cx: &mut Context<Self>) {
        if let Objects::Ready { checked, .. } = &mut self.objects {
            for at in &self.shown {
                checked[*at] = on;
            }
        }
        cx.notify();
    }

    fn checked_count(&self) -> usize {
        match &self.objects {
            Objects::Ready { checked, .. } => checked.iter().filter(|on| **on).count(),
            _ => 0,
        }
    }

    fn is_mongo(&self) -> bool {
        matches!(self.scope, Scope::Mongo { .. })
    }

    // ---- exporting -------------------------------------------------------------------------------------------

    /// Export…: asks where to save, then starts the run in its own tab and closes the dialog.
    fn export(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.checked_count() == 0 {
            return;
        }
        self.error = None;
        if self.is_mongo() && self.sample_size(cx).is_none() {
            self.error = Some(t!("data_dictionary.bad_sample", max = mongo_sample::MAX_SIZE).into_owned());
            return cx.notify();
        }
        let name = format!("{}.{}", file_stem(&self.label()), self.format.extension());
        let prompt = crate::platform::prompt_for_new_path(cx, &crate::platform::save_dialog_dir(), &name);
        let extension = self.format.extension();
        self.tasks.push(cx.spawn_in(window, async move |this, cx| {
            let path = match prompt.await {
                Ok(Ok(Some(path))) => path,
                _ => return,
            };
            let path = if path.extension().is_none() { path.with_extension(extension) } else { path };
            let _ = this.update_in(cx, |this, window, cx| this.start(path, window, cx));
        }));
    }

    /// The sample size typed, in `1..=MAX_SIZE` (`None`: not a number, or beyond it).
    fn sample_size(&self, cx: &gpui::App) -> Option<u32> {
        self.sample.read(cx).value().trim().parse::<u32>().ok().filter(|size| (1..=mongo_sample::MAX_SIZE).contains(size))
    }

    pub(in crate::app) fn start(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let Objects::Ready { names, kinds, checked } = &self.objects else { return };
        let listed = names.len();
        let all: Vec<(String, ObjectKind)> = names.iter().map(|name| name.to_string()).zip(kinds.iter().copied()).collect();
        let picked = chosen(&all, checked);
        let collections: Vec<String> = picked.iter().map(|(name, _)| name.clone()).collect();
        let size = self.sample_size(cx).unwrap_or(mongo_sample::DEFAULT_SIZE);
        let work = self.root.read_with(cx, |root, _| root.data_dictionary_work(&self.scope, &picked, listed, &collections, size)).unwrap_or_else(|_| Err("The window is closing.".to_owned()));
        let work = match work {
            Ok(work) => work,
            Err(message) => {
                self.error = Some(message);
                return cx.notify();
            }
        };
        let scope_word = if matches!(&self.scope, Scope::Sql(namespace) if !namespace.schema.is_empty() && namespace.schema != namespace.database) { t!("data_dictionary.h_schema") } else { t!("data_dictionary.h_database") };
        let header = Header {
            connection: self.connection_name.clone(),
            scope: self.label(),
            generated: chrono::Local::now().format("%Y-%m-%d %H:%M").to_string(),
            tool: format!("tablex {}", env!("CARGO_PKG_VERSION")),
            labels: labels(scope_word.into_owned()),
            present,
            sampled,
        };
        let settings = Settings { include: self.include, format: self.format, path, header };
        let (database, schema) = match &self.scope {
            Scope::Sql(namespace) => (namespace.database.clone(), Some(namespace.schema.clone())),
            Scope::Mongo { database, .. } => (database.clone(), None),
        };
        let request = RunRequest { connection_id: self.scope.connection().to_owned(), database, schema, label: self.label(), total: collections.len(), work, settings };
        let started = self.root.update(cx, |root, cx| root.start_data_dictionary_run(request, cx));
        match started {
            // The run is in its tab now: the dialog has nothing left to do.
            Ok(_) => window.close_dialog(cx),
            Err(_) => {
                self.error = Some("The window is closing.".to_owned());
                cx.notify();
            }
        }
    }

    #[cfg(test)]
    pub(in crate::app) fn snapshot(&self, _cx: &gpui::App) -> Snapshot {
        let (loading, names) = match &self.objects {
            Objects::Ready { names, checked, .. } => (false, names.iter().zip(checked).map(|(name, on)| (name.to_string(), *on)).collect()),
            Objects::Loading => (true, Vec::new()),
            Objects::Failed(_) => (false, Vec::new()),
        };
        Snapshot {
            loading,
            names,
            shown: self.shown.len(),
            error: self.error.clone().or_else(|| if let Objects::Failed(message) = &self.objects { Some(message.clone()) } else { None }),
            format: if self.format == Format::Html { "HTML" } else { "Markdown" },
            include: (self.include.indexes, self.include.foreign_keys, self.include.definitions, self.include.row_estimates),
        }
    }
}

fn muted(text: impl Into<SharedString>) -> gpui::Div {
    div().text_size(px(11.5)).text_color(theme::text_muted()).child(text.into())
}

impl Render for DataDictionaryDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div().flex().flex_col().child(self.render_choosing(cx))
    }
}

impl DataDictionaryDialog {
    fn render_choosing(&mut self, cx: &mut Context<Self>) -> gpui::Div {
        let (count, on) = match &self.objects {
            Objects::Ready { names, .. } => (names.len(), self.checked_count()),
            _ => (0, 0),
        };
        let shown = self.shown.len();
        let list: gpui::AnyElement = match &self.objects {
            Objects::Loading => muted(t!("data_dictionary.loading").into_owned()).debug_selector(|| "dd-loading".into()).p(px(8.0)).into_any_element(),
            Objects::Failed(message) => div().debug_selector(|| "dd-load-failed".into()).p(px(8.0)).text_size(px(11.5)).text_color(theme::danger()).child(t!("data_dictionary.load_failed", error = message.clone()).into_owned()).into_any_element(),
            Objects::Ready { names, .. } if names.is_empty() => muted(t!("data_dictionary.empty").into_owned()).debug_selector(|| "dd-empty".into()).p(px(8.0)).into_any_element(),
            Objects::Ready { .. } => div()
                .debug_selector(|| "dd-list".into())
                .relative()
                .h(px((shown as f32 * ROW_HEIGHT).clamp(ROW_HEIGHT, 240.0)))
                .border_1()
                .border_color(theme::border())
                .rounded(px(4.0))
                .child(
                    uniform_list(
                        "dd-objects",
                        shown,
                        cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                            let Objects::Ready { names, kinds, checked } = &this.objects else { return Vec::new() };
                            range
                                .filter_map(|row| this.shown.get(row).copied())
                                .map(|at| {
                                    let (name, on, kind) = (names[at].clone(), checked[at], kinds[at]);
                                    div()
                                        .h(px(ROW_HEIGHT))
                                        .px(px(8.0))
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(
                                            div()
                                                .id(("dd-item", at))
                                                .debug_selector(move || format!("dd-item-{at}"))
                                                .max_w(px(420.0))
                                                .overflow_hidden()
                                                .text_ellipsis()
                                                .whitespace_nowrap()
                                                .child(Checkbox::new(("dd-box", at)).label(name).checked(on).on_click(cx.listener(move |this, value: &bool, _, cx| this.set_object(at, *value, cx)))),
                                        )
                                        .when(kind != ObjectKind::Table && kind != ObjectKind::Collection, |row| {
                                            row.child(muted(if kind == ObjectKind::View { t!("data_dictionary.h_view").into_owned() } else { t!("data_dictionary.h_materialized_view").into_owned() }))
                                        })
                                })
                                .collect::<Vec<_>>()
                        }),
                    )
                    .track_scroll(&self.scroll)
                    .size_full(),
                )
                .child(Scrollbar::vertical(&self.scroll))
                .into_any_element(),
        };
        let option = |id: &'static str, label: String, value: bool, cx: &mut Context<Self>, set: fn(&mut Include, bool)| {
            div().debug_selector(move || id.into()).child(Checkbox::new(id).label(label).checked(value).on_click(cx.listener(move |this, checked: &bool, _, cx| {
                set(&mut this.include, *checked);
                cx.notify();
            })))
        };
        let include = self.include;
        let mongo = self.is_mongo();
        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(div().debug_selector(|| "dd-filter".into()).w(px(220.0)).child(Input::new(&self.filter).small().cleanable(true)))
                    .child(Button::new("dd-all").debug_selector(|| "dd-all".into()).label(t!("data_dictionary.select_all").into_owned()).compact().ghost().on_click(cx.listener(|this, _, _, cx| this.set_all(true, cx))))
                    .child(Button::new("dd-none").debug_selector(|| "dd-none".into()).label(t!("data_dictionary.select_none").into_owned()).compact().ghost().on_click(cx.listener(|this, _, _, cx| this.set_all(false, cx))))
                    .child(div().debug_selector(|| "dd-count".into()).child(muted(if shown == count { format!("{on} / {count}") } else { format!("{on} / {count} \u{b7} {shown}") }))),
            )
            .child(list)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(muted(t!("data_dictionary.format").into_owned()))
                    .child(div().debug_selector(|| "dd-format".into()).w(px(140.0)).child(Select::new(&self.format_select).small().w_full().menu_max_h(px(120.0)))),
            )
            .child(if mongo {
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(muted(t!("data_dictionary.sample_size").into_owned()))
                    .child(div().debug_selector(|| "dd-sample".into()).w(px(90.0)).child(Input::new(&self.sample).small()))
                    .child(muted(t!("data_dictionary.sample_hint", max = mongo_sample::MAX_SIZE).into_owned()))
                    .child(option("dd-include-indexes", t!("data_dictionary.include_indexes").into_owned(), include.indexes, cx, |include, on| include.indexes = on))
            } else {
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x(px(12.0))
                    .gap_y(px(6.0))
                    .child(muted(t!("data_dictionary.include").into_owned()))
                    .child(option("dd-include-indexes", t!("data_dictionary.include_indexes").into_owned(), include.indexes, cx, |include, on| include.indexes = on))
                    .child(option("dd-include-fks", t!("data_dictionary.include_fks").into_owned(), include.foreign_keys, cx, |include, on| include.foreign_keys = on))
                    .child(option("dd-include-definitions", t!("data_dictionary.include_definitions").into_owned(), include.definitions, cx, |include, on| include.definitions = on))
                    .child(option("dd-include-rows", t!("data_dictionary.include_rows").into_owned(), include.row_estimates, cx, |include, on| include.row_estimates = on))
            })
            .when_some(self.error.clone(), |this, error| this.child(div().debug_selector(|| "dd-error".into()).text_size(px(11.5)).text_color(theme::danger()).child(error)))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap(px(8.0))
                    .child(Button::new("dd-cancel").debug_selector(|| "dd-cancel".into()).label(t!("common.cancel")).compact().ghost().on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(
                        Button::new("dd-export")
                            .debug_selector(|| "dd-export".into())
                            .label(t!("data_dictionary.export"))
                            .compact()
                            .primary()
                            .disabled(on == 0)
                            .on_click(cx.listener(|this, _, window, cx| this.export(window, cx))),
                    ),
            )
    }
}
