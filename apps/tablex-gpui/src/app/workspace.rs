use super::data_transfer::Namespace;
use super::*;

/// How many closed tabs "Reopen Closed Tab" walks back through; the oldest is dropped first.
const CLOSED_TABS_KEPT: usize = 20;

/// A tab the user closed, as "Reopen Closed Tab" brings it back. Kept in memory only: the saved
/// session at quit still goes through `SessionTab` alone.
pub(super) enum ClosedTab {
    /// A tab the session keeps (a query, a table, a file...): restored from its saved form, text and all.
    Session(Box<crate::gpui_session::SessionTab>),
    /// A view the session leaves out (Settings, a wizard, a panel of a connection...): opened again,
    /// fresh, by the opener its menu uses. `object` is the table of an Import, Test Data or Profile tab.
    Utility { kind: TabKind, connection_id: String, database: String, schema: Option<String>, object: String },
    /// The DDL compare of two objects, read again.
    Compare { connection_id: String, left: NavigatorNodeId, right: NavigatorNodeId },
    /// The Results tab of the query tab `owner`; it comes back only while that tab is open.
    Results { owner: u64 },
    /// The Value tab of the cell detail panel of the query tab `owner`; like [`Self::Results`].
    CellDetail { owner: u64, panel: CellDetailTab },
}

impl ClosedTab {
    /// The connection the tab needed (`""` for none).
    fn connection_id(&self) -> &str {
        match self {
            Self::Session(saved) => &saved.connection_id,
            Self::Utility { connection_id, .. } | Self::Compare { connection_id, .. } => connection_id,
            Self::Results { .. } | Self::CellDetail { .. } => "",
        }
    }
}

/// What "Reopen Closed Tab" made of one closed tab.
enum Reopened {
    /// A tab is back (or the open one it would duplicate is shown).
    Back,
    /// Nothing to bring back (its owner or object is gone): the one closed before it is tried.
    Skipped,
    /// Its opener refused and said why (the connection is not open): the tab stays closed, to be tried again.
    Refused,
}

#[derive(Default)]
pub(super) struct WorkspaceEditors {
    /// Inactive editors stay alive with their cursor and undo history.
    pub(super) by_tab: HashMap<u64, gpui::Entity<EditorState>>,
    /// Text to select when a tab's editor is created (the first placeholder of a "New ..." template).
    pub(super) pending_selection: HashMap<u64, std::ops::Range<usize>>,
    /// SQL colors of the Mongo script tabs' editors.
    pub(super) sql_highlight: HashMap<u64, super::script_highlight::SqlHighlight>,
    /// The live checks of the SQL editors (unknown tables and columns).
    pub(super) diagnostics: HashMap<u64, super::sql_diagnostics::DiagnosticsRun>,
    /// Per SQL tab, a line start outside every string and comment with the text before it unedited
    /// since: where the lexer of "Recase keywords as you type" starts instead of the top.
    pub(super) lex_safe: HashMap<u64, usize>,
    /// Per MongoDB script tab, whether the statement under the caret is one aggregation call.
    pub(super) script_aggregate: HashMap<u64, super::script_aggregate::ScriptAggregateState>,
    /// Vim keys: each tab's switch and mode, and the register all tabs share.
    pub(super) vim: super::vim::VimState,
    /// How much of each SQL editor header fits its panel, as last painted.
    pub(super) header_fit: super::panes_ui::HeaderFits,
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RecordedHistory {
    pub(super) connection: String,
    pub(super) database: String,
    pub(super) collection: String,
    pub(super) sql: String,
    pub(super) rows: i64,
    pub(super) error: Option<String>,
    pub(super) duration_ms: Option<i64>,
    pub(super) kind: String,
    pub(super) connection_name: Option<String>,
}

/// Restores Swift workspace SQL tabs whose connections this shell can drive.
/// Read-only: nothing is written back, and tabs for unsupported connections
/// (MongoDB, Redis, missing UUIDs) are skipped rather than migrated.
pub(super) fn restore_swift_sql_tabs(
    workspace: &mut WorkspaceState,
    connections: &[SavedConnection],
) {
    let Some(restored) = crate::session::restore_sql_tabs() else {
        return;
    };
    restore_tabs_into(workspace, connections, restored);
}

/// Opens `restored` tabs whose saved connection still exists (split out so
/// tests can restore without reading `~/Library`).
pub(super) fn restore_tabs_into(
    workspace: &mut WorkspaceState,
    connections: &[SavedConnection],
    restored: Vec<crate::session::RestoredTab>,
) {
    let mut active_tab = None;
    for tab in restored {
        let Some(saved) = connections
            .iter()
            .find(|conn| conn.matches_id(&tab.connection_id))
        else {
            continue; // Saved connection was deleted; leave the tab out.
        };
        if saved.disabled {
            continue; // Connection type this shell cannot drive (Mongo etc.).
        }
        let id = workspace.open_query_tab_with_metadata(
            tab.title.clone(),
            TabMetadata {
                source_id: Some(tab.source_id.clone()),
                connection_id: saved.id.to_string(),
                database: tab.database,
                schema: tab.schema,
                collection: tab.collection,
                query_mode: tab.query_mode,
                is_pinned: tab.is_pinned,
            },
        );
        if tab.active {
            active_tab = Some(id);
        }
        if let Some(workspace_tab) = workspace.active_tab_mut() {
            workspace_tab.sql = tab.sql;
            workspace_tab.output_limit = tab.output_limit;
            if workspace_tab.query_mode.is_table_data() {
                // Table-data tabs keep their statement in WHERE / ORDER BY.
                workspace_tab.applied_where = tab.where_clause.clone();
                workspace_tab.applied_order_by = tab.order_by.clone();
                workspace_tab.table_where = tab.where_clause;
                workspace_tab.table_order_by = tab.order_by;
                // A name the dialect cannot quote has no statement to inspect; the run says why.
                workspace_tab.sql = crate::sql_table::base_select(
                    crate::sql_table::SqlDialect::for_kind(saved.kind),
                    workspace_tab.schema.as_deref(),
                    &workspace_tab.collection,
                )
                .unwrap_or_default();
            }
        }
    }
    if let Some(id) = active_tab {
        workspace.activate_tab(id);
    }
}

/// What the Run Script, Run Selection and Run From Cursor shortcuts and menu items execute, instead of the
/// "Run executes" setting.
#[derive(Clone, Copy)]
pub(super) enum RunSpan {
    /// Every statement of the editor.
    Script,
    /// The selection, else the statement at the cursor.
    Selection,
    /// The statement at the cursor and all after it.
    FromCursor,
}

#[derive(Default)]
pub(super) struct AutoRefreshState {
    pub(super) tasks: HashMap<u64, Task<()>>,
}

/// A run that starts once its connection opened (`epoch` is the connect
/// attempt it waits for; a different attempt supersedes it).
pub(super) struct PendingRun {
    pub(super) connection: String,
    pub(super) epoch: u64,
    pub(super) run: crate::query::QueryRunId,
    pub(super) kind: PendingRunKind,
}

pub(super) enum PendingRunKind {
    /// `sql` is a selection / current statement when `selection`, else the
    /// tab's whole text.
    MongoScript {
        sql: String,
        selection: bool,
    },
    Sql(SqlRun),
}

#[derive(Default)]
pub(super) struct QueryTaskState {
    pub(super) tasks: HashMap<u64, Task<()>>,
    /// One run per tab waiting for its driver connection to open.
    pub(super) pending_runs: HashMap<u64, PendingRun>,
    pub(super) started_at: HashMap<u64, (crate::query::QueryRunId, Instant)>,
    /// The stages the worker of a tab's SQL run measured, until its result is applied.
    pub(super) stages: HashMap<u64, (crate::query::QueryRunId, crate::query_timing::QueryStages)>,
    pub(super) registry: QueryTaskRegistry,
    /// The run a page button started, and its direction (`true` = next): the
    /// footer spins that button while the run is the tab's current one.
    pub(super) paging: HashMap<u64, (crate::query::QueryRunId, bool)>,
    /// One timer per tab that shows its run's elapsed time (see `results::running`); it ends with the run.
    pub(super) tickers: HashMap<u64, Task<()>>,
}

impl QueryTaskState {
    /// The direction of the page the tab is loading, if its running query
    /// came from a page button.
    pub(super) fn paging_direction(&self, tab_id: u64) -> Option<bool> {
        let (run, _) = self.started_at.get(&tab_id)?;
        let (paged_run, forward) = self.paging.get(&tab_id)?;
        (self.tasks.contains_key(&tab_id) && paged_run == run).then_some(*forward)
    }
}

impl AppRoot {
    pub(super) fn toggle_history(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if self.scenario_ui.service.is_some() {
            return;
        }
        let visible = !self.view(tab_id).history.visible;
        self.view_mut(tab_id).history.visible = visible;
        if !visible {
            cx.notify();
            return;
        }
        let entries = match self.workspace.tab(tab_id) {
            Some(tab) if !tab.collection.is_empty() => engine_storage::history::fetch_entries(
                &tab.connection_id,
                &tab.database,
                &tab.collection,
                50,
            )
            .unwrap_or_default(),
            _ => Vec::new(),
        };
        let history = &mut self.view_mut(tab_id).history;
        history.entries = entries;
        history.selected = None;
        history.focus.get_or_insert_with(|| cx.focus_handle());
        cx.notify();
    }

    /// The keys of the strip: the arrows move the selection, Enter runs the selected entry.
    fn history_strip_key(&mut self, tab_id: u64, event: &gpui::KeyDownEvent, cx: &mut Context<Self>) {
        let history = &mut self.view_mut(tab_id).history;
        let at = history.selected.and_then(|id| history.entries.iter().position(|entry| entry.id == id));
        match event.keystroke.key.as_str() {
            "down" => {
                let next = at.map_or(0, |at| (at + 1).min(history.entries.len().saturating_sub(1)));
                history.selected = history.entries.get(next).map(|entry| entry.id);
                cx.notify();
            }
            "up" => {
                let next = at.map_or(0, |at| at.saturating_sub(1));
                history.selected = history.entries.get(next).map(|entry| entry.id);
                cx.notify();
            }
            "enter" => {
                if let Some(id) = history.selected {
                    self.history_strip_run(tab_id, id, cx);
                }
            }
            _ => {}
        }
    }

    /// The strip under a table's results: the last runs of the table. A click puts an entry's
    /// statement in the editor; a double click, or Enter on the selected entry, runs it.
    pub(super) fn render_history_panel(&self, tab_id: u64, cx: &mut Context<Self>) -> AnyElement {
        let history = &self.view(tab_id).history;
        if !history.visible {
            return div().into_any_element();
        }
        let selected = history.selected;
        let connection = self.workspace.tab(tab_id).map(|tab| tab.connection_id.clone()).unwrap_or_default();
        let list = history.entries.iter().fold(
            div()
                .id("history-list")
                .flex()
                .flex_col()
                .gap(px(2.0))
                .overflow_y_scroll(),
            |container, entry| {
                let entry_id = entry.id;
                let focus = history.focus.clone();
                container.child(
                    div()
                        .id(("history-entry", entry_id as u64))
                        .debug_selector(move || format!("history-entry-{entry_id}"))
                        .p(px(8.0))
                        .bg(if selected == Some(entry_id) { theme::selected() } else { theme::surface() })
                        .hover(|style| style.bg(theme::hover()))
                        .on_click(cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                            if let Some(focus) = &focus {
                                window.focus(focus, cx);
                            }
                            if event.click_count() >= 2 {
                                this.history_strip_run(tab_id, entry_id, cx);
                            } else {
                                this.history_strip_insert(tab_id, entry_id, window, cx);
                            }
                        }))
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(theme::text())
                                .child(model_first_line(&entry.filter)),
                        )
                        .child(
                            div()
                                .text_size(px(10.0))
                                .text_color(theme::text_muted())
                                .child(super::history::rows_text(entry.result_count)),
                        ),
                )
            },
        );
        let mut panel = div()
            .id(("history-strip", tab_id))
            .debug_selector(|| "history-strip".into())
            .h(px(180.0))
            .px(px(12.0))
            .py(px(8.0))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .border_t_1()
            .border_color(theme::border())
            .bg(theme::chrome())
            .key_context("HistoryStrip")
            .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, _, cx| this.history_strip_key(tab_id, event, cx)));
        if let Some(focus) = &history.focus {
            panel = panel.track_focus(focus);
        }
        panel
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(t!("history.title").into_owned()))
                    .child(
                        Button::new(("history-show-all", tab_id))
                            .debug_selector(|| "history-show-all".into())
                            .label(t!("history.show_all").into_owned())
                            .compact()
                            .ghost()
                            .small()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_query_history(Some(connection.clone()).filter(|id| !id.is_empty()), window, cx);
                            })),
                    ),
            )
            .child(if history.entries.is_empty() {
                div()
                    .text_size(px(11.0))
                    .text_color(theme::text_muted())
                    .child(t!("history.strip_empty").into_owned())
                    .into_any_element()
            } else {
                list.into_any_element()
            })
            .into_any_element()
    }

    pub(super) fn set_output_limit(&mut self, tab_id: u64, limit: i64, cx: &mut Context<Self>) {
        if self.refuse_while_editing_mongo_document(tab_id, cx) {
            return;
        }
        let is_mongo = self
            .workspace
            .tab(tab_id)
            .is_some_and(|tab| tab.query_mode.is_mongo());
        let effective = if is_mongo {
            limit.clamp(1, super::results::mongo::query::MONGO_PAGE_MAX)
        } else {
            limit
        };
        if let Some(tab) = self.workspace.tab_mut(tab_id) {
            tab.output_limit = effective;
        }
        if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
            runtime.pagination = crate::query::PaginationState::new(effective);
        }
        // A shell result's script may write: the limit only applies to the next Run.
        if self.shell_view(tab_id).is_some() {
            cx.notify();
            return;
        }
        self.rerun_shown_result(tab_id, true, cx);
    }

    /// The editor entity for a tab, creating it on first use with SQL
    /// highlighting and the tab's current SQL text.
    pub(super) fn editor_for_tab(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Entity<EditorState> {
        if let Some(editor) = self.query_editors.by_tab.get(&tab_id) {
            return editor.clone();
        }
        let sql = self
            .workspace
            .tabs()
            .iter()
            .find(|tab| tab.id == tab_id)
            .map(|tab| tab.sql.clone())
            .unwrap_or_default();
        let language = self
            .workspace
            .tabs()
            .iter()
            .find(|tab| tab.id == tab_id)
            .map_or("sql", |tab| {
                if tab.query_mode.is_mongo_script() {
                    "javascript"
                } else if tab.query_mode.is_redis_command() {
                    "plaintext"
                } else {
                    "sql"
                }
            });
        let tab_id_for_events = tab_id;
        let completion = TabCompletion::for_tab(cx, tab_id, CompletionRole::Query);
        let editor_settings = self.settings.editor.clone();
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language(language)
                .line_number(editor_settings.line_numbers)
                .soft_wrap(editor_settings.soft_wrap)
                .tab_size(super::settings_state::tab_size_of(&editor_settings))
                .auto_close(editor_settings.auto_close)
                .default_value(sql.clone())
                .completion(completion, window, cx)
        });
        // The handler gets the editor it listens to: a clone captured here would keep the editor alive for as long as the
        // subscription lives, which is as long as the editor (a closed tab's editor, and its syntax parser, stayed).
        cx.subscribe(
            &editor,
            move |this: &mut Self,
                  editor: gpui::Entity<EditorState>,
                  event: &gpui_component::input::InputEvent,
                  cx: &mut Context<Self>| {
                match event {
                    gpui_component::input::InputEvent::Change => {
                        let text = editor.read(cx).value().to_string();
                        // By id, not "the active tab": the editor of a tab in an
                        // unfocused pane saves its text too.
                        if let Some(tab) = this.workspace.tab_mut(tab_id_for_events) {
                            let was_unsaved = tab.has_unsaved_file();
                            tab.sql = text;
                            // The tab's unsaved dot appears and goes with the text.
                            if was_unsaved != tab.has_unsaved_file() {
                                cx.notify();
                            }
                            if let Some(runtime) = this.workspace.runtime_mut(tab_id_for_events) {
                                runtime.context_sql_sort = None;
                            }
                        }
                        this.schedule_sql_highlight(tab_id_for_events, cx);
                        this.schedule_sql_diagnostics(tab_id_for_events, cx);
                        this.note_script_edit(tab_id_for_events);
                    }
                    // Cmd+Enter arrives as the secondary enter binding.
                    gpui_component::input::InputEvent::PressEnter {
                        secondary: true, ..
                    } => {
                        this.run_tab_query_explicit(tab_id_for_events, cx);
                    }
                    _ => {}
                }
            },
        )
        .detach();
        // A Space typed after a keyword recases it (Settings > Editor, off by default).
        cx.subscribe_in(&editor, window, move |this: &mut Self, editor, event: &gpui_component::input::InputEditsEvent, window, cx| {
            this.recase_keyword_before_space(tab_id_for_events, editor, event, window, cx);
        })
        .detach();
        // gpui-component 0.8.0's search panel selects its field again whenever the session's
        // `anchor_offset` (where the nearest match is looked for) changes, and the first
        // character typed changes it: the second character then replaces the first. The anchor is
        // only read at the moment the query is set, so it is cleared once the panel has set it
        // (setting the unchanged query is what clears it). A flag read per editor notification.
        cx.observe(&editor, |_, editor, cx| {
            let anchored = {
                let session = editor.read(cx).search_session();
                (session.open && session.anchor_offset.is_some())
                    .then(|| (session.query.clone(), session.case_insensitive))
            };
            if let Some((query, case_insensitive)) = anchored {
                editor.update(cx, |state, cx| state.set_search_query(query, case_insensitive, cx));
            }
        })
        .detach();
        self.query_editors.by_tab.insert(tab_id, editor.clone());
        if let Some(range) = self.query_editors.pending_selection.remove(&tab_id) {
            editor.update(cx, |state, cx| state.set_selected_range(range, cx));
        }
        if language == "javascript" {
            self.start_sql_highlight(tab_id, &editor, cx);
        }
        editor
    }

    /// Drops editor entities when their tab closes.
    pub(super) fn editor_for_tab_removed(&mut self, tab_id: u64) {
        self.cancel_format_of(tab_id);
        self.query_editors.by_tab.remove(&tab_id);
        self.query_editors.pending_selection.remove(&tab_id);
        self.query_editors.sql_highlight.remove(&tab_id);
        self.query_editors.diagnostics.remove(&tab_id);
        self.query_editors.lex_safe.remove(&tab_id);
        self.query_editors.script_aggregate.remove(&tab_id);
        self.query_editors.vim.tab_removed(tab_id);
        self.query_editors.header_fit.borrow_mut().remove(&tab_id);
        self.script_toolbar.remove_tab(tab_id);
        self.sql_table_ui.remove_tab(tab_id);
        self.redis_ui.tab_removed(tab_id);
        self.mongo_ui.filter_editors.remove(&tab_id);
        self.mongo_ui.sort_editors.remove(&tab_id);
        self.mongo_ui.column_search_editors.remove(&tab_id);
        self.columns_filter_inputs.remove(&tab_id);
        self.connection_overviews.remove(&tab_id);
        self.properties_edits.remove(&tab_id);
        self.source_tabs.remove(&tab_id);
        self.compare_tabs.remove(&tab_id);
        self.panel_compares.remove(&tab_id);
        self.file_changes.tab_removed(tab_id);
        self.imports.remove(&tab_id);
        self.mock_datas.remove(&tab_id);
        self.data_dictionaries.remove(&tab_id);
        self.transfers.remove(&tab_id);
        self.file_runs.remove(&tab_id);
        self.cancel_file_run_of_tab(tab_id);
        self.multi_runs.remove(&tab_id);
        self.cancel_multi_run_of_tab(tab_id);
        self.backups.remove(&tab_id);
        self.accounts.remove(&tab_id);
        self.process_lists.remove(&tab_id);
        self.gridfs_views.remove(&tab_id);
        self.dashboards.remove(&tab_id);
        self.user_dashboards.views.remove(&tab_id);
        self.redis_slowlogs.remove(&tab_id);
        self.redis_pubsubs.remove(&tab_id);
        self.nats_tabs.remove(&tab_id);
        self.schema_compares.remove(&tab_id);
        self.find_datas.remove(&tab_id);
        self.profiles.remove(&tab_id);
        self.query_builders.remove(&tab_id);
        self.data_compares.remove(&tab_id);
        self.cancel_backup_of_tab(tab_id);
        self.transfer_create.remove(&tab_id);
        self.mongo_ui.expanded_find_editors.remove(&tab_id);
        self.mongo_ui.expanded_sort_editors.remove(&tab_id);
        self.mongo_ui
            .filter_field_editors
            .retain(|(editor_tab_id, _), _| *editor_tab_id != tab_id);
        self.mongo_ui
            .filter_value_editors
            .retain(|(editor_tab_id, _), _| *editor_tab_id != tab_id);
        self.mongo_ui
            .filter_field_picks
            .retain(|(pick_tab_id, _), _| *pick_tab_id != tab_id);
    }

    pub(super) fn confirm_close_tab(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // An open transaction is asked about first; once it ended, closing goes on from the start
        // (the questions about files and staged changes follow).
        if self.guard_transactions(
            vec![tab_id],
            t!("editor.consequence_close_tab"),
            window,
            cx,
            move |this, window, cx| this.confirm_close_tab(tab_id, window, cx),
        ) {
            return;
        }
        if self
            .workspace
            .tab(tab_id)
            .is_some_and(|tab| tab.kind == TabKind::Settings)
            && self.settings_dirty()
        {
            self.open_discard_settings_dialog(tab_id, window, cx);
            return;
        }
        // A file's own changes are asked about whatever the "confirm closing" setting says: they
        // are on disk only once saved.
        if self.workspace.tab(tab_id).is_some_and(Tab::has_unsaved_file) {
            self.open_unsaved_file_dialog(tab_id, window, cx);
            return;
        }
        if self.is_unsaved_script(tab_id) && self.settings.editor.confirm_unsaved_close {
            self.open_unsaved_script_dialog(tab_id, window, cx);
            return;
        }
        if self.transfer_running(tab_id, cx) {
            self.open_discard_dialog(
                t!("app_dialogs.cancel_the_transfer").into_owned(),
                t!("app_dialogs.the_transfer_is_still_running_closing").into_owned(),
                move |this, _, cx| {
                    this.close_tab(tab_id, cx);
                    cx.notify();
                },
                window,
                cx,
            );
            return;
        }
        if self.file_run_running(tab_id, cx) {
            self.open_discard_dialog(
                t!("app_dialogs.cancel_the_run").into_owned(),
                t!("app_dialogs.the_sql_file_is_still_running_closing").into_owned(),
                move |this, _, cx| {
                    this.close_tab(tab_id, cx);
                    cx.notify();
                },
                window,
                cx,
            );
            return;
        }
        if let Some(busy) = self.multi_run_busy(tab_id) {
            let (title, body) = match busy {
                multi_run::MultiRunBusy::Running => (t!("multi_run.close_running_title").into_owned(), t!("multi_run.close_running_body").into_owned()),
                multi_run::MultiRunBusy::OpenTransactions(count) => (t!("multi_run.close_open_title").into_owned(), t!("multi_run.close_open_body", count = count).into_owned()),
            };
            self.open_discard_dialog(
                title,
                body,
                move |this, _, cx| {
                    this.close_tab(tab_id, cx);
                    cx.notify();
                },
                window,
                cx,
            );
            return;
        }
        if self.backup_running(tab_id, cx) {
            let restore = self.workspace.tab(tab_id).is_some_and(|tab| tab.kind == TabKind::Restore);
            let (title, body) = if restore {
                (t!("app_dialogs.cancel_the_restore"), t!("app_dialogs.the_restore_is_still_running_closing"))
            } else {
                (t!("app_dialogs.cancel_the_backup"), t!("app_dialogs.the_backup_is_still_running_closing"))
            };
            self.open_discard_dialog(
                title.into_owned(),
                body.into_owned(),
                move |this, _, cx| {
                    this.close_tab(tab_id, cx);
                    cx.notify();
                },
                window,
                cx,
            );
            return;
        }
        if self.mock_data_running(tab_id, cx) {
            self.open_discard_dialog(
                t!("mock_data.cancel_the_run").into_owned(),
                t!("mock_data.the_run_is_still_writing").into_owned(),
                move |this, _, cx| {
                    this.close_tab(tab_id, cx);
                    cx.notify();
                },
                window,
                cx,
            );
            return;
        }
        if self.data_dictionary_running(tab_id, cx) {
            self.open_discard_dialog(
                t!("data_dictionary.cancel_the_export").into_owned(),
                t!("data_dictionary.the_export_is_still_reading").into_owned(),
                move |this, _, cx| {
                    this.close_tab(tab_id, cx);
                    cx.notify();
                },
                window,
                cx,
            );
            return;
        }
        if self.import_running(tab_id, cx) {
            self.open_discard_dialog(
                t!("app_dialogs.cancel_the_import").into_owned(),
                t!("app_dialogs.the_import_is_still_loading_closing").into_owned(),
                move |this, _, cx| {
                    this.close_tab(tab_id, cx);
                    cx.notify();
                },
                window,
                cx,
            );
            return;
        }
        // An open document editor is text that was not saved: it counts as a staged change.
        let staged = self.workspace.tab_has_staged_changes(tab_id)
            || self.view(tab_id).mongo.document_edit.is_some();
        let drafts = self.structure_draft_count(tab_id, cx);
        if !staged && drafts == 0 {
            self.close_tab(tab_id, cx);
            cx.notify();
            return;
        }
        let (title, body) = match (staged, drafts) {
            (true, 0) => (t!("app_dialogs.discard_pending_changes").into_owned(), t!("app_dialogs.this_tab_has_staged_changes_that_have_2").into_owned()),
            (false, drafts) => (
                t!("app_dialogs.discard", p1 = structure_changes(drafts)).into_owned(),
                t!("app_dialogs.the_structure_changes_of_this_table").into_owned(),
            ),
            (true, drafts) => (
                t!("app_dialogs.discard_pending_changes").into_owned(),
                t!("app_dialogs.this_tab_has_staged_changes_that_have", p1 = structure_changes(drafts)).into_owned(),
            ),
        };
        self.open_discard_dialog(title, body, move |this, _, cx| {
            this.close_tab(tab_id, cx);
            cx.notify();
        }, window, cx);
    }

    /// Pending structure changes of the Properties edit mode of `tab_id`.
    pub(super) fn structure_draft_count(&self, tab_id: u64, cx: &gpui::App) -> usize {
        self.properties_edits.get(&tab_id).map_or(0, |edit| edit.read(cx).pending_count())
    }

    /// Pending structure changes of every tab.
    fn structure_draft_total(&self, cx: &gpui::App) -> usize {
        self.properties_edits.values().map(|edit| edit.read(cx).pending_count()).sum()
    }

    /// "Discard ...?" with Discard and Cancel; `discard` runs on Discard.
    pub(super) fn open_discard_dialog(
        &mut self,
        title: String,
        body: String,
        discard: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let root = cx.entity().downgrade();
        let discard = std::rc::Rc::new(discard);
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let (root, discard) = (root.clone(), discard.clone());
            dialog
                .width(px(440.0))
                .title(title.clone())
                .child(div().debug_selector(|| "discard-pending-body".into()).child(body.clone()))
                .button_props(gpui_component::dialog::DialogButtonProps::default().ok_text(t!("tab_bar.discard")))
                .confirm()
                .footer(
                    gpui_component::dialog::DialogFooter::new()
                        .child(
                            div()
                                .debug_selector(|| "discard-pending-cancel".into())
                                .child(gpui_component::dialog::DialogClose::new().trigger(|button| button.label(t!("common.cancel")))),
                        )
                        .child(
                            div().debug_selector(|| "discard-pending-confirm".into()).child(
                                gpui_component::dialog::DialogAction::new().child(Button::new("discard-pending").label(t!("tab_bar.discard")).danger()),
                            ),
                        ),
                )
                .on_ok(move |_, window, cx| {
                    let _ = root.update(cx, |this, cx| discard(this, window, cx));
                    true
                })
        });
    }

    /// Closing the window asks first when a table's Properties has structure changes that were not
    /// applied. Installed once, on the first frame.
    pub(super) fn guard_window_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.shell.close_guarded, true) {
            return;
        }
        // However the application ends (the window's close box, Quit with no window): the tools of running backups are stopped and cleaned up after.
        cx.on_app_quit(|this, cx| this.backups_stop_for_quit(cx)).detach();
        let root = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            root.update(cx, |this, cx| this.close_requested(window, cx)).unwrap_or(true)
        });
    }

    /// The close box. On macOS the app goes on running without a window, and nothing would open one again (the Dock icon did nothing):
    /// there the app is hidden instead, which ends nothing, so nothing is asked. Elsewhere the window closes, after its questions.
    fn close_requested(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if let Some(hide) = self.shell.hide_on_close {
            hide(cx);
            return false;
        }
        self.window_may_close(window, cx)
    }

    /// The window's close check: open transactions are asked about first, then structure changes
    /// that were not applied. `true`: nothing to ask, the window closes. When a question is opened
    /// the answer is `false`, and whatever it leads to runs this whole check again, so that the
    /// next question is not skipped.
    pub(super) fn window_may_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.guard_app_exit(t!("editor.consequence_close_window"), window, cx, |this, window, cx| {
            if this.window_may_close(window, cx) {
                window.remove_window();
            }
        }) {
            return false;
        }
        // A backup or a restore that runs: asked, then stopped, and its private files and unfinished backup are gone before the window is.
        if self.guard_backups(tstatic!("app_dialogs.closing_the_window_cancels_it"), window, cx, |this, window, cx| {
            if this.window_may_close(window, cx) {
                window.remove_window();
            }
        }) {
            return false;
        }
        let drafts = self.structure_draft_total(cx);
        let (title, body) = match (drafts, self.document_edits_open()) {
            (0, 0) => return true,
            (0, _) => (
                t!("app_dialogs.discard_the_document_edit").into_owned(),
                t!("app_dialogs.the_edited_document_has_not_been_2").into_owned(),
            ),
            (drafts, _) => (
                t!("app_dialogs.discard", p1 = structure_changes(drafts)).into_owned(),
                t!("app_dialogs.they_have_not_been_applied_closing").into_owned(),
            ),
        };
        self.open_discard_dialog(title, body, |_, window, _| window.remove_window(), window, cx);
        false
    }

    /// How many Mongo document editors hold text that was not saved.
    fn document_edits_open(&self) -> usize {
        self.tab_views
            .values()
            .filter(|view| view.mongo.document_edit.is_some())
            .count()
    }

    /// Quit: asks first when a table's Properties has structure changes that were not applied.
    /// `false`: nothing to ask, the caller quits.
    pub(super) fn request_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        // Open transactions first; quitting is asked for again once they ended.
        if self.guard_app_exit(t!("editor.consequence_quit"), window, cx, |this, window, cx| {
            if !this.request_quit(window, cx) {
                cx.quit();
            }
        }) {
            return true;
        }
        if self.guard_backups(tstatic!("app_dialogs.quitting_cancels_it"), window, cx, |this, window, cx| {
            if !this.request_quit(window, cx) {
                cx.quit();
            }
        }) {
            return true;
        }
        let drafts = self.structure_draft_total(cx);
        let (title, body) = match (drafts, self.document_edits_open()) {
            (0, 0) => return false,
            (0, _) => (
                t!("app_dialogs.discard_the_document_edit").into_owned(),
                t!("app_dialogs.the_edited_document_has_not_been").into_owned(),
            ),
            (drafts, _) => (
                t!("app_dialogs.discard", p1 = structure_changes(drafts)).into_owned(),
                t!("app_dialogs.they_have_not_been_applied_quitting").into_owned(),
            ),
        };
        self.open_discard_dialog(title, body, |_, _, cx| cx.quit(), window, cx);
        true
    }

    /// The user closes a tab: it keeps what "Reopen Closed Tab" needs to bring it back.
    pub(super) fn close_tab(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        // Taken before anything is torn down: the unsaved text and staged filters are the tab's.
        if let Some(closed_tab) = self.closed_tab_of(tab_id, cx) {
            let closed = &mut self.shell.closed_tabs;
            if closed.len() == CLOSED_TABS_KEPT {
                closed.pop_front();
            }
            closed.push_back(closed_tab);
        }
        self.close_tab_unremembered(tab_id, cx);
    }

    /// What "Reopen Closed Tab" needs to bring `tab_id` back; `None` for a tab with nothing to reopen
    /// (a source tab without its object, a text compare, a view that is already gone).
    fn closed_tab_of(&self, tab_id: u64, cx: &gpui::App) -> Option<ClosedTab> {
        if let Some(saved) = self.workspace.closed_snapshot(tab_id) {
            return Some(ClosedTab::Session(Box::new(saved)));
        }
        let tab = self.workspace.tab(tab_id)?;
        // `place`: where the view is set to, when it is not where the tab was opened.
        let utility = |place: Option<&Namespace>, object: String| match place {
            Some(place) => ClosedTab::Utility {
                kind: tab.kind,
                connection_id: place.connection.clone(),
                database: place.database.clone(),
                schema: Some(place.schema.clone()).filter(|schema| !schema.is_empty()),
                object,
            },
            None => ClosedTab::Utility { kind: tab.kind, connection_id: tab.connection_id.clone(), database: tab.database.clone(), schema: tab.schema.clone(), object },
        };
        Some(match tab.kind {
            // A run holds a read that is not resumed, and the dialog that starts it is where a new one is set up.
            TabKind::Welcome | TabKind::Query | TabKind::Connection | TabKind::Diagram | TabKind::Source | TabKind::DataDictionary => return None,
            TabKind::Results => ClosedTab::Results { owner: self.results_source(tab_id)? },
            TabKind::CellDetail => {
                let owner = self.cell_detail_source(tab_id)?;
                // A compare holds nothing to bring back: the panel comes back on its Value tab.
                let panel = match self.workspace.runtime(owner)?.cell_detail.tab {
                    CellDetailTab::Compare => CellDetailTab::Details,
                    panel => panel,
                };
                ClosedTab::CellDetail { owner, panel }
            }
            TabKind::Compare => {
                let state = self.compare_tabs.get(&tab_id)?;
                ClosedTab::Compare { connection_id: tab.connection_id.clone(), left: state.left.id.clone()?, right: state.right.id.clone()? }
            }
            TabKind::Import => utility(None, self.import_origin_of_tab(tab_id, cx).map(|origin| origin.object).unwrap_or_default()),
            TabKind::MockData => utility(None, self.mock_data_origin_of_tab(tab_id, cx)?.object),
            TabKind::Profile => utility(None, tab.collection.clone()),
            TabKind::FindData => utility(self.find_datas.get(&tab_id).and_then(|view| view.read(cx).namespace()), String::new()),
            // The statements ride along: the tab comes back fresh, on the same statements.
            TabKind::MultiRun => utility(None, tab.sql.clone()),
            TabKind::SchemaCompare => utility(self.schema_compares.get(&tab_id).map(|view| view.read(cx).source()), String::new()),
            TabKind::DataCompare => match self.data_compares.get(&tab_id).map(|view| view.read(cx).source()) {
                Some((source, table)) => utility(Some(source), table.to_owned()),
                None => utility(None, String::new()),
            },
            // The bucket is in the tab's `collection`.
            TabKind::GridFs | TabKind::Nats => utility(None, tab.collection.clone()),
            TabKind::Settings
            | TabKind::DriverManager
            | TabKind::Transfer
            | TabKind::SqlFile
            | TabKind::Backup
            | TabKind::Restore
            | TabKind::Accounts
            | TabKind::ProcessList
            | TabKind::Dashboard
            | TabKind::UserDashboard
            | TabKind::RedisSlowlog
            | TabKind::RedisPubSub
            | TabKind::ErrorLog
            | TabKind::History
            | TabKind::Tasks
            | TabKind::QueryBuilder => utility(None, String::new()),
        })
    }

    /// The app closes a tab the user did not (its object was dropped, its connection deleted, the
    /// start-up restore keeps only pinned ones): "Reopen Closed Tab" does not bring it back.
    pub(super) fn close_tab_unremembered(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        // A Results tab gives the results back; a query tab takes its Results tab or window along.
        self.results_tab_closing(tab_id, cx);
        self.error_log_tab_closing(tab_id, cx);
        self.history_tab_closing(tab_id, cx);
        self.tasks_tab_closing(tab_id);
        self.auto_refresh.tasks.remove(&tab_id);
        self.query_tasks.started_at.remove(&tab_id);
        self.query_tasks.stages.remove(&tab_id);
        self.query_tasks.tickers.remove(&tab_id);
        if self
            .shell
            .tab_bar
            .rename
            .as_ref()
            .is_some_and(|rename| rename.tab_id == tab_id)
        {
            self.shell.tab_bar.rename = None;
        }
        self.cancel_tab_query(tab_id, cx);
        self.release_driver_page(tab_id);
        // Its own session (manual commit mode) closes; the server rolls back what was open.
        self.tab_transaction_closed(tab_id);
        self.diagram_tab_removed(tab_id);
        if self
            .workspace
            .tab(tab_id)
            .is_some_and(|tab| tab.kind == TabKind::Settings)
        {
            // The draft goes with the tab.
            self.settings_ui.page = None;
            // The model list a closed Settings page asked for is not wanted any more.
            self.assistant_cancel_models_refresh();
        }
        self.settings_ui.saved_scripts.remove(&tab_id);
        self.workspace.close_tab(tab_id);
        self.editor_for_tab_removed(tab_id);
        self.aggregate_tab_removed(tab_id, cx);
        // The tab's whole result view (scroll, selection, find, editors) goes with it.
        self.tab_views.remove(&tab_id);
    }

    /// Whether "Reopen Closed Tab" has a tab to bring back: one whose connection (if it had one) still
    /// exists and that can be restored (a Results or Value tab needs its query tab to be open).
    pub(super) fn can_reopen_closed_tab(&self) -> bool {
        self.shell.closed_tabs.iter().any(|closed| {
            self.connection_exists(closed.connection_id())
                && match closed {
                    ClosedTab::Session(saved) => self.workspace.can_reopen(saved),
                    ClosedTab::Results { owner } | ClosedTab::CellDetail { owner, .. } => self.workspace.tab(*owner).is_some(),
                    ClosedTab::Utility { .. } | ClosedTab::Compare { .. } => true,
                }
        })
    }

    fn connection_exists(&self, connection_id: &str) -> bool {
        connection_id.is_empty() || self.saved_connections.iter().any(|connection| connection.matches_id(connection_id))
    }

    /// "Reopen Closed Tab": brings back the tab closed last, in the focused pane (or shows the open
    /// tab it would duplicate). A tab whose connection is gone is dropped and the one closed before
    /// it is tried. Nothing to reopen does nothing.
    pub(super) fn reopen_closed_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        while let Some(closed) = self.shell.closed_tabs.pop_back() {
            if !self.connection_exists(closed.connection_id()) {
                continue;
            }
            let reopened = match &closed {
                ClosedTab::Session(saved) => self.reopen_session_tab(saved, cx),
                ClosedTab::Utility { kind, connection_id, database, schema, object } => {
                    self.reopen_utility_tab(*kind, connection_id, database, schema.as_deref(), object, window, cx)
                }
                ClosedTab::Compare { left, right, .. } => {
                    let tabs = self.workspace.tabs().len();
                    self.open_ddl_compare(left.clone(), right.clone(), cx);
                    if self.workspace.tabs().len() > tabs { Reopened::Back } else { Reopened::Skipped }
                }
                ClosedTab::Results { owner } if self.results_movable(*owner) => {
                    self.set_results_place(*owner, results::placement::ResultsPlace::Tab, cx);
                    Reopened::Back
                }
                ClosedTab::CellDetail { owner, panel } if self.workspace.tab(*owner).is_some() => {
                    self.open_cell_detail_tab(*owner, *panel, cx);
                    Reopened::Back
                }
                ClosedTab::Results { .. } | ClosedTab::CellDetail { .. } => Reopened::Skipped,
            };
            match reopened {
                Reopened::Back => return,
                Reopened::Skipped => {}
                Reopened::Refused => {
                    self.shell.closed_tabs.push_back(closed);
                    return;
                }
            }
        }
    }

    fn reopen_session_tab(&mut self, saved: &crate::gpui_session::SessionTab, cx: &mut Context<Self>) -> Reopened {
        // Already open (the same file, Welcome, the same table...): that one, not a twin.
        if let Some(open) = self.workspace.open_twin(saved) {
            self.activate_tab_ui(open, cx);
            return Reopened::Back;
        }
        let Some(tab_id) = self.workspace.reopen_tab(saved) else {
            return Reopened::Skipped;
        };
        // The data comes from the server again, never from the rows the tab held. SQL typed
        // in an editor is not run: reopening must not execute a statement.
        if self.workspace.tab(tab_id).is_some_and(session_persist::is_data_tab) {
            self.run_tab_query_explicit(tab_id, cx);
        } else if saved.kind == "source" {
            self.ensure_source_loaded(tab_id, cx);
        }
        cx.notify();
        Reopened::Back
    }

    /// Opens a view the session leaves out again through the opener its menu uses: fresh, at its first
    /// step (a wizard has no file and runs nothing). The one open tab of a singleton (Settings...) or of
    /// a connection (its Process List...) is shown instead of a second.
    #[allow(clippy::too_many_arguments)]
    fn reopen_utility_tab(&mut self, kind: TabKind, connection: &str, database: &str, schema: Option<&str>, object: &str, window: &mut Window, cx: &mut Context<Self>) -> Reopened {
        use super::{backup::{BackupInit, Mode}, data_transfer::TransferInit, file_run::FileRunInit, structure_edit::apply::TableOrigin};
        let singleton = matches!(kind, TabKind::Settings | TabKind::DriverManager | TabKind::History | TabKind::Tasks | TabKind::ErrorLog);
        let per_connection = matches!(kind, TabKind::Accounts | TabKind::ProcessList | TabKind::Dashboard | TabKind::RedisSlowlog | TabKind::RedisPubSub);
        if let Some(open) = self.workspace.tabs().iter().find(|tab| tab.kind == kind && (singleton || (per_connection && tab.connection_id == connection))).map(|tab| tab.id) {
            self.activate_tab_ui(open, cx);
            return Reopened::Back;
        }
        let schema = schema.unwrap_or_default().to_owned();
        let namespace = Namespace { connection: connection.to_owned(), database: database.to_owned(), schema: schema.clone() };
        let origin = || TableOrigin { connection: connection.to_owned(), database: database.to_owned(), schema: schema.clone(), object: object.to_owned() };
        let tabs = self.workspace.tabs().len();
        match kind {
            TabKind::Settings => self.open_settings(window, cx),
            TabKind::DriverManager => self.open_driver_manager(cx),
            TabKind::History => self.open_query_history(None, window, cx),
            TabKind::Tasks => self.open_tasks(window, cx),
            // The place decides: its tab, or its window.
            TabKind::ErrorLog => self.open_error_log(None, window, cx),
            _ if singleton => {}
            TabKind::Accounts => self.open_accounts(connection, window, cx),
            TabKind::ProcessList => self.open_process_list(connection, window, cx),
            TabKind::Dashboard => self.open_dashboard(connection, window, cx),
            TabKind::GridFs => self.open_gridfs(&gridfs::BucketTarget { connection: connection.to_owned(), database: database.to_owned(), bucket: object.to_owned() }, gridfs::Start::Browse, window, cx),
            TabKind::RedisSlowlog => self.open_redis_slowlog(connection, window, cx),
            TabKind::RedisPubSub => self.open_redis_pubsub(connection, window, cx),
            TabKind::Nats => self.reopen_nats(connection, object, window, cx),
            // A view whose place was not known keeps only its connection: the first database it lists.
            TabKind::FindData | TabKind::SchemaCompare | TabKind::DataCompare => {
                let place = if database.is_empty() { self.file_run_target_of_connection(connection) } else { namespace };
                match kind {
                    TabKind::FindData => self.open_find_data(place, window, cx),
                    TabKind::SchemaCompare => self.open_schema_compare(place, None, window, cx),
                    _ => self.open_data_compare(place, object.to_owned(), window, cx),
                }
            }
            TabKind::MultiRun => self.reopen_multi_run(namespace, object.to_owned(), window, cx),
            TabKind::Import => self.open_import_data(origin(), window, cx),
            TabKind::MockData => self.open_mock_data(origin(), window, cx),
            TabKind::Transfer => self.open_data_transfer(TransferInit { source: namespace, tables: Vec::new(), all: false, to_file: false, query: None }, window, cx),
            TabKind::SqlFile => self.open_file_run(FileRunInit { target: namespace, path: None }, window, cx),
            TabKind::Backup | TabKind::Restore => {
                let mode = if kind == TabKind::Restore { Mode::Restore } else { Mode::Backup };
                self.open_backup(BackupInit { mode, target: namespace, tables: Vec::new(), archive: None }, window, cx)
            }
            TabKind::QueryBuilder => self.open_query_builder(namespace, None, window, cx),
            // Nothing is read until the user starts it.
            TabKind::Profile => {
                let id = NavigatorNodeId::Object { connection: connection.to_owned(), database: database.to_owned(), schema, object: object.to_owned() };
                match self.profile_target_of(&id) {
                    Some(target) => {
                        self.create_profile_tab(target, None, cx);
                    }
                    None => return Reopened::Skipped,
                }
            }
            TabKind::Welcome | TabKind::Query | TabKind::Connection | TabKind::Diagram | TabKind::Source | TabKind::DataDictionary | TabKind::Compare | TabKind::Results | TabKind::CellDetail | TabKind::UserDashboard => return Reopened::Skipped,
        }
        // An opener that refuses (the connection is not open) tells why and opens nothing.
        if singleton || self.workspace.tabs().len() > tabs { Reopened::Back } else { Reopened::Refused }
    }

    pub(super) fn finish_query_task(&mut self, tab_id: u64, run: crate::query::QueryRunId) {
        if self.query_tasks.registry.clear(tab_id, run) {
            self.query_tasks.tasks.remove(&tab_id);
            self.query_tasks.tickers.remove(&tab_id);
            self.driver_runtime.query_operations.remove(&tab_id);
        }
    }

    pub(super) fn finish_query_timing(&mut self, tab_id: u64, run: crate::query::QueryRunId) {
        let Some((started_run, started_at)) = self.query_tasks.started_at.remove(&tab_id) else {
            return;
        };
        if started_run != run {
            return;
        }
        if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
            runtime.last_query_ms =
                Some(started_at.elapsed().as_millis().min(u64::MAX as u128) as u64);
            // The stages belong to the run that ended; a run that measures none shows none.
            runtime.last_query_stages = None;
        }
    }

    /// The connection of `connection` opened: starts every run queued for it.
    /// A run of an older connect attempt, or one that is no longer the tab's
    /// live run, is dropped.
    pub(super) fn resume_pending_runs(&mut self, connection: &str, cx: &mut Context<Self>) {
        self.resume_waiting_sources(connection, cx);
        let tabs: Vec<u64> = self
            .query_tasks
            .pending_runs
            .iter()
            .filter_map(|(id, pending)| (pending.connection == connection).then_some(*id))
            .collect();
        for tab_id in tabs {
            let Some(pending) = self.query_tasks.pending_runs.remove(&tab_id) else {
                continue;
            };
            if self.sessions.generation(connection) != Some(pending.epoch) {
                self.fail_pending_run(
                    tab_id,
                    &pending,
                    tstatic!("app_dialogs.connection_changed_while_connecting"),
                    cx,
                );
                continue;
            }
            let PendingRun { run, kind, .. } = pending;
            match kind {
                PendingRunKind::MongoScript { sql, selection } => {
                    self.resume_pending_mongo_script(tab_id, connection, run, (sql, selection), cx);
                }
                PendingRunKind::Sql(request) => self.resume_pending_sql(run, request, cx),
            }
        }
    }

    /// The connect attempt `epoch` of `connection` failed or was replaced:
    /// every run queued on it fails with `reason`.
    pub(super) fn discard_pending_runs(
        &mut self,
        connection: &str,
        epoch: u64,
        reason: &str,
        cx: &mut Context<Self>,
    ) {
        self.fail_waiting_sources(connection, epoch, reason, cx);
        let tabs: Vec<u64> = self
            .query_tasks
            .pending_runs
            .iter()
            .filter_map(|(id, queued)| {
                (queued.connection == connection && queued.epoch == epoch).then_some(*id)
            })
            .collect();
        for tab_id in tabs {
            if let Some(pending) = self.query_tasks.pending_runs.remove(&tab_id) {
                self.fail_pending_run(tab_id, &pending, reason, cx);
            }
        }
    }

    fn fail_pending_run(
        &mut self,
        tab_id: u64,
        pending: &PendingRun,
        reason: &str,
        cx: &mut Context<Self>,
    ) {
        match pending.kind {
            PendingRunKind::MongoScript { .. } => self.fail_mongo_script(tab_id, reason, cx),
            PendingRunKind::Sql(_) => self.fail_pending_sql(tab_id, pending.run, reason, cx),
        }
    }

    /// How long the run `run` of `tab_id` has been going, in ms (read before the result is applied,
    /// which ends the timing).
    pub(super) fn query_elapsed_ms(&self, tab_id: u64, run: crate::query::QueryRunId) -> Option<i64> {
        self.query_tasks
            .started_at
            .get(&tab_id)
            .filter(|(started, _)| *started == run)
            .map(|(_, at)| at.elapsed().as_millis().min(i64::MAX as u128) as i64)
    }

    /// Records a SQL run that worked in the shared query history: the SQL text lands in the legacy
    /// `filter` column, matching how Swift history entries are keyed per connection context. The
    /// write happens off the UI thread; tests keep the entries in memory instead of touching the
    /// user's history database.
    pub(super) fn record_query_history(&mut self, run: &SqlRun, rows: i64, duration_ms: Option<i64>, cx: &mut Context<Self>) {
        self.record_sql_run(run, rows, duration_ms, None, cx);
    }

    /// Records a SQL run that failed, with its error (masked of secrets, clipped).
    pub(super) fn record_query_failure(&mut self, run: &SqlRun, error: &str, duration_ms: Option<i64>, cx: &mut Context<Self>) {
        self.record_sql_run(run, 0, duration_ms, Some(super::history::clip_error(error)), cx);
    }

    fn record_sql_run(&mut self, run: &SqlRun, rows: i64, duration_ms: Option<i64>, error: Option<String>, cx: &mut Context<Self>) {
        let kind = if matches!(run.kind, RunKind::RedisCommand) {
            // A read or a change of data, like any other run (Redis is told apart by connection).
            super::history::redis_kind(&run.sql)
        } else {
            engine_storage::history::classify_sql(&run.sql)
        };
        self.record_history(
            super::history::Recorded {
                connection: run.connection.clone(),
                database: run.database.clone(),
                collection: run.collection.clone(),
                statement: run.sql.clone(),
                limit: run.limit,
                rows,
                duration_ms,
                error,
                kind,
            },
            cx,
        );
    }

    /// A new run of `tab_id` replaces the one still running: the live run is cancelled through the
    /// normal cancel path (its driver operation off the UI thread) and, no longer the tab's live run,
    /// its late result is dropped. Call it right before a run begins, once nothing refuses the run.
    pub(super) fn supersede_live_run(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if self.workspace.runtime(tab_id).is_some_and(|runtime| !runtime.query.can_run()) {
            self.cancel_tab_query(tab_id, cx);
        }
    }

    pub(super) fn cancel_tab_query(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        // The timer of the run's elapsed time ends with it.
        self.query_tasks.tickers.remove(&tab_id);
        // A MongoDB shell script waiting for its plugin is forgotten; a running one is stopped.
        self.stop_shell_run(tab_id, cx);
        if self.query_tasks.pending_runs.remove(&tab_id).is_some() {
            if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
                runtime.cancel_sql_run();
            }
            cx.notify();
            return;
        }
        if self.scenario_ui.service.is_some() {
            if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
                runtime.cancel_sql_run();
            }
            self.query_tasks.tasks.remove(&tab_id);
            self.query_tasks.registry.remove_tab(tab_id);
            self.query_tasks.started_at.remove(&tab_id);
            cx.notify();
            return;
        }
        if self.workspace.tab(tab_id).is_none() {
            self.query_tasks.tasks.remove(&tab_id);
            self.query_tasks.registry.remove_tab(tab_id);
            return;
        }
        let applying = self.workspace.runtime(tab_id).is_some_and(|runtime| {
            runtime.sql_apply_running
                || runtime.mongo.commit_status == crate::mongo_result::MongoCommitStatus::Running
        });
        // The statement on its way, read before the cancel forgets it.
        let sending = self.workspace.runtime(tab_id).and_then(|runtime| {
            runtime.script_run.as_ref().and_then(crate::script_run::ScriptRun::running_sql).map(str::to_owned).or_else(|| runtime.pending_sql.clone())
        });
        // A script keeps what it produced: the statement running is cancelled, the rest skipped.
        let script = self.cancel_script(tab_id);
        let run = self
            .workspace
            .runtime_mut(tab_id)
            .and_then(crate::workspace::TabRuntime::cancel_sql_run);
        self.query_tasks.tasks.remove(&tab_id);
        self.query_tasks.registry.remove_tab(tab_id);
        let driver_operation = self.driver_runtime.query_operations.remove(&tab_id);

        let Some(_run) = run else {
            // A staged-changes Apply holds a driver operation but no query run;
            // cancelling it ends as `SqlApplyError::Cancelled`.
            if let (true, Some(operation)) = (applying, driver_operation) {
                cancel_driver_operation(operation, cx);
            }
            return;
        };
        // A run is cancelled through its host-allocated operation.
        if let Some(operation) = driver_operation {
            cancel_driver_operation(operation, cx);
            if let Some(sql) = sending {
                self.warn_cancelled_kafka_change(tab_id, &sql, cx);
            }
        }
        self.tx_run_cancelled(tab_id, cx);
        if let Some(script) = script {
            self.land_script(tab_id, None, script, cx);
        }
    }

    /// Cancels the active tab's in-flight run without affecting other tabs.
    #[cfg(test)]
    pub(super) fn cancel_active_tab_query(&mut self, cx: &mut Context<Self>) {
        // A Results tab cancels the run of the query tab it shows.
        let Some(tab_id) = self.active_results_tab() else {
            return;
        };
        self.cancel_tab_query(tab_id, cx);
        cx.notify();
    }

    #[cfg(test)]
    pub(super) fn next_query_page(&mut self, cx: &mut Context<Self>) {
        if let Some(tab_id) = self.workspace.active_tab().map(|tab| tab.id) {
            self.page_tab_query(tab_id, true, cx);
        }
    }

    #[cfg(test)]
    pub(super) fn previous_query_page(&mut self, cx: &mut Context<Self>) {
        if let Some(tab_id) = self.workspace.active_tab().map(|tab| tab.id) {
            self.page_tab_query(tab_id, false, cx);
        }
    }

    /// Moves the tab's result one page. A SQL tab re-sends exactly the
    /// statement on screen (`last_executed_query`, never the editor text, which
    /// may hold anything typed since) for the neighbouring page; with no
    /// executed statement there is nothing to page. Mongo tabs and the scenario
    /// fixture keep their own query state and re-run through the common path.
    pub(super) fn page_tab_query(&mut self, tab_id: u64, forward: bool, cx: &mut Context<Self>) {
        // The page that is already loading: the same click (or key) again would only restart it.
        // The other direction replaces the run.
        if self.query_tasks.paging_direction(tab_id) == Some(forward) {
            return;
        }
        self.page_tab_query_inner(tab_id, forward, cx);
        if let Some((run, _)) = self.query_tasks.started_at.get(&tab_id) {
            self.query_tasks.paging.insert(tab_id, (*run, forward));
        }
    }

    fn page_tab_query_inner(&mut self, tab_id: u64, forward: bool, cx: &mut Context<Self>) {
        if self.refuse_while_editing_mongo_document(tab_id, cx) {
            return;
        }
        let Some(tab) = self.workspace.tab(tab_id) else {
            return;
        };
        if tab.query_mode.is_mongo() || self.scenario_ui.service.is_some() {
            let moved = self
                .workspace
                .runtime_mut(tab_id)
                .map(|runtime| {
                    if forward {
                        runtime.pagination.next()
                    } else {
                        runtime.pagination.previous()
                    }
                })
                .unwrap_or(false);
            if moved {
                self.run_tab_query(tab_id, cx);
            }
            return;
        }
        let Some((sql, page)) = self.workspace.runtime(tab_id).and_then(|runtime| {
            let page = if forward {
                runtime.pagination.next_page()
            } else {
                runtime.pagination.previous_page()
            };
            let sql = runtime
                .last_executed_query
                .clone()
                .filter(|sql| !sql.is_empty());
            Some((sql?, page?))
        }) else {
            return;
        };
        if self.refuse_run_over_staged_changes(tab_id, cx) {
            return;
        }
        self.run_sql(tab_id, sql, Some(page), cx);
    }

    /// Re-runs the tab's result on screen: footer Refresh, a Limit change, the
    /// refresh after Apply, auto-refresh. A SQL editor tab re-sends the
    /// statement that produced the rows (`last_executed_query`), never the
    /// editor text, which may hold anything typed since; with nothing executed
    /// there is nothing to re-run. `restart` fetches the first page instead of
    /// the shown one. Table-data, Mongo and scenario tabs build their own
    /// statement and re-run through `run_tab_query`.
    pub(super) fn rerun_shown_result(
        &mut self,
        tab_id: u64,
        restart: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.workspace.tab(tab_id) else {
            return;
        };
        // Whatever asks (Cmd+R, the context menu, an edit, auto refresh): the script behind a shell
        // result is only ever run again by Run, which asks again where the connection wants it.
        if self.shell_view(tab_id).is_some() {
            return;
        }
        // A Redis key tab re-reads the key it shows, also while its first read is still running.
        if tab.query_mode.is_mongo()
            || tab.query_mode.is_table_data()
            || tab.query_mode.is_redis_key()
            || self.scenario_ui.service.is_some()
        {
            self.run_tab_query(tab_id, cx);
            return;
        }
        let Some((sql, page)) = self.workspace.runtime(tab_id).and_then(|runtime| {
            // A first run that has not landed yet is the statement on its way to the screen.
            let sql = runtime
                .last_executed_query
                .clone()
                .or_else(|| runtime.pending_sql.clone())
                .filter(|sql| !sql.is_empty())?;
            Some((
                sql,
                if restart {
                    0
                } else {
                    runtime.pagination.page()
                },
            ))
        }) else {
            return;
        };
        if self.refuse_run_over_staged_changes(tab_id, cx) {
            return;
        }
        self.run_sql(tab_id, sql, Some(page), cx);
    }

    /// The unsorted statement behind the rows on screen: the base of an active
    /// context-menu sort, else the last executed statement.
    pub(super) fn shown_sql_base(&self, tab_id: u64) -> Option<String> {
        let runtime = self.workspace.runtime(tab_id)?;
        runtime
            .context_sql_sort
            .as_ref()
            .map(|sort| sort.base.clone())
            .or_else(|| runtime.last_executed_query.clone())
            .filter(|sql| !sql.is_empty())
    }

    /// A tab with staged SQL changes does not run another query over them
    /// (the new result would replace the rows they were staged on). `true`
    /// when the run was refused.
    pub(super) fn refuse_run_over_staged_changes(
        &mut self,
        tab_id: u64,
        cx: &mut Context<Self>,
    ) -> bool {
        let staged = self.workspace.tab(tab_id).is_some_and(|tab| {
            !tab.query_mode.is_mongo_find() && self.workspace.tab_has_staged_changes(tab.id)
        });
        if staged {
            self.view_mut(tab_id).detail_ui.error =
                Some(t!("app_dialogs.apply_or_discard_staged_sql_changes").into());
            cx.notify();
        }
        staged
    }

    /// Runs the active tab's SQL (Run button, palette, Cmd+Enter).
    /// A Results tab runs the query tab whose results it shows.
    pub(super) fn run_active_tab_query(&mut self, cx: &mut Context<Self>) {
        if let Some(tab_id) = self.active_results_tab() {
            self.run_tab_query_explicit(tab_id, cx);
        }
    }

    /// Runs `tab_id` because the user asked for it (Run, Cmd+Enter, a history
    /// entry): a script tab runs its editor text, a shell script included.
    pub(super) fn run_tab_query_explicit(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        self.run_tab_query_as(tab_id, true, None, cx);
    }

    /// Runs `tab_id` as its own Run button does: an aggregate tab validates its pipeline and asks
    /// before a write (`$out` / `$merge`); every other tab runs its editor text. For the places
    /// that run a tab without its editor header: the empty result state, a results window, Cmd+Enter.
    pub(super) fn run_tab_as_its_run_button(&mut self, tab_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if self.workspace.tab(tab_id).is_some_and(|tab| tab.query_mode.is_mongo_aggregate()) {
            self.run_aggregate(tab_id, window, cx);
        } else {
            self.run_tab_query_explicit(tab_id, cx);
        }
    }

    /// Run Script / Run Selection / Run From Cursor on the active tab when it is an SQL or Mongo script editor:
    /// the Run path with `span` instead of the "Run executes" setting. Elsewhere it does nothing.
    pub(super) fn run_active_tab_span(&mut self, span: RunSpan, cx: &mut Context<Self>) {
        let Some(tab_id) = self
            .active_results_tab()
            .and_then(|id| self.workspace.tab(id))
            .filter(|tab| super::assistant::is_sql_editor(tab) || tab.query_mode.is_mongo_script())
            .map(|tab| tab.id)
        else {
            return;
        };
        self.run_tab_span(tab_id, span, cx);
    }

    /// The Run menu of an editor header: `span` of the editor of `tab_id`, however Run is set.
    pub(super) fn run_tab_span(&mut self, tab_id: u64, span: RunSpan, cx: &mut Context<Self>) {
        self.run_tab_query_as(tab_id, true, Some(span), cx);
    }

    /// Re-runs `tab_id`'s result: paging, Refresh, a Limit change, a staged
    /// edit's reload, a reconnect. A script tab re-runs only the read that is on
    /// screen, never the editor text and never a shell script.
    pub(super) fn run_tab_query(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        self.run_tab_query_as(tab_id, false, None, cx);
    }

    /// Runs `tab_id`'s SQL. Falls back to the smoke demo when the tab has no
    /// connection bound (the Welcome/standalone tabs).
    fn run_tab_query_as(&mut self, tab_id: u64, explicit: bool, span: Option<RunSpan>, cx: &mut Context<Self>) {
        if self.refuse_while_editing_mongo_document(tab_id, cx)
            || self.refuse_run_over_staged_changes(tab_id, cx)
        {
            return;
        }
        // A Redis key tab re-reads the key it shows (page, refresh, after an edit).
        if self.scenario_ui.service.is_none() {
            if let Some(key_raw) = self
                .workspace
                .tab(tab_id)
                .filter(|tab| tab.query_mode.is_redis_key())
                .map(|tab| tab.collection.clone())
            {
                self.run_sql(tab_id, key_raw, None, cx);
                return;
            }
        }
        if self
            .workspace
            .tab(tab_id)
            .is_some_and(|tab| tab.query_mode.is_mongo_script())
        {
            if explicit {
                match span {
                    Some(RunSpan::FromCursor) => self.run_mongo_script_from_cursor(tab_id, cx),
                    Some(RunSpan::Selection) => self.run_script_selection(tab_id, cx),
                    Some(RunSpan::Script) => self.run_mongo_script_tab(tab_id, cx),
                    None => match self.mongo_in_run_scope(tab_id, cx) {
                        Some(part) => self.run_mongo_script_text(tab_id, part, cx),
                        None => self.run_mongo_script_tab(tab_id, cx),
                    },
                }
            } else {
                self.rerun_mongo_script_tab(tab_id, cx);
            }
            return;
        }
        // Paging / Refresh of an Aggregate tab re-run its pipeline; the Run
        // button itself goes through `run_aggregate` (validation, confirm).
        if self
            .workspace
            .tab(tab_id)
            .is_some_and(|tab| tab.query_mode.is_mongo_aggregate())
        {
            self.rerun_aggregate_page(tab_id, cx);
            return;
        }
        // `sqlTable` tabs build their statement from WHERE / ORDER BY; an
        // invalid fragment is reported in the bar and nothing runs.
        let table_sql = match self
            .workspace
            .tab(tab_id)
            .filter(|tab| tab.query_mode.is_table_data())
            .map(|tab| self.sql_table_statement(tab))
        {
            Some(Err(error)) => {
                if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
                    runtime.sql_table.error = Some(error);
                }
                cx.notify();
                return;
            }
            Some(Ok(sql)) => {
                if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
                    runtime.sql_table.error = None;
                }
                Some(sql)
            }
            None => None,
        };
        if self.scenario_ui.service.is_some() {
            self.run_scenario_query(tab_id, cx);
            return;
        }
        let Some(tab) = self.workspace.tab(tab_id) else {
            return;
        };
        let tab_connection = tab.connection_id.clone();
        let tab_sql = tab.sql.clone();
        let tab_database = tab.database.clone();
        let tab_collection = tab.collection.clone();

        if tab.query_mode.is_mongo_find() {
            let (tab_filter, tab_sort, tab_project) = self
                .workspace
                .runtime(tab_id)
                .map(|runtime| runtime.mongo.find_texts())
                .unwrap_or_else(|| ("{}".into(), r#"{"_id":1}"#.into(), String::new()));
            self.run_active_mongo_query(
                tab_id,
                tab_connection,
                tab_database,
                tab_collection,
                tab_filter,
                tab_sort,
                tab_project,
                None,
                None,
                cx,
            );
            return;
        }

        // An empty editor has nothing to run.
        if table_sql.is_none() && tab_sql.trim().is_empty() {
            return;
        }
        // SQL the user typed, as opposed to a table-data tab's own statement.
        let typed_in_editor = table_sql.is_none();
        let sorted = self
            .workspace
            .runtime(tab_id)
            .and_then(|runtime| runtime.context_sql_sort.as_ref())
            .filter(|sort| sort.base == tab_sql)
            .map(|sort| sort.sorted.clone());
        let (sql, from_scope) = match (table_sql, sorted) {
            (Some(table_sql), _) => (table_sql, false),
            (None, Some(sorted)) if span.is_none() => (sorted, false),
            (None, _) => (self.sql_in_run_scope(tab_id, tab_sql, span, cx), true),
        };
        // The text the user typed may have `:name` / `${name}` parameters: ask for them first.
        if typed_in_editor && from_scope && self.prompt_parameters(tab_id, &sql, AfterParams::Run, cx) {
            return;
        }
        self.run_typed_sql(tab_id, sql, typed_in_editor, cx);
    }

    /// `sql` is the editor's text with its parameters bound. Statements typed in the editor honour
    /// the connection type: refused on a read-only connection, confirmed first on a production
    /// one.
    pub(super) fn run_typed_sql(&mut self, tab_id: u64, sql: String, typed_in_editor: bool, cx: &mut Context<Self>) {
        // Another run: nothing the last confirmation read is handed on.
        self.drop_preview_handoff();
        // One console request is judged and run without the `;` that ended it.
        let sql = match self.search_console_ranges(tab_id, &sql) {
            Some(ranges) if typed_in_editor && ranges.len() == 1 => sql[ranges[0].clone()].to_owned(),
            _ => sql,
        };
        if typed_in_editor && self.gate_editor_statement(tab_id, &sql, cx) {
            return;
        }
        if typed_in_editor {
            self.run_editor_sql(tab_id, sql, cx);
        } else {
            self.run_sql(tab_id, sql, None, cx);
        }
    }

    /// The part of the editor's script that Run executes (the "Run executes"
    /// setting). A selection wins unless the setting says the whole script;
    /// without one, the statement at the cursor or the whole script.
    ///
    /// A `span` a shortcut asked for wins over the setting (and over what is selected): the
    /// whole script, or the statements from the one at the cursor on.
    pub(super) fn sql_in_run_scope(&self, tab_id: u64, script: String, span: Option<RunSpan>, cx: &gpui::App) -> String {
        use crate::settings::RunScope;
        match span {
            Some(RunSpan::Script) => return script,
            Some(RunSpan::Selection) => {
                let Some(editor) = self.query_editors.by_tab.get(&tab_id) else {
                    return script;
                };
                let (selection, cursor) = {
                    let state = editor.read(cx);
                    (state.selected_value().to_string(), state.cursor())
                };
                if !selection.trim().is_empty() {
                    return selection;
                }
                return self.statement_at_in(tab_id, &script, cursor).map_or(script.clone(), |range| script[range].to_string());
            }
            Some(RunSpan::FromCursor) => {
                let cursor = self.query_editors.by_tab.get(&tab_id).map_or(0, |editor| editor.read(cx).cursor());
                return self.statement_at_in(tab_id, &script, cursor).map_or(script.clone(), |range| script[range.start..].to_string());
            }
            None => {}
        }
        let scope = self.settings.editor.run_scope;
        if scope == RunScope::All {
            return script;
        }
        let Some(editor) = self.query_editors.by_tab.get(&tab_id) else {
            return script;
        };
        let (selection, cursor) = {
            let state = editor.read(cx);
            (state.selected_value().to_string(), state.cursor())
        };
        if !selection.trim().is_empty() {
            return selection;
        }
        // A Redis console runs one command per line: the line at the cursor.
        if self
            .workspace
            .tab(tab_id)
            .is_some_and(|tab| tab.query_mode.is_redis_command())
        {
            return crate::redis::line_at(&script, cursor).unwrap_or(script);
        }
        match scope {
            RunScope::Current => self.statement_at_in(tab_id, &script, cursor).map_or(script.clone(), |range| script[range].to_string()),
            RunScope::Selection | RunScope::All => script,
        }
    }

    /// The part of a MongoDB script tab's editor that Run executes, by the same "Run executes"
    /// setting as SQL: a selection wins unless the setting says the whole script, and without one
    /// the statement at the cursor or the whole script. `None`: the whole script.
    fn mongo_in_run_scope(&self, tab_id: u64, cx: &gpui::App) -> Option<String> {
        use crate::settings::RunScope;
        let scope = self.settings.editor.run_scope;
        if scope == RunScope::All {
            return None;
        }
        let state = self.query_editors.by_tab.get(&tab_id)?.read(cx);
        let selection = state.selected_value().to_string();
        if !selection.trim().is_empty() {
            return Some(selection);
        }
        match scope {
            RunScope::Current => {
                let text = state.value().to_string();
                crate::mongo_script::statement_at(&text, state.cursor()).map(|range| text[range].to_string())
            }
            RunScope::Selection | RunScope::All => None,
        }
    }

    /// Starts `sql` on the tab's driver as a new run. `page` is the page to
    /// fetch; `None` (an editor run) keeps the shown page for the statement on
    /// screen and starts any other statement from its first page. The shown
    /// page and statement change only when the result lands.
    pub(super) fn run_sql(
        &mut self,
        tab_id: u64,
        sql: String,
        page: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        self.start_sql_run(tab_id, sql, page, None, cx);
    }

    /// Whether a run of `tab_id` is sent with `payload.read_only`, so the driver refuses a write
    /// (capability `query.read_only`), behind the app's own checks: on a read-only connection,
    /// and for a query an AI agent asked the app to run (see `channel_show_query`) while the tab
    /// still holds exactly that text, on any connection; never to a driver known to lack it.
    pub(super) fn run_is_read_only(&self, tab_id: u64, kind: RunKind, connection: &str) -> bool {
        if !matches!(kind, RunKind::Sql | RunKind::Explain(_)) {
            return false;
        }
        let from_agent = kind == RunKind::Sql
            && self
                .workspace
                .runtime(tab_id)
                .zip(self.workspace.tab(tab_id))
                .is_some_and(|(runtime, tab)| runtime.agent_read_only_text.as_deref() == Some(tab.sql.as_str()));
        // A read-only connection also has the driver refuse writes (its server-side read-only run),
        // for a driver that advertises it. A driver that does not (Trino) is never sent `read_only`,
        // as the MCP tools do: its agent reads are judged by the classifier and the blocked functions.
        (from_agent || self.effective_for(connection).read_only) && !self.explain_driver_lacks_read_only(tab_id)
    }

    /// `run_sql`, or an Explain run (`explain`) of an EXPLAIN statement: the same driver route,
    /// session, cancel and failure handling, but one unpaged read that never touches the tab's
    /// result rows, pagination or last executed statement.
    pub(super) fn start_sql_run(
        &mut self,
        tab_id: u64,
        sql: String,
        page: Option<u64>,
        explain: Option<drivers::ExplainRun>,
        cx: &mut Context<Self>,
    ) {
        self.start_run(tab_id, sql, page, explain, None, cx);
    }

    /// `start_sql_run`, or the run of a script: `script` is its statements, `sql` the first of
    /// them. A script is one run of the tab that sends its statements one after the other (see
    /// `script_run`).
    pub(super) fn start_run(
        &mut self,
        tab_id: u64,
        sql: String,
        page: Option<u64>,
        explain: Option<drivers::ExplainRun>,
        script: Option<Vec<crate::script_run::PlannedStatement>>,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.workspace.tab(tab_id) else {
            self.drop_preview_handoff();
            return;
        };
        let tab_connection = tab.connection_id.clone();
        let tab_collection = tab.collection.clone();
        let database = tab.database.clone();
        let schema = tab.schema.clone();
        let limit = if explain.is_some() {
            drivers::EXPLAIN_ROW_LIMIT
        } else {
            tab.output_limit
        };
        let run_kind = explain.map_or_else(|| RunKind::of_tab(tab), RunKind::Explain);
        // The UI scenario answers Redis from its fixture server (after the gate).
        if self.scenario_ui.service.is_some() && tab.query_mode.is_redis() {
            let tab = tab.clone();
            self.run_scenario_redis(tab, false, cx);
            self.drop_preview_handoff();
            return;
        }
        // A dropped session keeps its dead handle until released; do it before
        // this run begins, because releasing cancels the connection's runs.
        if matches!(
            self.sessions.status(&tab_connection),
            ConnectionStatus::Failed(_)
        ) && self.driver_runtime.sessions.contains_key(&tab_connection)
        {
            self.release_dead_session(&tab_connection, cx);
        }
        // Staged Mongo changes refuse the run before anything is replaced.
        if self.workspace.runtime(tab_id).is_none_or(|runtime| runtime.mongo.has_pending_mutations()) {
            self.driver_runtime.preview_handoff = None;
            return;
        }
        self.supersede_live_run(tab_id, cx);
        let (run, offset) = {
            let Some(runtime) = self.workspace.runtime_mut(tab_id) else {
                self.driver_runtime.preview_handoff = None;
                return;
            };
            let Some(run) = runtime.query.begin() else {
                self.driver_runtime.preview_handoff = None;
                return;
            };
            // A different statement starts from its first page: a driver
            // refuses `offset > 0` for anything but a pageable read.
            let page = page.unwrap_or_else(|| {
                if runtime.last_executed_query.as_deref() == Some(sql.as_str()) {
                    runtime.pagination.page()
                } else {
                    0
                }
            });
            if explain.is_none() && script.is_none() {
                runtime.pagination.begin_page(page);
                runtime.pending_sql = Some(sql.clone());
            }
            // The run's state says what it ran and where ("Fix" sends this with the failure).
            runtime.query.describe(
                run,
                crate::query::RunContext {
                    sql: sql.clone(),
                    connection: tab_connection.clone(),
                    database: database.clone(),
                    schema,
                },
            );
            (run, if explain.is_some() || script.is_some() { 0 } else { runtime.pagination.offset_of(page) })
        };
        let reason = if tab_connection.is_empty() {
            Some(t!("app_dialogs.this_tab_has_no_connection_open_a").into_owned())
        } else if !self
            .saved_connections
            .iter()
            .any(|saved| saved.matches_id(&tab_connection))
        {
            Some(t!("app_dialogs.saved_connection_not_found").into_owned())
        } else {
            None
        };
        if let Some(reason) = reason {
            self.fail_pending_sql(tab_id, run, &reason, cx);
            self.drop_preview_handoff();
            return;
        }
        let read_only = self.run_is_read_only(tab_id, run_kind, &tab_connection);
        let request = SqlRun {
            tab_id,
            kind: run_kind,
            connection: tab_connection,
            sql,
            database,
            collection: tab_collection,
            limit,
            offset,
            confirmed: script.as_ref().and_then(|plan| plan.first()).is_some_and(|first| first.confirmed),
            read_only,
        };
        if let Some(plan) = script {
            self.begin_script(run, &request, plan);
        }
        // A connection that never opened, or whose session dropped, opens
        // first and runs once it is up. A session the computer slept under counts as dropped.
        self.reopen_if_stale(&request.connection);
        let needs_connect = !self
            .driver_runtime
            .sessions
            .contains_key(&request.connection)
            || matches!(
                self.sessions.status(&request.connection),
                ConnectionStatus::Failed(_)
            );
        if needs_connect {
            self.connect_then_run_sql(run, request, cx);
        } else {
            // A table opens with its columns loading beside its first query (the filter builder offers them at once).
            self.start_table_structure(tab_id, cx);
            self.start_driver_sql_run(run, request, cx);
        }
    }

    pub(super) fn cancel_auto_refresh_for_connection(&mut self, connection_id: &str) {
        for tab_id in self
            .workspace
            .tabs()
            .iter()
            .filter(|tab| tab.connection_id == connection_id)
            .map(|tab| tab.id)
            .collect::<Vec<_>>()
        {
            self.auto_refresh.tasks.remove(&tab_id);
        }
    }

    fn tab_is_connected(&self, tab_id: u64) -> bool {
        let Some(tab) = self.workspace.tabs().iter().find(|tab| tab.id == tab_id) else {
            return false;
        };
        tab.connection_id.is_empty()
            || self
                .driver_runtime
                .sessions
                .contains_key(&tab.connection_id)
            || self.sessions.is_connected(&tab.connection_id)
    }

    pub(super) fn ensure_auto_refresh_task(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if self.auto_refresh.tasks.contains_key(&tab_id) {
            return;
        }
        let Some(seconds) = self.workspace.auto_refresh_seconds(tab_id) else {
            return;
        };
        let interval = crate::auto_refresh::interval_duration(seconds);
        let task = cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(interval).await;
            if this
                .update(cx, |this, cx| this.auto_refresh_tick(tab_id, cx))
                .is_err()
            {
                break;
            }
        });
        self.auto_refresh.tasks.insert(tab_id, task);
    }

    pub(super) fn ensure_auto_refresh_for_connection(
        &mut self,
        connection_id: &str,
        cx: &mut Context<Self>,
    ) {
        for tab_id in self
            .workspace
            .tabs()
            .iter()
            .filter(|tab| tab.connection_id == connection_id)
            .map(|tab| tab.id)
            .collect::<Vec<_>>()
        {
            self.ensure_auto_refresh_task(tab_id, cx);
        }
    }

    fn auto_refresh_tick(&mut self, tab_id: u64, cx: &mut Context<Self>) -> bool {
        let Some(_tab) = self.workspace.tabs().iter().find(|tab| tab.id == tab_id) else {
            self.auto_refresh.tasks.remove(&tab_id);
            return false;
        };
        let active = self.workspace.active_tab().map(|active| active.id) == Some(tab_id);
        let connected = self.tab_is_connected(tab_id);
        let view = self.view(tab_id);
        let draft_active = view.grid_ui.inline_edit.is_some()
            || view.detail_ui.edit.is_some()
            || view.mongo.document_edit.is_some();
        let read_only_query = self
            .workspace
            .tabs()
            .iter()
            .find(|tab| tab.id == tab_id)
            .is_some_and(|tab| tab.query_mode.is_mongo_find());
        let Some(runtime) = self.workspace.runtime(tab_id) else {
            return false;
        };
        let query_editor_draft = self
            .mongo_ui
            .filter_editors
            .get(&tab_id)
            .is_some_and(|editor| editor.read(cx).value().as_ref() != runtime.mongo.filter)
            || self
                .mongo_ui
                .sort_editors
                .get(&tab_id)
                .is_some_and(|editor| editor.read(cx).value().as_ref() != runtime.mongo.sort)
            || runtime.mongo.projection_draft_columns != runtime.mongo.projection_columns;
        let query_is_unchanged =
            runtime.last_executed_query.as_deref() == Some(mongo_query_signature(runtime).as_str());
        let eligible = crate::auto_refresh::is_eligible(
            runtime.auto_refresh_seconds,
            active,
            connected,
            !runtime.query.can_run(),
            runtime.has_staged_changes(),
            runtime.mongo.has_pending_mutations(),
            draft_active || query_editor_draft || !query_is_unchanged,
            read_only_query,
        );
        if eligible {
            self.rerun_shown_result(tab_id, false, cx);
        }
        true
    }

    pub(super) fn set_auto_refresh_interval(
        &mut self,
        tab_id: u64,
        seconds: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        if !self.workspace.set_auto_refresh_seconds(tab_id, seconds) {
            return;
        }
        self.auto_refresh.tasks.remove(&tab_id);
        if seconds.is_some() {
            self.ensure_auto_refresh_task(tab_id, cx);
        }
        cx.notify();
    }

    pub(super) fn open_auto_refresh_custom_dialog(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("editor.auto_refresh_seconds"))
                .default_value(
                    self.workspace
                        .auto_refresh_seconds(tab_id)
                        .unwrap_or(5)
                        .to_string(),
                )
        });
        let root = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let input = input.clone();
            let root = root.clone();
            dialog
                .width(px(360.0))
                .title(t!("editor.auto_refresh_title"))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(div().debug_selector(|| "auto-refresh-seconds".into()).child(Input::new(&input).appearance(true)))
                        .child(
                            div()
                                .text_size(px(10.0))
                                .text_color(theme::text_muted())
                                .child(t!("editor.auto_refresh_hint")),
                        ),
                )
                .button_props(
                    gpui_component::dialog::DialogButtonProps::default().ok_text(t!("editor.apply")),
                )
                .confirm()
                .footer(
                    gpui_component::dialog::DialogFooter::new()
                        .child(
                            div().debug_selector(|| "auto-refresh-custom-cancel".into()).child(
                                gpui_component::dialog::DialogClose::new()
                                    .trigger(|button| button.label(t!("common.cancel"))),
                            ),
                        )
                        .child(
                            div().debug_selector(|| "auto-refresh-custom-apply".into()).child(
                                gpui_component::dialog::DialogAction::new().child(
                                    Button::new("apply").label(t!("editor.apply")).primary(),
                                ),
                            ),
                        ),
                )
                .on_ok(move |_, window, cx| {
                    let value = input.read(cx).value().to_string();
                    match crate::auto_refresh::parse_custom_seconds(&value) {
                        Ok(seconds) => {
                            let _ = root.update(cx, |this, cx| {
                                this.set_auto_refresh_interval(tab_id, Some(seconds), cx);
                            });
                            true
                        }
                        Err(error) => {
                            window.open_alert_dialog(cx, move |dialog, _, _| {
                                dialog
                                    .title(t!("editor.auto_refresh_invalid"))
                                    .child(auto_refresh_error_text(&error))
                            });
                            false
                        }
                    }
                })
        });
    }
}

/// Why a custom auto-refresh interval is refused, in the interface language.
fn auto_refresh_error_text(error: &crate::auto_refresh::IntervalError) -> String {
    use crate::auto_refresh::IntervalError;
    match error {
        IntervalError::Empty => t!("editor.interval_empty"),
        IntervalError::NotAnInteger => t!("editor.interval_not_integer"),
        IntervalError::Zero => t!("editor.interval_zero"),
        IntervalError::TooLarge => t!("editor.interval_too_large"),
    }
    .into_owned()
}

/// "1 pending structure change", "3 pending structure changes".
fn structure_changes(count: usize) -> String {
    t!("app_dialogs.pending_structure_change", p1 = crate::i18n::inflect(count, "", "s"), count = count).into_owned()
}

/// The first line of a statement, for the strip.
fn model_first_line(statement: &str) -> String {
    statement.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or_default().to_owned()
}
