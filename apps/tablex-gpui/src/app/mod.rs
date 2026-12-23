use crate::cell_detail::{
    self, CellDetail, CellDetailColumn, CellDetailPlacement, CellDetailRow, CellDetailRowField,
    CellDetailTab,
};
use crate::connection_dashboard::{self, ConnectionTabState};
use crate::connection_dialog::ConnectionDialogInputs;
use crate::connection_form::ConnectionFormState;
use crate::connections::{ConnectionKind, SavedConnection};
use crate::error_log::Area;
#[cfg(test)]
use crate::error_log::Report;
use crate::grid::{CellPosition, GridState};
use crate::grid_arrow::ArrowGridSource;
use crate::grid_bson::BsonGridSource;
use crate::grid_source::GridContentSource;
use crate::mongo_result::PendingMongoMutation;
use crate::navigator::{
    self, KindOfObject, LoadRequest, NavigatorNodeId, NavigatorRow, NavigatorState, ObjectGroup,
};
use crate::query::QueryTaskRegistry;
use crate::sessions::{ConnectionSessions, ConnectionStatus};
use crate::staged_sql::{DeleteRowRequest, InsertRowRequest, MutationValue};
use crate::ui_scenario::{FixtureKind, FixtureOutcome, FixtureService, UiScenario};
use crate::workspace::{QueryMode, QueryModeExt, Tab, TabKind, TabMetadata, WorkspaceState};
use crate::ui::{menu_icon, Lucide};
use crate::{theme, ui};
use engine_driver_api::{Capability, MutationRequest, OperationId, QueryRequest};
use engine_export::{ExportDialect, ExportFormat, TableExporter};
use gpui::prelude::FluentBuilder;
use gpui::{
    div, px, uniform_list, AnyElement, AppContext, Context, Div, FocusHandle, Focusable,
    InteractiveElement, IntoElement, ListHorizontalSizingBehavior, MouseButton, MouseDownEvent,
    ParentElement, Point, Render, ScrollHandle, StatefulInteractiveElement, Styled, Task,
    UniformListScrollHandle, Window,
};
use gpui_component::button::{Button, ButtonVariants, DropdownButton};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Editor, EditorState, Input, InputState, Textarea, TextareaState};
use gpui_component::menu::{ContextMenuExt, DropdownMenu, PopupMenuItem};
use gpui_component::popover::Popover;
use gpui_component::scroll::{ScrollableElement, Scrollbar, ScrollbarMode};
use gpui_component::switch::Switch;
use gpui_component::WindowExt;
use gpui_component::{Disableable, Icon, IconName, Selectable, Sizable, Size};
use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

mod actions;
mod agent_settings_ui;
mod affected_preview;
mod aggregate;
mod app_channel;
mod approval_dialog;
mod assistant;
mod command_palette;
mod completion;
mod connection_menu;
mod connection_menu_view;
mod connection_overview;
mod another_user;
mod connection_policy;
mod connection_ui;
mod data_compare;
mod data_files;
mod data_import;
mod mock_data;
mod ddl_compare;
mod access_notice;
mod accounts;
mod backup;
mod bookmarks;
mod file_changed;
mod file_run;
mod generate_code;
mod data_transfer;
mod driver_manager;
mod drivers;
mod editor_status;
mod error_log_view;
mod explain;
mod explain_db2;
mod explain_firebird;
mod menus;
mod mongo_admin;
mod multi_run;
mod mongo_admin_view;
mod mongo_index_tree;
mod mongo_script;
mod mongo_shell;
mod navigator_status;
mod navigator_tools;
mod navigator_ui;
mod folder_filter;
mod history;
mod tasks;
mod key_home_ui;
mod master_password;
mod object_actions;
mod object_dependencies;
mod panel_drag;
mod window_buttons;
mod panes_ui;
mod params;
mod gridfs;
mod process_list;
mod dashboard;
mod user_dashboard;
mod recovery;
mod redis;
mod nats;
mod redis_pubsub;
mod redis_session;
mod redis_slowlog;
mod remote_search;
mod reset_passwords;
mod schema_compare;
mod find_data;
mod profile;
mod project;
mod query_builder;
mod data_dictionary;
mod results;
mod scenario;
mod schema_columns;
mod script_aggregate;
mod script_highlight;
mod script_run;
mod script_toolbar;
mod session_persist;
mod settings_ai;
mod settings_format;
mod settings_state;
mod settings_view;
mod column_time;
mod time_format_form;
mod shell;
mod shortcuts;
mod sidebar;
mod sidebar_batch;
mod sidebar_batch_ui;
mod sidebar_config;
mod sidebar_import;
mod sidebar_names;
mod sidebar_pins;
mod sidebar_typeahead;
mod sidebar_watch;
mod smart_commit;
#[cfg(feature = "soak")]
pub(crate) mod soak;
mod source_tab;
mod snippets_ui;
mod sql_diagnostics;
mod sql_editor;
mod text_tools;
mod sql_image;
mod structure_edit;
mod stuck;
mod virtual_keys;
mod tab_bar;
mod partitions;
mod pg_extensions;
mod quick_facts;
mod quick_preview;
mod table_stats;
#[cfg(test)]
mod test_data;
mod transaction;
mod transaction_dialogs;
mod tree_clipboard;
mod ssh_profiles;
mod tunnel_ui;
mod updates;
#[cfg(test)]
mod upgrade_compat;
mod vim;
mod vim_caret;
mod welcome;
mod window_failure;
pub(crate) use window_failure::show_native_notice;
mod workspace;

use actions::*;
use completion::{EditorCompletion, Role as CompletionRole, TabCompletion};
use connection_ui::current_time;
#[cfg(test)]
use connection_ui::{connection_dialog_height, connection_dialog_width, runtime_uri_for_form};
use params::AfterParams;
use drivers::{
    cancel_driver_operation, is_stale_driver_page, release_driver_page_async,
    superseded_driver_page, DriverMongoResult, DriverPageGuard, DriverQueryError,
    DriverQueryOperation, ExplainRun, ExplainRunError, PreparedDriverQuery, RunKind, SqlRun,
};
use results::column_picker::{column_picker_footer, columns_button_label, ColumnPicker};
use results::editing::{
    insert_values_from_json, mutation_value_from_cell, mutation_value_from_input, row_json_cell,
    row_value_to_json, InlineEditExit, InlineEditPayload, SqlEditError,
};
#[cfg(test)]
use results::editing::{stage_inline_sql_edit, try_stage_inline_sql_edit};
use results::grid_column_type_color;
#[cfg(test)]
use results::mongo::mongo_duplicate_text;
use results::mongo::{
    build_inline_mongo_update, mongo_columns_button_label, mongo_detail_value, mongo_edit_refusal,
    mongo_document_preview, mongo_filter_dropdown_button,
    mongo_filter_element_id, mongo_filter_mode_label, mongo_filter_type_label,
    mongo_json_display_value, mongo_query_payload,
    mongo_query_signature, mongo_query_signature_from_parts, mongo_tree_value_color,
    rebuild_mongo_pending_overlay,
};
pub(crate) use shell::open_with_scenario;
use workspace::restore_swift_sql_tabs;

/// Incremented on every AppRoot render — sampled by the FPS timer to measure
/// event-driven frame rate. Idle app = no renders = 0 fps.
static FRAME_COUNT: AtomicU64 = AtomicU64::new(0);

/// Frames drawn so far: what a value computed once per frame is keyed on.
pub(in crate::app) fn frame_count() -> u64 {
    FRAME_COUNT.load(Ordering::Relaxed)
}

/// The schema select of the open visible-objects filter dialog: the connection it belongs to, the
/// select and its window.
type VisibleFilterSchemaSelect = (
    String,
    gpui::Entity<gpui_component::select::SelectState<gpui_component::select::SearchableVec<String>>>,
    gpui::AnyWindowHandle,
);

pub struct AppRoot {
    /// Per-tab result view state (see `results::TabView`).
    tab_views: HashMap<u64, results::TabView>,
    /// Cached view of each pane (`panes_ui::PaneView`).
    pane_views: HashMap<crate::panes::PaneId, gpui::Entity<panes_ui::PaneView>>,
    /// Read-only stand-in for a tab without a view; never kept.
    detached_view: results::TabView,
    /// Result page of a tab without a runtime.
    empty_grid: GridState<GridContentSource>,
    grid_prefs: results::GridPrefs,
    /// The window's `Root`, notified for chrome-only changes (see
    /// `results::surface`). Captured on the first render.
    window_root: Option<gpui::WeakEntity<gpui_component::Root>>,
    /// Where each query tab shows its results (see `results::placement`).
    results_placement: results::placement::ResultsPlacement,
    workspace: WorkspaceState,
    query_tasks: workspace::QueryTaskState,
    auto_refresh: workspace::AutoRefreshState,
    columns_filter_inputs: HashMap<u64, gpui::Entity<InputState>>,
    /// The Connection tab's search, order and cached grid / database list, by tab.
    connection_overviews: HashMap<u64, connection_overview::ConnectionOverview>,
    /// ER diagram view entity per table tab (see `results::diagram`).
    diagram_views: HashMap<u64, gpui::Entity<results::diagram::view::DiagramView>>,
    /// Structure edit mode of a table tab's Properties (in memory; see `results::properties_edit`).
    properties_edits: HashMap<u64, gpui::Entity<results::properties_edit::PropertiesEdit>>,
    /// The navigator's object action whose review dialog is (or was last) open: drop, rename,
    /// truncate, new table, new schema / database (see `object_actions`).
    object_action: Option<gpui::Entity<object_actions::ObjectActionHost>>,
    /// The fetched text and read-only editor of each source tab (see `source_tab`).
    source_tabs: HashMap<u64, source_tab::SourceTabState>,
    /// The wizard of each import tab (see `data_import`).
    imports: data_import::ImportViews,
    /// The wizard of each Generate Test Data tab (see `mock_data`).
    mock_datas: mock_data::MockViews,
    /// The run of each Export Data Dictionary tab (see `data_dictionary`).
    data_dictionaries: data_dictionary::RunViews,
    /// The wizard of each SQL file run tab (see `file_run`).
    file_runs: file_run::FileRunViews,
    /// The tab of each Run on Databases (see `multi_run`), the run each one holds (kept from the moment its worker starts), and the
    /// targets chosen for each SQL editor tab.
    multi_runs: multi_run::MultiRunViews,
    multi_run_controls: HashMap<u64, Arc<multi_run::runner::Run>>,
    multi_run_targets: HashMap<u64, Vec<data_transfer::Namespace>>,
    /// Test double: where the sessions of a Run on Databases come from.
    #[cfg(test)]
    multi_run_injected: Option<Arc<multi_run::InjectedOpen>>,
    /// The SQL editor tab a `.sql` file is being dragged over (its drop highlight).
    file_drop_tab: Option<u64>,
    /// The cancel handle of each SQL file run in flight, kept from the moment its worker starts.
    file_run_controls: HashMap<u64, Arc<crate::app::structure_edit::apply::ApplyControl>>,
    /// The wizard of each backup and restore tab (see `backup`).
    backups: backup::BackupViews,
    /// The tab of each connection's Users & Privileges (R7).
    accounts: accounts::AccountsViews,
    /// Test double: where the Users & Privileges tabs read their catalogs from.
    #[cfg(test)]
    accounts_injected: Option<Arc<accounts::InjectedCatalog>>,
    /// The row counts, sizes and comments read for the tables of the tree (see `table_stats`).
    table_stats: sidebar_watch::Watched<table_stats::StatsCache>,
    /// Test double: where the table estimates are read from.
    #[cfg(test)]
    table_stats_injected: Option<Arc<accounts::InjectedCatalog>>,
    /// The partitioned tables of the namespaces read, and the partitions of the folders opened (see `partitions`).
    partitions: partitions::PartitionsState,
    /// The state of each DDL compare tab (see `ddl_compare`).
    compare_tabs: HashMap<u64, ddl_compare::DdlCompareState>,
    /// The values compare of the Value panel of each result tab (see `ddl_compare::values`).
    panel_compares: HashMap<u64, ddl_compare::PanelCompare>,
    /// The value marked for "Compare with Marked" (see `ddl_compare::values`).
    compare_marked: Option<ddl_compare::values::Marked>,
    /// The banner and the running check of each tab bound to a `.sql` file (see `file_changed`).
    file_changes: file_changed::FileChanges,
    /// The schema of each Db2 connection's explain tables, once found (see `explain_db2`).
    db2_explain_tables: HashMap<String, String>,
    /// The tab of each connection's Process List.
    process_lists: process_list::ProcessListViews,
    gridfs_views: gridfs::GridFsViews,
    /// The tab of each connection's Server Dashboard.
    dashboards: dashboard::DashboardViews,
    /// The user dashboards' tabs' views, and the detached tabs the completion of their widget editors reads.
    user_dashboards: user_dashboard::UserDashboardsUi,
    completion_tabs: HashMap<u64, crate::workspace::Tab>,
    /// Test double: where the Server Dashboard tabs get their session and their clock from.
    #[cfg(test)]
    dashboard_injected: Option<Arc<dashboard::Injected>>,
    /// The tabs of each Redis connection's Slowlog and Pub/Sub.
    redis_slowlogs: redis_slowlog::SlowlogViews,
    redis_pubsubs: redis_pubsub::PubSubViews,
    nats_tabs: nats::NatsTabs,
    #[cfg(test)]
    nats_injected: Option<Arc<nats::session::Injected>>,
    /// Test double: where the Redis Slowlog and Pub/Sub tabs get their session from.
    #[cfg(test)]
    redis_session_injected: Option<Arc<redis_session::InjectedRedisSession>>,
    /// The view of each Schema Compare tab, and the options of the last compare (kept for the next one).
    schema_compares: schema_compare::SchemaCompareViews,
    schema_compare_options: crate::sql_ddl::compare::CompareOptions,
    /// The view of each Find Data tab.
    find_datas: find_data::FindDataViews,
    /// The view of each Column Profile tab.
    profiles: profile::ProfileViews,
    /// The view of each Query Builder tab.
    query_builders: query_builder::QueryBuilderViews,
    /// The view of each Data Compare tab, and the options of the last compare (kept for the next one).
    data_compares: data_compare::DataCompareViews,
    data_compare_options: data_compare::RememberedOptions,
    /// Test double: where Data Compare tabs get their pages from.
    #[cfg(test)]
    data_compare_injected: Option<Arc<data_compare::InjectedFeeds>>,
    /// Test double: where Find Data tabs get their sessions from.
    #[cfg(test)]
    find_data_injected: Option<Arc<find_data::InjectedFind>>,
    #[cfg(test)]
    data_dictionary_mongo_injected: Option<Arc<data_dictionary::InjectedMongo>>,
    /// Test double: where Schema Compare tabs read a schema from.
    #[cfg(test)]
    schema_compare_injected: Option<Arc<schema_compare::InjectedReader>>,
    /// Test double: where the Process List tabs get their session from.
    #[cfg(test)]
    process_list_injected: Option<Arc<process_list::InjectedSession>>,
    /// Test double: the bucket every GridFS tab opens.
    #[cfg(test)]
    gridfs_injected: Option<Arc<gridfs::InjectedGridFs>>,
    /// Test probe: how often a Process List tab had to read its gate again.
    #[cfg(test)]
    process_list_gate_reads: std::cell::Cell<usize>,
    /// The cancel token of each backup or restore in flight, kept from the moment its worker starts.
    backup_controls: HashMap<u64, Arc<crate::backup::process::CancelToken>>,
    /// How many worker threads of backups and restores are alive (a quit waits for them to have cleaned up).
    backup_workers: Arc<std::sync::atomic::AtomicUsize>,
    /// The private directories of the runs that are alive (removed all at once when the application quits).
    backup_dirs: crate::backup::secrets::PrivateDirs,
    /// The wizards of the data-transfer tabs (R4b).
    transfers: data_transfer::TransferViews,
    /// The review of the tables a transfer creates, until it is answered.
    transfer_create: std::collections::HashMap<u64, data_transfer::TransferCreate>,
    /// The review of the table an import creates, until it is answered.
    import_create: Option<data_import::ImportCreate>,
    navigator: sidebar_watch::Watched<NavigatorState>,
    sessions: ConnectionSessions,
    connection_ui: connection_ui::ConnectionUiState,
    filter_enumeration: connection_menu::FilterEnumerationState,
    saved_sql_ui: connection_menu::SavedSqlUiState,
    history_popup: Option<(
        String,
        u64,
        gpui::WeakEntity<gpui_component::menu::PopupMenu>,
        gpui::AnyWindowHandle,
    )>,
    /// Where imported connections and their passwords are saved; in memory in
    /// a UI scenario.
    import_store: Arc<dyn crate::connection_import::store::ConnectionImportStore>,
    /// The open import selection dialog, if any.
    import_selection: Option<gpui::Entity<sidebar_import::ImportSelection>>,
    visible_filter_dialog: Option<(
        String,
        gpui::Entity<connection_menu_view::VisibleFilterDialogState>,
    )>,
    visible_filter_schema_select: Option<VisibleFilterSchemaSelect>,
    navigator_ui: sidebar_watch::Watched<navigator_ui::NavigatorUiState>,
    /// The left pane's cached view (renders through [`AppRoot::render_navigator`]).
    sidebar_view: gpui::Entity<navigator_ui::SidebarView>,
    /// Moves with every `&mut` borrow of the state the left pane draws (see `sidebar_watch`).
    sidebar_epoch: sidebar_watch::SidebarEpoch,
    /// The epoch and `sessions.revision()` as of the last time the left pane was notified (see
    /// [`AppRoot::notify_sidebar`]).
    sidebar_seen: (u64, u64),
    /// The same, as of the last time the pane rendered (see [`AppRoot::sidebar_behind`]): a notification sent
    /// while a window draws is dropped by GPUI, so "notified" does not mean "drawn".
    sidebar_drawn: (u64, u64),
    sidebar: sidebar_watch::Watched<sidebar::SidebarState>,
    /// The pane's search field, built by the pane's first render. Not `Watched`: that render must not mark the
    /// pane as changed since it drew, and the field is a GPUI entity whose changes reach the pane through GPUI.
    search_field: Option<gpui::Entity<InputState>>,
    saved_connections: sidebar_watch::Watched<Vec<SavedConnection>>,
    /// The open team projects: folders of connection files and saved queries kept in Git (see `project`).
    projects: project::ProjectUi,
    /// The data files opened as tables this run (see `data_files`).
    data_files: data_files::DataFiles,
    /// What the Welcome tab lists as recent.
    welcome: welcome::WelcomeState,
    /// Connection type and setting overrides of the saved connections.
    connection_policy: sidebar_watch::Watched<connection_policy::ConnectionPolicy>,
    query_editors: workspace::WorkspaceEditors,
    /// Foreign keys of the tables the SQL completion asked about (join suggestions).
    completion_foreign_keys: completion::ForeignKeyCache,
    /// One `describe_object` answer per table for its navigator folders.
    table_folder_describes: navigator_ui::FolderDescribes,
    /// The virtual keys the user declared (stored in the app database, never sent to a server).
    virtual_keys: crate::virtual_keys::Registry,
    /// The columns of whole schemas, from one catalog request each (Columns folders, completion).
    schema_columns: schema_columns::SchemaColumnsCache,
    /// The card of a table's structure that Space shows, and the descriptions it read (see `quick_preview`).
    quick_preview: quick_preview::QuickPreviewState,
    /// The dependencies read for the open dialogs, kept until the tree refreshes (see `object_dependencies`).
    object_dependencies: object_dependencies::DependenciesState,
    completion_loads: completion::CompletionLoads,
    format_ui: sql_editor::FormatUi,
    /// The user's snippets and the snippet sources, offered by the completion.
    snippets: snippets_ui::SnippetsUi,
    mongo_ui: results::mongo::MongoUiState,
    aggregate_ui: aggregate::AggregateUi,
    script_toolbar: script_toolbar::ScriptToolbarUi,
    /// MongoDB shell scripts: the engine, scripts waiting for the plugin, runs in flight.
    mongo_shell: mongo_shell::ShellUi,
    /// Saved-aggregates store (opened on first use) and the per-database
    /// lists the sidebar group is built from.
    aggregate_store: aggregate::saved::StoreSlot,
    /// An implicit store failure is reported once, not on every sidebar load.
    aggregate_store_error_shown: bool,
    saved_aggregates: HashMap<(String, String), Vec<engine_storage::aggregate::SavedAggregate>>,
    sql_table_ui: results::sql_table::SqlTableUiState,
    /// Redis key tabs: string editors and the TTL countdown.
    redis_ui: redis::RedisUi,
    /// Table ER diagram data per tab (fetch schedule + cache).
    diagram: results::diagram::data::DiagramState,
    /// Where diagram entity positions are saved; `None` in scenarios and
    /// unit tests (they inject a temp dir when they test persistence).
    diagram_layouts: Option<Arc<results::diagram::store::LayoutStore>>,
    /// Runs recorded in the query history (tests only: the real store is the
    /// user's file).
    #[cfg(test)]
    recorded_history: Vec<workspace::RecordedHistory>,
    /// Live driver-backed sessions keyed by saved-connection UUID.
    driver_runtime: drivers::DriverRuntime,
    /// Wake detection, automatic reconnect-and-retry of reads, idle liveness checks.
    recovery: recovery::Recovery,
    /// Manual commit mode of SQL tabs: the open transactions and their Commit / Rollback.
    transactions: transaction::TransactionUi,
    /// SSH tunnels of the live connections, the secrets they were opened with and the dialogs
    /// that ask for host-key trust, passwords and one-time codes.
    tunnel_ui: sidebar_watch::Watched<tunnel_ui::TunnelUi>,
    /// Loaded driver handles keyed by driver id ("mongodb"), shared across
    /// sessions that use the same driver kind.
    driver_ui: drivers::DriverManagerUi,
    scenario_ui: scenario::ScenarioUiState,
    /// Frames-per-second sampled every 500ms; displayed in the bottom bar.
    shell: shell::ShellState,
    /// Error Log model, persistence queue and pane state.
    error_log: error_log_view::ErrorLogUi,
    history: history::HistoryUi,
    /// Saved tasks, their runs and the scheduler (see `tasks`).
    tasks: tasks::TasksUi,
    /// Command palette (Cmd+K / Cmd+P): list entity, recents, catalog cache.
    palette: command_palette::PaletteState,
    /// The applied settings: a cheap snapshot, replaced whole by
    /// `apply_settings` (see `settings`).
    settings: sidebar_watch::Watched<Arc<crate::settings::Settings>>,
    /// Values the grid renderer reads, derived from `settings`.
    grid_display: settings_state::GridDisplay,
    /// The saved column time formats of the connections used so far (loaded on first use).
    column_times: HashMap<String, column_time::ColumnTimeDoc>,
    settings_ui: settings_state::SettingsUi,
    /// The AI assistant: tool layer, API key, models, the chat (see `assistant`).
    assistant: assistant::AssistantUi,
    /// The update check and its notice (see `updates`).
    update_ui: updates::UpdateUi,
    /// The local socket `tablex-mcp` shows things through (see `app_channel`).
    app_channel: app_channel::ChannelUi,
    /// The questions of MCP clients that cannot ask through MCP, put to the user in a dialog
    /// (see `approval_dialog`).
    approvals: approval_dialog::ApprovalQueue,
}

struct ColumnResizeGhost;

impl Render for ColumnResizeGhost {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

impl AppRoot {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self::new_with_scenario(None, cx)
    }

    pub fn new_for_scenario(scenario: UiScenario, cx: &mut Context<Self>) -> Self {
        Self::new_with_scenario(Some(scenario), cx)
    }

    /// A fixture-scenario app for tests: never the user's connections or files.
    #[cfg(test)]
    pub fn new_for_test(cx: &mut Context<Self>) -> Self {
        let scenario = UiScenario::from_args([
            "tablex-gpui",
            "--ui-scenario",
            "new-connection",
            "--ui-fixture",
            "sample",
        ])
        .ok()
        .flatten()
        .expect("the new-connection sample scenario parses");
        Self::new_for_scenario(scenario, cx)
    }

    /// A real-mode app for tests that need the real flows (driver sessions, the connection
    /// store), over a temporary data dir.
    #[cfg(test)]
    pub fn new_isolated(cx: &mut Context<Self>) -> Self {
        test_data::opt_in_real_mode();
        let mut app = Self::new_with_scenario(None, cx);
        // What it writes to the sidebar preferences (the assistant dock's layout is written when the app
        // quits) goes to a file of its own: the one of the data dir is the start state of every other app.
        if app.sidebar.path.is_some() {
            app.sidebar.path = Some(test_data::private_file("sidebar-preferences.json"));
        }
        app
    }

    fn new_with_scenario(scenario: Option<UiScenario>, cx: &mut Context<Self>) -> Self {
        #[cfg(test)]
        if scenario.is_none() {
            test_data::assert_real_mode_isolated();
        } else {
            test_data::isolate();
        }
        let scenario_enabled = scenario.is_some();
        let scenario_root = scenario_enabled.then(|| {
            sidebar::scenario_prefs_path()
                .and_then(|path| path.parent().map(std::path::Path::to_path_buf))
                .filter(|root| {
                    std::fs::canonicalize(root)
                        .ok()
                        .zip(std::fs::canonicalize(std::env::temp_dir()).ok())
                        .is_some_and(|(root, temp)| root != temp)
                })
                .unwrap_or_else(|| {
                    // A test's lives in the test data dir, which goes when the test process exits.
                    #[cfg(test)]
                    let root = test_data::private_file("scenario-sql");
                    #[cfg(not(test))]
                    let root = std::env::temp_dir().join(format!("tablex-scenario-sql-{}", uuid::Uuid::new_v4()));
                    root
                })
        });
        let ui_scenario = scenario.clone().map(FixtureService::new);
        // What was open when tablex quit (never in a scenario or a test that does not ask: it would read the user's file).
        let project_ui = if scenario_enabled || cfg!(test) {
            project::ProjectUi::default()
        } else {
            project::ProjectUi::load(crate::platform::app_data_dir().map(|dir| dir.join(project::STATE_FILE)))
        };
        let mut connection_load_error: Option<String> = None;
        let (saved_connections, connection_policy, welcome) = if let Some(service) = ui_scenario.as_ref() {
            (
                service.saved_connections().to_vec(),
                connection_policy::ConnectionPolicy::default(),
                welcome::WelcomeState::default(),
            )
        } else {
            // "Don't save passwords" makes every connection ask: known before the records are read.
            key_home_ui::apply_saved_choice();
            #[cfg_attr(test, allow(unused_mut))]
            let mut records = crate::connections::try_load_saved_records().unwrap_or_else(|error| {
                connection_load_error = Some(format!("Could not read the saved connections: {error}"));
                Vec::new()
            });
            // The Files connection of the last run lost its views with it. Tests share one store
            // between apps that run side by side: they never remove another's.
            #[cfg(not(test))]
            data_files::forget_stale_record(&mut records);
            // The connections of the projects that were open: rows of the list that are never stored.
            records.extend(project_ui.records());
            let mut saved: Vec<SavedConnection> = records.iter().map(SavedConnection::from_record).collect();
            project_ui.adjust(&mut saved);
            (
                saved,
                connection_policy::ConnectionPolicy::from_records(&records),
                welcome::WelcomeState::from_records(&records),
            )
        };
        let mut navigator = NavigatorState::new(saved_connections.clone());
        navigator.set_database_scopes(connection_policy.database_scopes(&saved_connections));
        let mut sidebar = sidebar::SidebarState::new(scenario_enabled, &mut navigator, cx);
        // An empty list that is an error says so (it is reported at start, with the other problems).
        let connections_unreadable = connection_load_error.is_some();
        if let Some(error) = connection_load_error {
            sidebar.error.get_or_insert(error);
        }
        let settings_path =
            settings_state::resolve_settings_path(scenario_enabled, sidebar.path.as_deref());
        // A scenario keeps its snippets beside its settings, in the folder it is isolated to.
        let snippets_path = settings_path.as_deref().and_then(std::path::Path::parent).map(|dir| dir.join("snippets.json"));
        let workspace = WorkspaceState::default();
        // A 0.1.0 store is moved into the app folder here, before anything opens the store.
        let driver_data_dir = if scenario_enabled {
            // A scenario installs no driver: the store only has to be somewhere that is not the
            // working directory (it creates a `Drivers` folder in it).
            crate::drivers::DriverDataDir {
                path: std::env::temp_dir().join("tablex-ui-scenario-driver-store-disabled"),
                moved: None,
                warning: None,
            }
        } else {
            // Said once, at start (as `tablex-mcp` does): a relative value is not used.
            if std::env::var_os(crate::drivers::DRIVER_DATA_DIR_ENV).is_some_and(|v| !v.is_empty())
                && crate::drivers::driver_data_dir_override().is_none()
            {
                eprintln!(
                    "tablex: ignoring {}: it is not an absolute path",
                    crate::drivers::DRIVER_DATA_DIR_ENV
                );
            }
            crate::drivers::resolve_driver_data_dir()
        };
        let (driver_store_moved, driver_store_warning) =
            (driver_data_dir.moved, driver_data_dir.warning);
        let driver_store = Arc::new(engine_driver_host::InstalledDriverStore::new(
            driver_data_dir.path,
        ));
        let (mut tunnel_ui, tunnel_prompts) = tunnel_ui::TunnelUi::new(scenario_enabled);
        let connection_ui = connection_ui::ConnectionUiState::default();
        tunnel_ui.attach_agent(
            Arc::clone(&driver_store),
            Arc::clone(&connection_ui.credentials),
            connection_ui.session_passwords.clone(),
        );
        let assistant = assistant::AssistantUi::production(
            tunnel_ui.agent.clone(),
            scenario_enabled || cfg!(test),
        );
        let sidebar_epoch = sidebar_watch::SidebarEpoch::default();
        let mut app = Self {
            tab_views: HashMap::new(),
            pane_views: HashMap::new(),
            detached_view: results::TabView::default(),
            empty_grid: GridState::new(GridContentSource::Arrow(ArrowGridSource::new(Vec::new()))),
            grid_prefs: results::GridPrefs::new(scenario_root.as_deref()),
            window_root: None,
            results_placement: Default::default(),
            workspace,
            query_tasks: workspace::QueryTaskState::default(),
            auto_refresh: workspace::AutoRefreshState::default(),
            columns_filter_inputs: HashMap::new(),
            connection_overviews: HashMap::new(),
            diagram_views: HashMap::new(),
            properties_edits: HashMap::new(),
            object_action: None,
            source_tabs: HashMap::new(),
            imports: HashMap::new(),
            mock_datas: HashMap::new(),
            data_dictionaries: HashMap::new(),
            file_runs: HashMap::new(),
            multi_runs: HashMap::new(),
            multi_run_controls: HashMap::new(),
            multi_run_targets: HashMap::new(),
            #[cfg(test)]
            multi_run_injected: None,
            file_drop_tab: None,
            file_run_controls: HashMap::new(),
            backups: HashMap::new(),
            accounts: HashMap::new(),
            #[cfg(test)]
            accounts_injected: None,
            compare_tabs: HashMap::new(),
            panel_compares: HashMap::new(),
            compare_marked: None,
            file_changes: Default::default(),
            table_stats: sidebar_epoch.watch(Default::default()),
            #[cfg(test)]
            table_stats_injected: None,
            partitions: Default::default(),
            db2_explain_tables: HashMap::new(),
            process_lists: HashMap::new(),
            gridfs_views: HashMap::new(),
            dashboards: HashMap::new(),
            user_dashboards: user_dashboard::UserDashboardsUi::default(),
            completion_tabs: HashMap::new(),
            #[cfg(test)]
            dashboard_injected: None,
            redis_slowlogs: HashMap::new(),
            redis_pubsubs: HashMap::new(),
            nats_tabs: HashMap::new(),
            #[cfg(test)]
            nats_injected: None,
            #[cfg(test)]
            redis_session_injected: None,
            schema_compares: HashMap::new(),
            schema_compare_options: Default::default(),
            find_datas: HashMap::new(),
            profiles: HashMap::new(),
            query_builders: HashMap::new(),
            data_compares: HashMap::new(),
            data_compare_options: Default::default(),
            #[cfg(test)]
            data_compare_injected: None,
            #[cfg(test)]
            find_data_injected: None,
            #[cfg(test)]
            data_dictionary_mongo_injected: None,
            #[cfg(test)]
            schema_compare_injected: None,
            #[cfg(test)]
            process_list_injected: None,
            #[cfg(test)]
            gridfs_injected: None,
            #[cfg(test)]
            process_list_gate_reads: std::cell::Cell::new(0),
            backup_controls: HashMap::new(),
            backup_workers: Default::default(),
            backup_dirs: Default::default(),
            import_create: None,
            transfers: Default::default(),
            transfer_create: Default::default(),
            navigator: sidebar_epoch.watch(navigator),
            sessions: ConnectionSessions::default(),
            connection_ui,
            filter_enumeration: connection_menu::FilterEnumerationState::default(),
            saved_sql_ui: {
                let mut state = connection_menu::SavedSqlUiState::default();
                if let Some(base) = &scenario_root {
                    state.set_source(base.clone(), false);
                } else if let Some(base) = crate::saved_sql::default_projects_base() {
                    state.set_source(base, true);
                }
                state
            },
            history_popup: None,
            import_store: if scenario_enabled || cfg!(test) {
                Arc::new(crate::connection_import::store::MemoryImportStore::default())
            } else {
                Arc::new(crate::connection_import::store::SystemImportStore)
            },
            import_selection: None,
            visible_filter_dialog: None,
            visible_filter_schema_select: None,
            navigator_ui: sidebar_epoch.watch(navigator_ui::NavigatorUiState::default()),
            sidebar_epoch: sidebar_epoch.clone(),
            sidebar_view: {
                let root = cx.weak_entity();
                cx.new(|_| navigator_ui::SidebarView { root })
            },
            sidebar_seen: (0, 0),
            sidebar_drawn: (0, 0),
            sidebar: sidebar_epoch.watch(sidebar),
            search_field: None,
            saved_connections: sidebar_epoch.watch(saved_connections),
            projects: project_ui,
            data_files: Default::default(),
            welcome,
            connection_policy: sidebar_epoch.watch(connection_policy),
            query_editors: workspace::WorkspaceEditors::default(),
            completion_foreign_keys: completion::ForeignKeyCache::default(),
            table_folder_describes: navigator_ui::FolderDescribes::default(),
            virtual_keys: crate::virtual_keys::Registry::default(),
            schema_columns: schema_columns::SchemaColumnsCache::default(),
            quick_preview: Default::default(),
            object_dependencies: Default::default(),
            completion_loads: completion::CompletionLoads::default(),
            format_ui: sql_editor::FormatUi::default(),
            snippets: snippets_ui::SnippetsUi::new(if scenario_enabled {
                snippets_path.clone()
            } else if cfg!(test) {
                None
            } else {
                crate::snippets::default_path()
            }),
            mongo_ui: results::mongo::MongoUiState::default(),
            aggregate_ui: aggregate::AggregateUi::default(),
            script_toolbar: script_toolbar::ScriptToolbarUi::default(),
            mongo_shell: mongo_shell::ShellUi::default(),
            aggregate_store: Arc::new(std::sync::OnceLock::new()),
            aggregate_store_error_shown: false,
            saved_aggregates: HashMap::new(),
            sql_table_ui: results::sql_table::SqlTableUiState::default(),
            redis_ui: redis::RedisUi::default(),
            diagram: Default::default(),
            diagram_layouts: (!scenario_enabled && !cfg!(test))
                .then(results::diagram::store::LayoutStore::default_location)
                .flatten()
                .map(Arc::new),
            #[cfg(test)]
            recorded_history: Vec::new(),
            driver_runtime: drivers::DriverRuntime::default(),
            recovery: recovery::Recovery::default(),
            transactions: transaction::TransactionUi::default(),
            tunnel_ui: sidebar_epoch.watch(tunnel_ui),
            // The installed set is read off the UI thread (`start_driver_startup`).
            driver_ui: drivers::DriverManagerUi::new(driver_store),
            scenario_ui: scenario::ScenarioUiState::new(ui_scenario),
            shell: shell::ShellState::default(),
            error_log: error_log_view::ErrorLogUi::new(cx),
            history: history::HistoryUi::default(),
            tasks: Default::default(),
            palette: Default::default(),
            settings: sidebar_epoch.watch(Arc::new(crate::settings::Settings::default())),
            grid_display: settings_state::GridDisplay::from_settings(
                &crate::settings::Settings::default(),
            ),
            column_times: HashMap::new(),
            settings_ui: settings_state::SettingsUi::new(settings_path, connections_unreadable),
            assistant,
            update_ui: updates::UpdateUi::new(scenario_enabled || cfg!(test)),
            app_channel: Default::default(),
            approvals: Default::default(),
        };
        // Every tab's cached results view is stale after a plain notification
        // of the root unless it was announced as chrome-only.
        cx.observe_self(|this, cx| this.on_root_notified(cx))
            .detach();
        // The SQL colors of Mongo script tabs come from the theme.
        cx.observe_global::<gpui_component::theme::Theme>(|this, cx| this.refresh_all_sql_highlights(cx))
            .detach();
        #[cfg(test)]
        {
            app.tasks.db = Some(test_data::new_tasks_db());
        }
        app.tunnel_ui._quit = Some(tunnel_ui::listen_for_prompts(tunnel_prompts, cx));
        app.driver_runtime._quit = Some(cx.on_app_quit(|this, _| this.disconnect_sessions_for_quit()));
        app.init_assistant(cx);
        #[cfg(not(test))]
        if !scenario_enabled {
            app.start_recovery(cx);
            app.start_app_channel(cx);
            app.start_task_scheduler(cx);
            app.start_named_diagrams_load(cx);
        }
        // Tests and the headless sweep have no diagram store: nothing to read, the list is kept in memory.
        app.diagram.named.loaded |= app.diagram_layouts.is_none();
        #[cfg(feature = "ui-scenarios")]
        if scenario_enabled {
            app.seed_connected_tunnels();
        }
        // Tests build real (non-scenario) apps on a deterministic scheduler
        // and must not touch the user's driver store; they call
        // `start_driver_startup` themselves where it is the subject.
        #[cfg(not(test))]
        app.start_driver_startup(cx);
        #[cfg(test)]
        {
            app.driver_ui.installed_loaded = true;
            // The headless sweep (`TABLEX_CAPTURE_DIR`) runs fixture scenarios under test: their connections'
            // drivers count as installed there, as in the app, so the Welcome page does not offer to install
            // them. Tests of the driver store start it themselves and must not find it started.
            if app.scenario_ui.service.is_some() && std::env::var_os("TABLEX_CAPTURE_DIR").is_some() {
                app.start_driver_startup(cx);
            }
        }
        app.init_error_log(
            crate::error_log::LogStore::resolve(scenario_root.as_deref()),
            cx,
        );
        app.report_startup_problems();
        if let Some(moved) = driver_store_moved {
            app.report_event(
                None,
                crate::error_log::Report::new(
                    crate::error_log::Severity::Info,
                    Area::Driver,
                    moved,
                ),
            );
        }
        if let Some(warning) = driver_store_warning {
            app.report_warning(Area::Driver, None, warning);
        }
        // Sidebar geometry: persisted width when valid, 260px default.
        // Applies to real and scenario constructions alike.
        app.shell.sidebar_width = app.navigator.preferences().resolve_sidebar_width();
        app.assistant.dock.width = app.navigator.preferences().resolve_assistant_width();
        app.assistant.dock.open = app.navigator.preferences().assistant_open;
        app.init_settings(cx);
        // Tests call `start_launch_update_check` themselves, with a fetcher of their own.
        #[cfg(not(test))]
        if !scenario_enabled {
            app.start_launch_update_check(cx);
        }
        if scenario_enabled {
            app.apply_scenario_theme(cx);
            app.apply_scenario_language(cx);
        }
        app.apply_tab_bar_preferences(cx);
        app.watch_vim_keys(cx);
        app.init_workspace_session(scenario_enabled, cx);
        // Tests that need the stored pins call `load_node_pins` themselves, on a database of their own.
        #[cfg(not(test))]
        app.load_node_pins(cx);
        // The same for the virtual keys: a test (or a scenario) keeps them in memory, or gives the registry a database.
        #[cfg(not(test))]
        if !scenario_enabled {
            app.load_virtual_keys(cx);
        }
        if matches!(
            scenario.as_ref().map(|scenario| scenario.kind),
            Some(
                crate::ui_scenario::ScenarioKind::ResultGrid
                    | crate::ui_scenario::ScenarioKind::ResultFooter
                    | crate::ui_scenario::ScenarioKind::MongoGrid
                    | crate::ui_scenario::ScenarioKind::TableDiagram
                    | crate::ui_scenario::ScenarioKind::DatabaseDiagram
                    | crate::ui_scenario::ScenarioKind::TablePropertiesEdit
                    | crate::ui_scenario::ScenarioKind::SplitPanes
                    | crate::ui_scenario::ScenarioKind::SplitPanesDrop
                    | crate::ui_scenario::ScenarioKind::GroupedTabs
                    | crate::ui_scenario::ScenarioKind::GroupedTabsLone
                    | crate::ui_scenario::ScenarioKind::ConnectionOverrides
            )
        ) {
            app.seed_scenario_query();
        }
        match scenario.as_ref().map(|scenario| scenario.kind) {
            Some(crate::ui_scenario::ScenarioKind::DriverManager) => {
                app.seed_driver_manager_scenario(false);
            }
            Some(crate::ui_scenario::ScenarioKind::DriverManagerTools) => {
                app.seed_driver_manager_scenario(false);
                app.seed_driver_tools_fixture(true);
                app.seed_sql_formatter_fixture(driver_manager::FormatterSeed::Available);
                app.driver_ui.selected = None;
                app.driver_ui.model.set_filter(driver_manager::DriverFilter::Tools);
            }
            Some(crate::ui_scenario::ScenarioKind::DriverManagerReadme) => {
                app.seed_driver_manager_readme_scenario();
            }
            Some(crate::ui_scenario::ScenarioKind::MissingDriver) => {
                app.seed_driver_manager_scenario(true);
            }
            // The history tab itself opens on the first frame (`shell::open_with_scenario`).
            #[cfg(any(test, feature = "ui-scenarios"))]
            Some(crate::ui_scenario::ScenarioKind::QueryHistory) => app.seed_showcase_scenario(),
            #[cfg(any(test, feature = "ui-scenarios"))]
            Some(crate::ui_scenario::ScenarioKind::DataFiles) => app.seed_data_files_scenario(),
            Some(crate::ui_scenario::ScenarioKind::Redis) => app.seed_redis_scenario(cx),
            #[cfg(any(test, feature = "ui-scenarios"))]
            Some(crate::ui_scenario::ScenarioKind::Showcase) => {
                app.seed_showcase_scenario();
                // Capture-only: the assistant over the showcase workspace, asking about a dangerous statement.
                if std::env::var("TABLEX_SEED_SHOWCASE").as_deref() == Ok("assistant") {
                    // A read-only Production type would cap the assistant at Read: this shot is about a write.
                    if let Some(ty) = Arc::make_mut(&mut app.settings)
                        .connection_types
                        .iter_mut()
                        .find(|ty| ty.id == crate::settings::connection::PRODUCTION)
                    {
                        ty.read_only = false;
                    }
                    app.seed_assistant_scenario(crate::ui_scenario::ScenarioKind::AssistantApprovalDangerous, cx);
                }
            }
            Some(crate::ui_scenario::ScenarioKind::ConnectionOverview) => {
                app.seed_connection_overview_scenario();
            }
            Some(crate::ui_scenario::ScenarioKind::Settings) => app.seed_settings_scenario(),
            #[cfg(any(test, feature = "ui-scenarios"))]
            Some(crate::ui_scenario::ScenarioKind::SettingsAi) => app.seed_settings_ai_scenario(),
            #[cfg(any(test, feature = "ui-scenarios"))]
            Some(crate::ui_scenario::ScenarioKind::SettingsAiSkills) => {
                app.seed_settings_ai_skills_scenario(true)
            }
            #[cfg(any(test, feature = "ui-scenarios"))]
            Some(crate::ui_scenario::ScenarioKind::SettingsAiSkillsEmpty) => {
                app.seed_settings_ai_skills_scenario(false)
            }
            #[cfg(any(test, feature = "ui-scenarios"))]
            Some(crate::ui_scenario::ScenarioKind::SettingsAiOllama) => {
                app.seed_settings_ai_ollama_scenario()
            }
            #[cfg(any(test, feature = "ui-scenarios"))]
            Some(
                kind @ (crate::ui_scenario::ScenarioKind::Assistant
                | crate::ui_scenario::ScenarioKind::AssistantStreaming
                | crate::ui_scenario::ScenarioKind::AssistantNoKey
                | crate::ui_scenario::ScenarioKind::AssistantAccessOff
                | crate::ui_scenario::ScenarioKind::AssistantError
                | crate::ui_scenario::ScenarioKind::AssistantApproval
                | crate::ui_scenario::ScenarioKind::AssistantApprovalDangerous
                | crate::ui_scenario::ScenarioKind::AssistantApprovalLong
                | crate::ui_scenario::ScenarioKind::AssistantAccessWrite
                | crate::ui_scenario::ScenarioKind::AssistantHistory
                | crate::ui_scenario::ScenarioKind::AssistantReadonly
                | crate::ui_scenario::ScenarioKind::AssistantEditorAction
                | crate::ui_scenario::ScenarioKind::AssistantMention
                | crate::ui_scenario::ScenarioKind::AssistantMentionLoading
                | crate::ui_scenario::ScenarioKind::AssistantMentionTokens
                | crate::ui_scenario::ScenarioKind::AssistantAttachments
                | crate::ui_scenario::ScenarioKind::AssistantAttachmentsSent
                | crate::ui_scenario::ScenarioKind::AssistantChart
                | crate::ui_scenario::ScenarioKind::AssistantChartPie
                | crate::ui_scenario::ScenarioKind::AssistantSkills
                | crate::ui_scenario::ScenarioKind::AssistantSkillUsed),
            ) => app.seed_assistant_scenario(kind, cx),
            Some(crate::ui_scenario::ScenarioKind::SettingsShortcuts) => {
                app.seed_settings_shortcuts_scenario();
            }
            #[cfg(any(test, feature = "ui-scenarios"))]
            Some(kind @ (crate::ui_scenario::ScenarioKind::Updates | crate::ui_scenario::ScenarioKind::UpdatesChangelog)) => {
                app.seed_updates_scenario(kind == crate::ui_scenario::ScenarioKind::UpdatesChangelog, cx)
            }
            _ => {}
        }
        // Capture-only `TABLEX_SEED_ACCESS_NOTICE=1`: what the schema 7 migration leaves (the default
        // is Read and write, the notice flag is set), with the Postgres fixture a Production type.
        #[cfg(feature = "ui-scenarios")]
        if scenario_enabled && std::env::var("TABLEX_SEED_ACCESS_NOTICE").as_deref() == Ok("1") {
            let mut settings = (**app.settings).clone();
            settings.ai.agent_access = engine_connect::profile::AgentLevel::ReadWrite;
            settings.ai.access_notice_pending = true;
            *app.settings = Arc::new(settings);
            app.connection_policy.set_profile(
                crate::ui_fixture::POSTGRES_ID,
                engine_connect::profile::ConnectionProfile {
                    type_id: engine_connect::profile::PRODUCTION.into(),
                    ..Default::default()
                },
            );
        }
        if matches!(
            scenario.as_ref().map(|scenario| scenario.kind),
            Some(crate::ui_scenario::ScenarioKind::ConnectionTree)
        ) && std::env::var("TABLEX_SEED_CONNECTION_TREE").as_deref() == Ok("1")
        {
            // Capture-only deterministic tree (see sidebar.rs): unit tests
            // construct the same scenario without this env var and keep a
            // collapsed tree for async locate/disclosure coverage.
            app.seed_connection_tree_scenario();
        }
        // Capture-only `TABLEX_SEED_FIND_DATA=1`: a Find Data tab with a finished search, opened once the window has drawn.
        #[cfg(feature = "ui-scenarios")]
        if matches!(scenario.as_ref().map(|scenario| scenario.kind), Some(crate::ui_scenario::ScenarioKind::ConnectionTree))
            && std::env::var("TABLEX_SEED_FIND_DATA").as_deref() == Ok("1")
        {
            cx.spawn(async move |this, cx| loop {
                cx.background_executor().timer(Duration::from_millis(100)).await;
                let Ok(window) = this.update(cx, |this, _| this.driver_runtime.window) else { return };
                if let Some(window) = window {
                    let this = this.clone();
                    let _ = window.update(cx, |_, window, cx| this.update(cx, |this, cx| this.open_scenario_find_data(window, cx)));
                    return;
                }
            })
            .detach();
        }
        app.load_redis_delimiters();
        if !scenario_enabled {
            cx.spawn(async move |this, cx| {
                let mut last = FRAME_COUNT.load(Ordering::Relaxed);
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(500))
                        .await;
                    if this
                        .update(cx, |this, cx| {
                            let now = FRAME_COUNT.load(Ordering::Relaxed);
                            let fps = now.saturating_sub(last) * 2;
                            last = now;
                            if this.shell.fps_display != fps {
                                this.shell.fps_display = fps;
                                if this.settings.appearance.show_fps {
                                    this.notify_chrome(cx);
                                }
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .detach();
        }
        app
    }
}

#[cfg(test)]
mod tests {
    use super::object_actions::{ObjectActionHost, ObjectMenuItem};
    use super::results::mongo::mongo_value_from_input;
    use super::*;
    use gpui::{KeyBinding, ScrollDelta, ScrollEvent, TestAppContext};
    use gpui_component::WindowExt;

    include!("tests/scrollbar_gutter.rs");
    include!("tests/drag_select.rs");
    include!("tests/aggregate.rs");
    include!("tests/mongo_builder.rs");
    include!("tests/mongo_builder_live.rs");
    include!("tests/query_lifecycle.rs");
    include!("tests/presets_live.rs");
    include!("tests/navigator_batch.rs");
    include!("tests/navigator_batch2.rs");
    include!("tests/navigator_batch3.rs");
    include!("tests/navigator_fixes.rs");
    include!("tests/capture_env.rs");
    include!("tests/completion.rs");
    include!("tests/sql_editor_tools.rs");
    include!("tests/auto_refresh.rs");
    include!("tests/connection_menu_view.rs");
    include!("tests/mongo.rs");
    include!("tests/mongo_values.rs");
    include!("tests/mongo_value_panel.rs");
    include!("tests/mongo_document_edit.rs");
    include!("tests/mongo_tree_copy.rs");
    include!("tests/mongo_document_keys.rs");
    include!("tests/mongo_tree_perf.rs");
    include!("tests/mongo_admin.rs");
    include!("tests/results.rs");
    include!("tests/results_big.rs");
    include!("tests/value_correctness.rs");
    include!("tests/value_copy.rs");
    include!("tests/copy_menu.rs");
    include!("tests/grid_render_perf.rs");
    include!("tests/grid_find.rs");
    include!("tests/tab_views.rs");
    include!("tests/script_toolbar.rs");
    include!("tests/searchable_select.rs");
    include!("tests/vim.rs");
    include!("tests/editor_status.rs");
    include!("tests/kafka_ui.rs");
    include!("tests/mongo_shell.rs");
    include!("tests/connections.rs");
    include!("tests/connection_state.rs");
    include!("tests/connection_overview.rs");
    include!("tests/navigator.rs");
    include!("tests/sidebar.rs");
    include!("tests/sidebar_view.rs");
    include!("tests/sidebar_pins.rs");
    include!("tests/virtual_keys.rs");
    include!("tests/sidebar_names.rs");
    include!("tests/navigator_status.rs");
    include!("tests/sidebar_batch.rs");
    include!("tests/navigator_tools.rs");
    include!("tests/sidebar_import.rs");
    include!("tests/editing.rs");
    include!("tests/cell_detail.rs");
    include!("tests/panel_drag.rs");
    include!("tests/time_zone.rs");
    include!("tests/time_zone_live.rs");
    include!("tests/affected_preview.rs");
    include!("tests/binary_view.rs");
    include!("tests/pinned_columns.rs");
    include!("tests/header_sort.rs");
    include!("tests/null_share.rs");
    include!("tests/column_select.rs");
    include!("tests/column_menu.rs");
    include!("tests/record_view.rs");
    include!("tests/chart.rs");
    include!("tests/map.rs");
    include!("tests/live_verify_b.rs");
    include!("tests/connection_isolation_live.rs");
    include!("tests/live_verify_c.rs");
    include!("tests/live_verify_mssql_text.rs");
    include!("tests/live_verify_l.rs");
    include!("tests/live_verify_db2.rs");
    include!("tests/live_verify_firebird.rs");
    include!("tests/live_verify_firebird_flows.rs");
    include!("tests/live_verify_firebird_3b.rs");
    include!("tests/live_verify_firebird_employee.rs");
    include!("tests/live_verify_firebird_user.rs");
    include!("tests/live_verify_trino.rs");
    include!("tests/live_verify_cassandra.rs");
    include!("tests/live_verify_elasticsearch.rs");
    include!("tests/live_verify_dynamodb.rs");
    include!("tests/dynamodb_draft.rs");
    include!("tests/live_verify_kafka.rs");
    include!("tests/live_verify_nats.rs");
    include!("tests/sql_table.rs");
    include!("tests/sql_filter.rs");
    include!("tests/sql_columns.rs");
    include!("tests/properties.rs");
    include!("tests/properties_edit.rs");
    include!("tests/object_actions.rs");
    include!("tests/generate_sql.rs");
    include!("tests/navigator_create.rs");
    include!("tests/navigator_tree.rs");
    include!("tests/partitions.rs");
    include!("tests/data_import.rs");
    include!("tests/mock_data.rs");
    include!("tests/data_transfer.rs");
    include!("tests/file_run.rs");
    // The tools are stood in for by shell scripts.
    #[cfg(unix)]
    include!("tests/backup.rs");
    mod accounts_ui {
        use super::*;
        include!("tests/accounts.rs");
    }
    mod process_list_ui {
        use super::*;
        include!("tests/process_list.rs");
        include!("tests/live_verify_firebird_user_process_list.rs");
    }
    mod gridfs_ui {
        use super::*;
        include!("tests/gridfs.rs");
    }
    mod redis_panels_ui {
        use super::*;
        include!("tests/redis_panels.rs");
    }
    mod nats_ui {
        use super::*;
        include!("tests/nats.rs");
    }
    mod dashboard_ui {
        use super::*;
        include!("tests/dashboard.rs");
        include!("tests/live_verify_firebird_user_dashboard.rs");
    }
    mod user_dashboard_ui {
        use super::*;
        include!("tests/user_dashboard.rs");
        include!("tests/user_dashboard_live.rs");
    }
    mod server_tools_coverage_ui {
        use super::*;
        include!("tests/server_tools_coverage.rs");
    }
    mod schema_compare_ui {
        use super::*;
        include!("tests/schema_compare.rs");
        include!("tests/tasks_schema_compare.rs");
    }
    mod find_data_ui {
        use super::*;
        include!("tests/find_data.rs");
    }
    mod generate_code_ui {
        use super::*;
        include!("tests/generate_code.rs");
    }
    mod quick_preview_ui {
        use super::*;
        include!("tests/quick_preview.rs");
    }
    mod object_dependencies_ui {
        use super::*;
        include!("tests/object_dependencies.rs");
    }
    mod multi_run_ui {
        use super::*;
        include!("tests/multi_run.rs");
    }
    mod profile_ui {
        use super::*;
        include!("tests/profile.rs");
    }
    mod query_builder_ui {
        use super::*;
        include!("tests/query_builder.rs");
        include!("tests/query_builder_live.rs");
    }
    mod data_dictionary_ui {
        use super::*;
        include!("tests/data_dictionary.rs");
    }
    mod data_compare_ui {
        use super::*;
        include!("tests/data_compare.rs");
        include!("tests/tasks_data_compare.rs");
        include!("tests/data_compare_scopes.rs");
    }
    include!("tests/properties_perf.rs");
    include!("tests/diagram.rs");
    include!("tests/diagram_d2.rs");
    include!("tests/diagram_d3.rs");
    include!("tests/diagram_named.rs");
    include!("tests/diagram_data.rs");
    include!("tests/tab_bar.rs");
    include!("tests/panes.rs");
    include!("tests/tab_rows.rs");
    include!("tests/editor_layout.rs");
    include!("tests/driver_contention.rs");
    include!("tests/sql_driver.rs");
    include!("tests/fk_nav.rs");
    include!("tests/related_rows.rs");
    include!("tests/value_compare.rs");
    include!("tests/value_delta.rs");
    include!("tests/view_as.rs");
    include!("tests/column_comments.rs");
    include!("tests/export_extras.rs");
    include!("tests/images.rs");
    include!("tests/recovery.rs");
    include!("tests/script_run.rs");
    include!("tests/explain.rs");
    include!("tests/sql_editor.rs");
    include!("tests/driver_manager.rs");
    include!("tests/driver_manager_live.rs");
    include!("tests/sql_driver_edit.rs");
    include!("tests/sql_clone_row.rs");
    include!("tests/sql_review_fixes.rs");
    include!("tests/sql_navigator.rs");
    include!("tests/schema_columns.rs");
    include!("tests/schema_objects.rs");
    include!("tests/clickhouse.rs");
    include!("tests/duckdb.rs");
    include!("tests/data_files.rs");
    include!("tests/redis.rs");
    include!("tests/error_log.rs");
    include!("tests/query_history.rs");
    include!("tests/showcase.rs");
    include!("tests/command_palette.rs");
    include!("tests/settings.rs");
    include!("tests/i18n.rs");
    include!("tests/assistant_panel.rs");
    include!("tests/shortcuts.rs");
    include!("tests/reopen_tab.rs");
    include!("tests/updates.rs");
    include!("tests/connection_types.rs");
    include!("tests/app_channel.rs");
    include!("tests/approval_dialog.rs");
    include!("tests/agent_settings_ui.rs");
    include!("tests/connection_tls.rs");
    include!("tests/ssh_tunnel.rs");
    include!("tests/ssh_profiles.rs");
    include!("tests/session_password.rs");
    include!("tests/database_scope.rs");
    include!("tests/reset_passwords.rs");
    include!("tests/key_home.rs");
    include!("tests/master_password.rs");
    include!("tests/ssh_tunnel_live.rs");
    include!("tests/transactions.rs");
    include!("tests/transactions_smart.rs");
    include!("tests/welcome.rs");
    include!("tests/project.rs");
    include!("tests/tasks.rs");

    /// GPUI `BenchContext` scroll benchmark; compiled only with the dev-only
    /// `bench` feature (see the file header for the run command).
    #[cfg(feature = "bench")]
    mod bench_context {
        use super::*;
        include!("tests/grid_bench_context.rs");
        include!("tests/properties_bench_context.rs");
        include!("tests/chart_bench_context.rs");
        include!("tests/sidebar_bench_context.rs");
        include!("tests/aggregate_bench_context.rs");
        include!("tests/ssh_tunnel_capture.rs");
        include!("tests/explain_capture.rs");
        include!("tests/sql_editor_capture.rs");
        include!("tests/shell_capture.rs");
        include!("tests/query_lifecycle_capture.rs");
        include!("tests/data_dictionary_capture.rs");
        include!("tests/welcome_capture.rs");
        include!("tests/sql_formatter_capture.rs");
        include!("tests/script_run_capture.rs");
        include!("tests/p5_capture.rs");
        include!("tests/p6a_capture.rs");
        use crate::app::object_actions::{ObjectKind, ObjectMenuItem};
        include!("tests/p6b_capture.rs");
        include!("tests/r4a_capture.rs");
        include!("tests/r4b_capture.rs");
        include!("tests/r5_capture.rs");
        include!("tests/f1_capture.rs");
        include!("tests/f2_capture.rs");
        include!("tests/r6_capture.rs");
        include!("tests/r7_capture.rs");
        include!("tests/process_list_capture.rs");
        include!("tests/r8_capture.rs");
        include!("tests/mongo_document_edit_capture.rs");
        include!("tests/cell_detail_capture.rs");
        include!("tests/column_menu_capture.rs");
        include!("tests/find_data_capture.rs");
        include!("tests/filter_inputs_capture.rs");
        include!("tests/query_history_capture.rs");
        include!("tests/affected_preview_capture.rs");
        include!("tests/approval_dialog_capture.rs");
        include!("tests/agent_access_capture.rs");
        include!("tests/transaction_capture.rs");
        include!("tests/ui_sweep_capture.rs");
        include!("tests/virtual_keys_capture.rs");
    }
}
