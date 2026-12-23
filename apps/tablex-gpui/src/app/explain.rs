//! Explain in the SQL editor: the toolbar button (with Explain Analyze in its menu), the keyboard
//! shortcut and the palette entries all end up in [`AppRoot::explain_tab_query`].
//!
//! The statement is picked as Run picks it (the selection, else the statement under the cursor,
//! else the whole editor), built by `engine_plan::explain_sql` (which refuses what cannot be
//! explained: shown as the tab's normal inline error) and run through the tab's ordinary driver
//! route (`start_sql_run`): same session, cancel, lost-connection handling, Error Log and
//! confirmations. The result is read into a plan off the UI thread and shown by the Plan
//! presentation (`results::plan`); the tab's rows and paging are untouched.

use super::assistant::is_sql_editor;
use super::connection_policy::GatedRun;
use super::*;
use engine_driver_kit::sql::{classify, SqlLexOptions};
use engine_plan::{explain_sql_in, ExplainDialect, ExplainError, ExplainMode};

/// Why Explain Analyze is refused on a driver that cannot run a statement read-only.
const ANALYZE_NEEDS_READ_ONLY_DRIVER: &str =
    "Explain Analyze needs a driver that can run statements read-only (query.read_only); this one cannot";

/// Why Explain is refused for text whose reading depends on the (unknown) server version: the
/// server may read a `/*!N ... */` comment as code and so see more than one statement.
const VERSION_AMBIGUOUS: &str =
    "Explain cannot judge this statement: it has version-dependent /*! ... */ comments and the server version is unknown";

/// How `dialect`'s server reads statement text, for the classifier: the dialect's preset moved by
/// what the driver reported for this session (MySQL / MariaDB `NO_BACKSLASH_ESCAPES`,
/// `ANSI_QUOTES`, `MSSQL`; see `SqlLexOptions::with_session_dialect`) and, for MySQL / MariaDB,
/// the session's server version (a versioned `/*!N ... */` comment is code or comment depending
/// on it).
pub(super) fn lex_options(
    dialect: ExplainDialect,
    info: Option<&engine_driver_api::SqlDialectInfo>,
    server_version: Option<u32>,
) -> SqlLexOptions {
    let mut options = dialect.default_lex_options();
    if let Some(info) = info {
        options = options.with_session_dialect(info);
    }
    match (dialect, server_version) {
        (ExplainDialect::MySql | ExplainDialect::MariaDb, Some(version)) => {
            options.with_server_version(version)
        }
        _ => options,
    }
}

/// Exactly one statement and a pure read (no `SELECT ... INTO`, no data-modifying CTE), read the
/// way the server reads it. A lexer cannot see side effects of functions: the server-side
/// read-only run (`payload.read_only`) is what stops those.
#[cfg(test)]
pub(super) fn is_pure_read(sql: &str, lex: &SqlLexOptions) -> bool {
    classify(sql, lex).pageable
}

/// Whether the editor of a connection of `kind` reads SQL (the scanners, the refresh after a DDL, the tab's database): every kind that
/// has an explain dialect, CQL and DynamoDB's PartiQL, which have none, and Elasticsearch and OpenSearch, whose editor also takes console requests
/// (`PUT idx`, `DELETE idx`: [`crate::ddl_refresh::search_ddl_targets`] says what they change in the navigator).
pub(super) fn speaks_sql(kind: ConnectionKind) -> bool {
    explain_dialect(kind).is_some() || matches!(kind, ConnectionKind::Cassandra | ConnectionKind::Elasticsearch | ConnectionKind::Kafka | ConnectionKind::Dynamodb)
}

/// The explain dialect of a connection kind; `None` for MongoDB, Redis and SQL Server. It also says the connection speaks SQL
/// the editor's scanners read (see `sql_lex`).
pub(super) fn explain_dialect(kind: ConnectionKind) -> Option<ExplainDialect> {
    match kind {
        ConnectionKind::Postgres => Some(ExplainDialect::Postgres),
        ConnectionKind::Mysql => Some(ExplainDialect::MySql),
        ConnectionKind::Mariadb => Some(ExplainDialect::MariaDb),
        ConnectionKind::Sqlite => Some(ExplainDialect::Sqlite),
        ConnectionKind::Clickhouse => Some(ExplainDialect::ClickHouse),
        ConnectionKind::Duckdb => Some(ExplainDialect::DuckDb),
        // The rows of `PLAN_TABLE` (`EXPLAIN PLAN`), not the text of `DBMS_XPLAN`.
        ConnectionKind::Oracle => Some(ExplainDialect::Oracle),
        // The rows of the EXPLAIN tables; where they are is found per connection (`explain_db2`).
        ConnectionKind::Db2 => Some(ExplainDialect::Db2),
        // Firebird has no EXPLAIN statement: its plan is the driver's `describe_object` answer (`explain_firebird`).
        ConnectionKind::Firebird => Some(ExplainDialect::Firebird),
        // `EXPLAIN (FORMAT JSON)`: the distributed plan, an estimate only.
        ConnectionKind::Trino => Some(ExplainDialect::Trino),
        // N/A: CQL has no EXPLAIN statement (Cassandra can trace a request, which is not a plan), so there is no plan to draw.
        // SHOWPLAN_XML is not parsed into a plan tree yet: no Explain for SQL Server.
        // N/A: Elasticsearch and OpenSearch have no plan to draw: `_sql/translate` answers the Query DSL the SQL becomes, and a search's `profile`
        // is a timing tree of Lucene queries, neither of which is a plan of tables and joins.
        // N/A: a Kafka command reads or changes a topic, a group or a broker: it has no plan.
        // N/A: DynamoDB explains nothing; whether a read was a Query or a Scan is in its page (`READ_SUMMARY_METADATA`).
        ConnectionKind::Mssql | ConnectionKind::Cassandra | ConnectionKind::Elasticsearch | ConnectionKind::Kafka | ConnectionKind::Nats | ConnectionKind::Mongodb | ConnectionKind::Redis | ConnectionKind::Dynamodb => None,
    }
}

impl AppRoot {
    /// The explain dialect of `tab_id` when it is a SQL editor on a connection that can explain.
    pub(super) fn explain_dialect_of(&self, tab_id: u64) -> Option<ExplainDialect> {
        let tab = self.workspace.tab(tab_id).filter(|tab| is_sql_editor(tab))?;
        self.saved_connections
            .iter()
            .find(|saved| saved.matches_id(&tab.connection_id))
            .and_then(|saved| explain_dialect(saved.kind))
    }

    /// Whether `tab_id` offers Explain: a SQL editor on a connection whose plan is explained.
    pub(super) fn explain_available(&self, tab_id: u64) -> bool {
        self.explain_dialect_of(tab_id).is_some()
    }

    /// Whether the active tab offers Explain (the palette lists the entries only then).
    pub(super) fn explain_offered(&self) -> bool {
        self.workspace
            .active_tab()
            .is_some_and(|tab| self.explain_available(tab.id))
    }

    /// What Explain explains: the selection, else the statement under the cursor, else the whole
    /// editor (Run's own choice, except that the "Run executes: whole script" setting does not
    /// apply, since a script cannot be explained).
    pub(super) fn explain_target(&self, tab_id: u64, cx: &gpui::App) -> String {
        let Some(script) = self.workspace.tab(tab_id).map(|tab| tab.sql.clone()) else {
            return String::new();
        };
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
        crate::sql_script::statement_at(&script, cursor, &self.sql_lex(tab_id))
            .map_or_else(|| script.clone(), |range| script[range].to_string())
    }

    /// The tab's driver capabilities and SQL dialect, when its driver is loaded.
    fn explain_driver(&self, tab_id: u64) -> Option<&engine_driver_api::DriverCapabilities> {
        let tab = self.workspace.tab(tab_id)?;
        let saved = self
            .saved_connections
            .iter()
            .find(|saved| saved.matches_id(&tab.connection_id))?;
        self.driver_capabilities(&tab.connection_id, saved.kind.driver_id())
    }

    /// The lexer options for the tab's connection (see [`lex_options`]).
    pub(super) fn explain_lex(&self, tab_id: u64) -> Option<SqlLexOptions> {
        Some(self.lex_for(tab_id, self.explain_dialect_of(tab_id)?))
    }

    /// How the tab's server reads statement text, for the scanners that cut a script into
    /// statements and spot a write (the editor's "Run current statement", the read-only guard).
    /// A tab that is not on a SQL connection (never run through them) reads as PostgreSQL.
    pub(super) fn sql_lex(&self, tab_id: u64) -> SqlLexOptions {
        self.workspace
            .tab(tab_id)
            .and_then(|tab| {
                self.saved_connections
                    .iter()
                    .find(|saved| saved.matches_id(&tab.connection_id))
            })
            .map_or_else(SqlLexOptions::postgres, |saved| match explain_dialect(saved.kind) {
                Some(dialect) => self.lex_for(tab_id, dialect),
                // CQL: `//` comments and `$$` strings.
                None if saved.kind == ConnectionKind::Cassandra => SqlLexOptions::cassandra(),
                // `"…"` and `` `…` `` names, `''` strings, no `\` escapes.
                None if saved.kind == ConnectionKind::Elasticsearch => SqlLexOptions::elasticsearch(),
                // PartiQL: `"…"` names, `''` strings, no escapes, as Trino reads them.
                None if saved.kind == ConnectionKind::Dynamodb => SqlLexOptions::trino(),
                None => SqlLexOptions::postgres(),
            })
    }

    /// Whether `text`, run from `tab_id`, is one console request (`POST idx/_search {...}`) of an Elasticsearch or OpenSearch
    /// connection. Its JSON body is no SQL: a `;` in a script string, or a `\"` in one, would cut it into statements, so it is
    /// never split.
    pub(super) fn is_search_console(&self, tab_id: u64, text: &str) -> bool {
        self.tab_connection_kind(tab_id) == Some(ConnectionKind::Elasticsearch) && engine_agent::elasticsearch::is_console(text)
    }

    /// The statements of console text on a search tab. One request when its body is one JSON document (a `;` or a `\"` inside a string
    /// of it is no end of a statement), without the `;` that may end it. Else the lexer splits it at `;`, when every piece is a console
    /// request or an SQL statement (a script, as before), and it is one request when not. `None` when the text is no console request of
    /// this tab.
    pub(super) fn search_console_ranges(&self, tab_id: u64, text: &str) -> Option<Vec<std::ops::Range<usize>>> {
        if !self.is_search_console(tab_id, text) {
            return None;
        }
        let whole = std::iter::once(0..text.trim_end_matches(|ch: char| ch == ';' || ch.is_whitespace()).len()).collect::<Vec<_>>();
        if engine_agent::elasticsearch::is_one_request(&text[whole[0].clone()]) {
            return Some(whole);
        }
        let ranges = crate::sql_script::statement_ranges(text, &self.sql_lex(tab_id));
        let statement = |piece: &str| {
            engine_agent::elasticsearch::is_console(piece)
                || piece.split_whitespace().next().is_some_and(|word| ["SELECT", "SHOW", "DESCRIBE", "DESC", "EXPLAIN", "DELETE"].iter().any(|sql| word.eq_ignore_ascii_case(sql)))
        };
        if ranges.len() > 1 && ranges.iter().all(|range| statement(&text[range.clone()])) {
            return Some(ranges);
        }
        Some(whole)
    }

    /// [`crate::sql_script::statement_at`] for the text of the tab's editor: a console request is one statement, whole.
    pub(super) fn statement_at_in(&self, tab_id: u64, script: &str, cursor: usize) -> Option<std::ops::Range<usize>> {
        match self.search_console_ranges(tab_id, script) {
            Some(ranges) => crate::sql_script::range_at(&ranges, cursor),
            None => crate::sql_script::statement_at(script, cursor, &self.sql_lex(tab_id)),
        }
    }

    fn lex_for(&self, tab_id: u64, dialect: ExplainDialect) -> SqlLexOptions {
        let info = self
            .explain_driver(tab_id)
            .and_then(|capabilities| capabilities.sql_dialect.as_ref());
        let version = self
            .workspace
            .tab(tab_id)
            .and_then(|tab| self.driver_runtime.server_versions.get(&tab.connection_id))
            .copied();
        lex_options(dialect, info, version)
    }

    /// A loaded driver that does not advertise `query.read_only` cannot make an Analyze safe.
    pub(super) fn explain_driver_lacks_read_only(&self, tab_id: u64) -> bool {
        self.explain_driver(tab_id)
            .is_some_and(|capabilities| !capabilities.has(engine_driver_api::Capability::QueryReadOnly))
    }

    /// The tab's driver is loaded, so whether it advertises `query.read_only` is known. Unknown
    /// capabilities (no handle loaded, no connection yet) are not a yes: for what must not run
    /// before it is known (an AI agent's query), where [`Self::explain_driver_lacks_read_only`]
    /// would pass them.
    pub(super) fn driver_capabilities_known(&self, tab_id: u64) -> bool {
        self.explain_driver(tab_id).is_some()
    }

    /// Why Explain Analyze is not available for the editor's current statement: the dialect has
    /// no analyze, the driver cannot run read-only, or the statement is not a single pure read
    /// (analyze would execute it). `None` when it is available.
    pub(super) fn explain_analyze_block(&self, tab_id: u64, cx: &gpui::App) -> Option<String> {
        let dialect = self.explain_dialect_of(tab_id)?;
        if !dialect.supports_analyze() {
            return Some(ExplainError::AnalyzeUnsupported(dialect).to_string());
        }
        if self.explain_driver_lacks_read_only(tab_id) {
            return Some(ANALYZE_NEEDS_READ_ONLY_DRIVER.to_string());
        }
        let lex = self.explain_lex(tab_id)?;
        let classified = classify(&self.explain_target(tab_id, cx), &lex);
        if classified.version_ambiguous {
            return Some(VERSION_AMBIGUOUS.to_string());
        }
        (!classified.pageable).then(|| ExplainError::AnalyzeRequiresReadOnly.to_string())
    }

    /// Explain (or Explain Analyze) the editor's statement on the active tab.
    pub(super) fn explain_active_tab(&mut self, mode: ExplainMode, cx: &mut Context<Self>) {
        // A Results tab explains the statement of the query tab it shows.
        if let Some(tab_id) = self.active_results_tab() {
            self.explain_tab_query(tab_id, mode, cx);
        }
    }

    pub(super) fn explain_tab_query(&mut self, tab_id: u64, mode: ExplainMode, cx: &mut Context<Self>) {
        let sql = self.explain_target(tab_id, cx);
        if self.prompt_parameters(tab_id, &sql, AfterParams::Explain(mode), cx) {
            return;
        }
        self.explain_bound(tab_id, mode, sql, cx);
    }

    /// Explain of `sql`, its parameters (if any) already bound.
    pub(super) fn explain_bound(&mut self, tab_id: u64, mode: ExplainMode, sql: String, cx: &mut Context<Self>) {
        let Some(run) = self.explain_statement(tab_id, mode, &sql, cx) else {
            return;
        };
        // Db2 keeps the plan in tables whose place is looked for once per connection (and made, when the user agrees).
        if run.1.dialect == ExplainDialect::Db2 && self.db2_explain_tables_of(tab_id).is_none() {
            return self.find_db2_explain_tables(tab_id, mode, sql, cx);
        }
        // Analyze executes the statement: the connection's execute confirmation applies to it.
        if mode == ExplainMode::Analyze && self.gate_statement(tab_id, &sql, GatedRun::Explain(mode), cx) {
            return;
        }
        self.start_sql_run(tab_id, run.0, Some(0), Some(run.1), cx);
    }

    /// Starts the Explain the user confirmed.
    pub(super) fn explain_confirmed(&mut self, tab_id: u64, mode: ExplainMode, sql: &str, cx: &mut Context<Self>) {
        if let Some(run) = self.explain_statement(tab_id, mode, sql, cx) {
            self.start_sql_run(tab_id, run.0, Some(0), Some(run.1), cx);
        }
    }

    /// The EXPLAIN statement for `sql` and how its result is read. A statement `explain_sql`
    /// refuses (empty, several statements, already an EXPLAIN, Analyze of a write or on a dialect
    /// without it) becomes the tab's inline error and gives `None`.
    pub(super) fn explain_statement(
        &mut self,
        tab_id: u64,
        mode: ExplainMode,
        sql: &str,
        cx: &mut Context<Self>,
    ) -> Option<(String, ExplainRun)> {
        let dialect = self.explain_dialect_of(tab_id)?;
        // A server whose plan is not in the kind's format (OceanBase, Databend): say so, rather than fail to read what it printed.
        let no_plan = self
            .workspace
            .tab(tab_id)
            .and_then(|tab| self.saved_connections.iter().find(|saved| saved.matches_id(&tab.connection_id)))
            .and_then(|saved| saved.preset)
            .filter(|preset| preset.has(engine_connect::preset::Quirk::NoExplain));
        if let Some(preset) = no_plan {
            self.refuse_statement(tab_id, sql, t!("explain.not_in_this_format", database = preset.label).into_owned(), cx);
            return None;
        }
        if mode == ExplainMode::Analyze && self.explain_driver_lacks_read_only(tab_id) {
            self.refuse_statement(tab_id, sql, ANALYZE_NEEDS_READ_ONLY_DRIVER.to_string(), cx);
            return None;
        }
        let lex = self.explain_lex(tab_id)?;
        let classified = classify(sql, &lex);
        if classified.version_ambiguous {
            self.refuse_statement(tab_id, sql, VERSION_AMBIGUOUS.to_string(), cx);
            return None;
        }
        let read_only = classified.pageable;
        let tables = self.db2_explain_tables_of(tab_id).unwrap_or(engine_plan::DB2_DEFAULT_TABLES);
        match explain_sql_in(dialect, mode, sql, read_only, &lex, tables) {
            // Analyze, and the Estimate of a pure read, run in the driver's read-only execution. The
            // Estimate of a single write does not: MySQL / MariaDB refuse the statement itself in
            // a READ ONLY transaction, and an EXPLAIN executes nothing (`explain_sql` has just
            // checked it is one statement, read with the session's own lexer options).
            Ok(statement) => Some((
                statement.sql,
                ExplainRun {
                    dialect,
                    mode,
                    // Oracle's EXPLAIN PLAN writes its rows to `PLAN_TABLE` (a session-private table), and Db2's to its explain tables,
                    // which a read-only run refuses. Firebird's plan is no run at all, and Trino's driver has no read-only run (an
                    // `EXPLAIN` executes nothing).
                    read_only: !matches!(dialect, ExplainDialect::Oracle | ExplainDialect::Db2 | ExplainDialect::Firebird | ExplainDialect::Trino)
                        && (mode == ExplainMode::Analyze || read_only),
                },
            )),
            Err(error) => {
                self.refuse_statement(tab_id, sql, error.to_string(), cx);
                None
            }
        }
    }

    /// The editor header's Explain button: Explain on click, Explain Analyze in its menu.
    pub(super) fn render_explain_button(&self, tab_id: u64, cx: &mut Context<Self>) -> Option<AnyElement> {
        self.explain_available(tab_id).then_some(())?;
        let can_run = self
            .workspace
            .runtime(tab_id)
            .is_some_and(|runtime| runtime.query.can_run());
        let root = cx.entity().downgrade();
        let button = DropdownButton::new(("explain-group", tab_id))
            .small()
            .button(
                Button::new(("explain-query", tab_id))
                    .small()
                    .debug_selector(|| "explain-query".into())
                    .label(t!("editor.explain"))
                    .compact()
                    .ghost()
                    .disabled(!can_run)
                    .tooltip(shortcuts::with_label(
                        &t!("editor.show_the_execution_plan"),
                        &self.settings.shortcuts,
                        "editor.explain",
                    ))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.explain_tab_query(tab_id, ExplainMode::Estimate, cx);
                    })),
            )
            .ghost()
            .disabled(!can_run)
            .dropdown_menu(move |menu, _, cx| {
                // Read when the menu opens, not on every render: it scans the editor text.
                let block = root
                    .read_with(&*cx, |this, cx| this.explain_analyze_block(tab_id, cx))
                    .ok()
                    .flatten();
                let (explain_root, analyze_root) = (root.clone(), root.clone());
                menu.item(
                    PopupMenuItem::element(|_, _| {
                        div().id("explain-menu-explain").debug_selector(|| "explain-menu-explain".into()).child(t!("app_dialogs.explain"))
                    })
                    .on_click(move |_, _, app| {
                        let _ = explain_root.update(app, |this, cx| {
                            this.explain_tab_query(tab_id, ExplainMode::Estimate, cx)
                        });
                    }),
                )
                .item(
                    PopupMenuItem::element({
                        let reason = block.clone();
                        move |_, _| {
                            let row = div()
                                .id("explain-menu-analyze")
                                .debug_selector(|| "explain-menu-analyze".into())
                                .child(t!("editor.explain_analyze"));
                            match reason.clone() {
                                Some(reason) => row
                                    .tooltip(move |window, cx| {
                                        gpui_component::tooltip::Tooltip::new(reason.clone()).build(window, cx)
                                    })
                                    .into_any_element(),
                                None => row.into_any_element(),
                            }
                        }
                    })
                    .disabled(block.is_some())
                    .on_click(move |_, _, app| {
                        let _ = analyze_root.update(app, |this, cx| {
                            this.explain_tab_query(tab_id, ExplainMode::Analyze, cx)
                        });
                    }),
                )
            });
        Some(
            div()
                .debug_selector(|| "explain-dropdown".into())
                .child(button)
                .into_any_element(),
        )
    }
}
