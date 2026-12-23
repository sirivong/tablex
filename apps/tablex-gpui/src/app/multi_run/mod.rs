//! Run on Databases: the statements of a SQL editor run on several targets at once (databases or schemas of the editor's connection, and of
//! other open connections), each on a session of its own, a few in parallel, with a list of what every target did and its result grid.
//!
//! * `runner`: the scheduler (bounded parallelism, the error policy, manual transactions, cancel), no window and no driver;
//! * `driver`: a target's real session (the SQL file run's, which sends each statement exactly as written);
//! * `view`: the tab: the targets as a tree of checkboxes (remembered per editor tab), the options, the results;
//! * here: opening it from the editor, the gates, the worker, and what follows a run.
//!
//! Gates: a connection that is read-only refuses a statement that writes (as the editor does); a connection of a Production type (or one
//! that confirms executions) asks first, listing the targets; a connection that is not open, not SQL or an in-memory SQLite database
//! cannot be a target. A connection whose "Confirm dangerous statements" is on asks about the statements the editor would ask about (a
//! `DROP`, a `DELETE` or `UPDATE` without `WHERE`), listing them. The sessions are never a tab's own: a transaction open in an editor is neither joined nor ended.

mod driver;
pub(in crate::app) mod runner;
mod view;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use gpui::{Entity, SharedString, Window};

use super::data_transfer::Namespace;
use super::file_run::executor::DriverExecutor;
use super::structure_edit::apply::{ApplyControl, SessionSpec};
use super::*;
use crate::sql_ddl::dialect_for;
use driver::DriverTarget;
use runner::{Run, Settings, Tx};
pub(in crate::app) use view::MultiRunView;
#[cfg(test)]
pub(in crate::app) use view::Snapshot as ViewSnapshot;

/// The wizard's entity of each Run on Databases tab.
pub(in crate::app) type MultiRunViews = HashMap<u64, Entity<MultiRunView>>;

/// Test double: where a target's session comes from.
#[cfg(test)]
pub(in crate::app) type InjectedOpen = dyn Fn(&Namespace, Arc<ApplyControl>) -> Result<Box<dyn runner::TargetSession>, String> + Send + Sync;

/// A connection and the databases or schemas the navigator has loaded for it.
pub(super) struct ConnectionTargets {
    pub(super) id: String,
    pub(super) name: SharedString,
    pub(super) kind: ConnectionKind,
    pub(super) namespaces: Vec<Namespace>,
}

/// Everything a run needs, captured when it is started.
#[derive(Clone)]
pub(super) struct RunRequest {
    pub(super) tab_id: u64,
    /// The SQL editor the tab came from: what the chosen targets are remembered for.
    pub(super) source_tab: Option<u64>,
    pub(super) targets: Vec<Namespace>,
    pub(super) statements: Vec<String>,
    /// The first keyword that writes, when the statements write.
    pub(super) write: Option<String>,
    pub(super) settings: Settings,
}

/// What the user is asked before a run starts.
pub(super) struct Confirmation {
    /// Each connection with its targets.
    pub(super) targets: String,
    /// The dangerous statements, one line each (numbered, with the reason).
    pub(super) dangers: Vec<String>,
}

/// `namespace` as a target of a run on a connection of `kind`. A target is a schema when the run's session can work in it (PostgreSQL's
/// search path, Oracle's, Db2's and DuckDB's current schema: `DriverExecutor::open_with`); SQL Server has schemas but no default one per
/// session, so its target is the database, with no schema.
fn run_target(kind: ConnectionKind, mut namespace: Namespace) -> Namespace {
    if kind == ConnectionKind::Mssql {
        namespace.schema.clear();
    }
    namespace
}

/// [`run_target`] of each namespace, a target once.
fn run_targets(kind: ConnectionKind, namespaces: Vec<Namespace>) -> Vec<Namespace> {
    let mut targets: Vec<Namespace> = Vec::with_capacity(namespaces.len());
    for namespace in namespaces {
        let target = run_target(kind, namespace);
        if !targets.contains(&target) {
            targets.push(target);
        }
    }
    targets
}

/// Whether manual transactions are offered on `kind` (ClickHouse, Cassandra and DynamoDB have none).
pub(super) fn transactions_available(kind: ConnectionKind) -> bool {
    !matches!(kind, ConnectionKind::Clickhouse | ConnectionKind::Cassandra | ConnectionKind::Dynamodb)
}

impl AppRoot {
    /// Why `connection` cannot be a target (the reason, in words), `None` when it can.
    fn multi_run_connection_problem(&self, connection: &str) -> Option<String> {
        let Some(saved) = self.saved_connections.iter().find(|saved| saved.matches_id(connection)) else { return Some(t!("multi_run.refused_not_open").into_owned()) };
        if dialect_for(saved.kind).is_none() {
            return Some(t!("multi_run.refused_not_sql").into_owned());
        }
        if saved.kind.is_file_database() && super::structure_edit::apply::sqlite_is_in_memory(&saved.uri) {
            return Some(t!("multi_run.refused_in_memory").into_owned());
        }
        let open = self.scenario_ui.service.is_some() || self.driver_capabilities(connection, saved.kind.driver_id()).is_some();
        (!open).then(|| t!("multi_run.refused_not_open").into_owned())
    }

    /// `namespace` as the target of its connection's kind.
    fn multi_run_target(&self, namespace: &Namespace) -> Namespace {
        match self.saved_connections.iter().find(|saved| saved.matches_id(&namespace.connection)) {
            Some(saved) => run_target(saved.kind, namespace.clone()),
            None => namespace.clone(),
        }
    }

    /// The connections a run can use and their databases or schemas, `current` first.
    fn multi_run_connections(&self, current: &Namespace) -> Vec<ConnectionTargets> {
        let mut connections: Vec<ConnectionTargets> = self
            .transfer_connections()
            .into_iter()
            .filter(|connection| self.multi_run_connection_problem(&connection.id).is_none())
            .map(|connection| ConnectionTargets { namespaces: run_targets(connection.kind, self.transfer_namespaces(&connection.id, current)), id: connection.id, name: connection.name, kind: connection.kind })
            .collect();
        connections.sort_by_key(|connection| connection.id != current.connection);
        connections
    }

    /// The Run button's neighbour, the palette and the editor's menu: opens the tab for the statements Run would run in the SQL editor of
    /// `tab_id` (the active one when `None`).
    pub(in crate::app) fn run_on_databases_from_tab(&mut self, tab_id: Option<u64>, window: &mut Window, cx: &mut Context<Self>) {
        let tab_id = tab_id.or_else(|| self.active_results_tab());
        let editor = tab_id.and_then(|id| self.workspace.tab(id)).filter(|tab| super::assistant::is_sql_editor(tab) && !tab.connection_id.is_empty()).map(|tab| (tab.id, tab.sql.clone()));
        let Some((tab_id, script)) = editor else {
            self.sidebar.notice = Some(t!("multi_run.no_editor").into_owned());
            return cx.notify();
        };
        let sql = self.sql_in_run_scope(tab_id, script, None, cx);
        let lex = self.sql_lex(tab_id);
        let statements: Vec<String> = crate::sql_script::statement_ranges(&sql, &lex).into_iter().map(|range| sql[range].trim().to_owned()).filter(|statement| !statement.is_empty()).collect();
        let Some(current) = self.namespace_from_context(Some(tab_id)) else { return };
        if statements.is_empty() {
            self.sidebar.notice = Some(t!("multi_run.no_statement").into_owned());
            return cx.notify();
        }
        let write = crate::sql_write::first_write_keyword(&sql, &lex);
        let connections = self.multi_run_connections(&current);
        // What was chosen for this editor before, where it still exists; else the namespace the editor is in.
        let remembered: Vec<Namespace> = self.multi_run_targets.get(&tab_id).cloned().unwrap_or_default();
        let mut chosen: Vec<Namespace> = connections.iter().flat_map(|connection| connection.namespaces.iter()).filter(|namespace| remembered.contains(namespace)).cloned().collect();
        if chosen.is_empty() {
            chosen.push(self.multi_run_target(&current));
        }
        let schema = Some(current.schema.as_str()).filter(|schema| !schema.is_empty());
        let id = self.workspace.open_multi_run_tab(&current.connection, &current.database, schema, tstatic!("multi_run.tab_title"));
        if let Some(tab) = self.workspace.tab_mut(id) {
            tab.sql = sql.clone();
        }
        let root = cx.entity().downgrade();
        let view = cx.new(|cx| MultiRunView::new(root, id, Some(tab_id), sql, statements, write, connections, chosen, window, cx));
        self.multi_runs.insert(id, view);
        self.activate_tab_ui(id, cx);
        self.notify_chrome(cx);
        cx.notify();
    }

    /// Reopening a closed tab: the same statements, fresh, with the editor's namespace chosen.
    pub(in crate::app) fn reopen_multi_run(&mut self, namespace: Namespace, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        let lex = self.sql_lex_for_connection(&namespace.connection);
        let statements: Vec<String> = crate::sql_script::statement_ranges(&sql, &lex).into_iter().map(|range| sql[range].trim().to_owned()).filter(|statement| !statement.is_empty()).collect();
        if statements.is_empty() || self.multi_run_connection_problem(&namespace.connection).is_some() {
            return;
        }
        let write = crate::sql_write::first_write_keyword(&sql, &lex);
        let connections = self.multi_run_connections(&namespace);
        let schema = Some(namespace.schema.as_str()).filter(|schema| !schema.is_empty());
        let id = self.workspace.open_multi_run_tab(&namespace.connection, &namespace.database, schema, tstatic!("multi_run.tab_title"));
        if let Some(tab) = self.workspace.tab_mut(id) {
            tab.sql = sql.clone();
        }
        let root = cx.entity().downgrade();
        let chosen = vec![self.multi_run_target(&namespace)];
        let view = cx.new(|cx| MultiRunView::new(root, id, None, sql, statements, write, connections, chosen, window, cx));
        self.multi_runs.insert(id, view);
        self.activate_tab_ui(id, cx);
        self.notify_chrome(cx);
        cx.notify();
    }

    /// The lexer for the statements of a connection (the editor's own when one is open on it is not needed: the dialect decides).
    fn sql_lex_for_connection(&self, connection: &str) -> engine_driver_kit::sql::SqlLexOptions {
        match self.saved_connections.iter().find(|saved| saved.matches_id(connection)) {
            Some(saved) => super::data_transfer::order::session_lex_options(saved.kind, None, self.driver_runtime.server_versions.get(connection).copied()),
            None => engine_driver_kit::sql::SqlLexOptions::postgres(),
        }
    }

    /// Run: refuses what a connection does not allow, asks about a Production connection (listing the targets), then runs.
    pub(super) fn start_multi_run(&mut self, request: RunRequest, window: &mut Window, cx: &mut Context<Self>) {
        let tab_id = request.tab_id;
        let confirm = match self.multi_run_gate(&request) {
            Ok(confirm) => confirm,
            Err(message) => return self.multi_run_refused(tab_id, message, cx),
        };
        let Some(Confirmation { targets: lines, dangers }) = confirm else { return self.launch_multi_run(request, cx) };
        let root = cx.entity().downgrade();
        let summary = if request.statements.len() == 1 { t!("multi_run.statement_one").into_owned() } else { t!("multi_run.statements", count = request.statements.len()).into_owned() };
        let title = if request.write.is_some() { t!("multi_run.confirm_title_write") } else { t!("multi_run.confirm_title") };
        let mut body = t!("multi_run.confirm_body", targets = lines, summary = summary).into_owned();
        if !dangers.is_empty() {
            const LISTED: usize = 6;
            let mut list: Vec<String> = dangers.iter().take(LISTED).cloned().collect();
            if dangers.len() > LISTED {
                list.push(t!("script_run.and_more", more = dangers.len() - LISTED).into_owned());
            }
            body = format!("{body}\n\n{}", t!("multi_run.confirm_dangerous", count = dangers.len(), list = list.join("\n")));
        }
        let request = std::rc::Rc::new(std::cell::RefCell::new(Some(request)));
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let (root, request) = (root.clone(), request.clone());
            dialog
                .title(title.clone())
                .child(div().debug_selector(|| "mr-confirm".into()).child(body.clone()))
                .button_props(gpui_component::dialog::DialogButtonProps::default().ok_text(t!("multi_run.confirm_run")))
                .confirm()
                .on_ok(move |_, _, cx| {
                    if let Some(request) = request.borrow_mut().take() {
                        let _ = root.update(cx, |this, cx| this.launch_multi_run(request, cx));
                    }
                    true
                })
        });
    }

    /// What the connections of the targets allow: `Err` with why the run is refused, `Ok(None)` when it may run, `Ok(Some(..))` when it
    /// asks first (the lines name each connection with its targets, then the dangerous statements).
    pub(super) fn multi_run_gate(&self, request: &RunRequest) -> Result<Option<Confirmation>, String> {
        if request.targets.is_empty() {
            return Err(t!("multi_run.refused_no_target").into_owned());
        }
        let mut lines: Vec<String> = Vec::new();
        let mut confirm = false;
        // The statements a connection that confirms dangerous ones would ask about, by position (the lexer is the connection's own).
        let mut dangers: std::collections::BTreeMap<usize, &'static str> = std::collections::BTreeMap::new();
        let mut seen: Vec<&str> = Vec::new();
        for target in &request.targets {
            if seen.contains(&target.connection.as_str()) {
                continue;
            }
            seen.push(&target.connection);
            let name = self.saved_connections.iter().find(|saved| saved.matches_id(&target.connection)).map_or_else(|| target.connection.clone(), |saved| saved.name.clone());
            if let Some(reason) = self.multi_run_connection_problem(&target.connection) {
                return Err(t!("multi_run.refused_connection", name = name, reason = reason).into_owned());
            }
            if let Some(keyword) = &request.write {
                if let Some(message) = self.read_only_connection_message(&target.connection, &format!("{keyword} is")) {
                    return Err(message);
                }
            }
            let effective = self.effective_for(&target.connection);
            let production = effective.connection_type.as_ref().is_some_and(|ty| ty.is_production());
            confirm |= effective.confirm_execute || (request.write.is_some() && production);
            if effective.confirm_dangerous {
                let lex = self.sql_lex_for_connection(&target.connection);
                for (at, statement) in request.statements.iter().enumerate() {
                    if let Some(danger) = engine_driver_kit::sql::classify(statement, &lex).danger {
                        dangers.entry(at).or_insert(danger.reason);
                    }
                }
            }
            let places: Vec<String> = request.targets.iter().filter(|other| other.connection == target.connection).map(|other| other.label().to_string()).collect();
            lines.push(format!("  \u{2022} {}: {}", self.connection_subject(&target.connection, &effective), places.join(", ")));
        }
        let dangers: Vec<String> = dangers.into_iter().map(|(at, reason)| format!("{}. {} \u{2014} {reason}", at + 1, crate::script_run::one_line(&request.statements[at], 70))).collect();
        Ok((confirm || !dangers.is_empty()).then(|| Confirmation { targets: lines.join("\n"), dangers }))
    }

    /// Said to the tab once the update that asked for the run is over (the tab is being updated by its own button right now).
    fn multi_run_refused(&mut self, tab_id: u64, message: String, cx: &mut Context<Self>) {
        if let Some(view) = self.multi_runs.get(&tab_id).cloned() {
            cx.defer(move |cx| view.update(cx, |view, cx| view.refused(message, cx)));
        }
    }

    /// Opens the sessions' specs, starts the worker and the tab's ticks. `request` has passed the gates (or the user confirmed).
    fn launch_multi_run(&mut self, request: RunRequest, cx: &mut Context<Self>) {
        let RunRequest { tab_id, source_tab, targets, statements, write, settings } = request;
        let Some(view) = self.multi_runs.get(&tab_id).cloned() else { return };
        // The sessions' specs are made here, on the UI thread (they read the app's state); each connects on a worker.
        let mut specs: Vec<Option<SessionSpec>> = Vec::with_capacity(targets.len());
        let mut kinds = Vec::with_capacity(targets.len());
        #[cfg(test)]
        let injected = self.multi_run_injected.clone();
        for target in &targets {
            let Some(saved) = self.saved_connections.iter().find(|saved| saved.matches_id(&target.connection)).cloned() else {
                return self.multi_run_refused(tab_id, t!("multi_run.refused_connection", name = target.connection.clone(), reason = t!("multi_run.refused_not_open")).into_owned(), cx);
            };
            kinds.push(saved.kind);
            #[cfg(test)]
            if injected.is_some() {
                specs.push(None);
                continue;
            }
            match self.secondary_session_spec(&saved, &target.connection) {
                Ok(spec) => specs.push(Some(spec)),
                Err(error) => return self.multi_run_refused(tab_id, t!("multi_run.refused_session", name = saved.name, error = error).into_owned(), cx),
            }
        }
        if let Some(source) = source_tab {
            self.multi_run_targets.insert(source, targets.clone());
        }
        let run = Run::new(targets.clone());
        self.multi_run_controls.insert(tab_id, Arc::clone(&run));
        let started = view.clone();
        let started_run = Arc::clone(&run);
        cx.defer(move |cx| started.update(cx, |view, cx| view.run_started(started_run, cx)));
        let (tick, ticks) = smol::channel::bounded::<()>(1);
        let worker_run = Arc::clone(&run);
        let specs = Mutex::new(specs);
        let work = cx.background_executor().spawn(async move {
            smol::unblock(move || {
                let open = move |at: usize, target: &Namespace, control: Arc<ApplyControl>| -> Result<Box<dyn runner::TargetSession>, String> {
                    #[cfg(test)]
                    if let Some(make) = &injected {
                        return make(target, control);
                    }
                    let spec = specs.lock().unwrap_or_else(|poisoned| poisoned.into_inner())[at].take().ok_or_else(|| "the session was already used".to_owned())?;
                    let executor = DriverExecutor::open_with(spec, kinds[at], Some(target.database.clone()), Some(target.schema.as_str()), control, false).map_err(|error| error.to_string())?;
                    Ok(Box::new(DriverTarget(executor)))
                };
                runner::execute(&worker_run, &statements, &settings, &open, &|| {
                    let _ = tick.try_send(());
                });
            })
            .await
        });
        let ticking = view.downgrade();
        cx.spawn(async move |_, cx| {
            while ticks.recv().await.is_ok() {
                if ticking.update(cx, |view, cx| view.tick(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            work.await;
            let _ = this.update(cx, |this, cx| this.finish_multi_run(tab_id, write.is_some(), cx));
        })
        .detach();
        cx.notify();
    }

    /// Every target ended: tells the tab and the Error Log, and brings the tree and the open tables in line with what was changed.
    fn finish_multi_run(&mut self, tab_id: u64, wrote: bool, cx: &mut Context<Self>) {
        let Some(run) = self.multi_run_controls.get(&tab_id).cloned() else { return };
        let results = run.snapshot();
        let failed: Vec<(usize, String)> = results.iter().enumerate().filter_map(|(at, result)| match &result.status {
            runner::Status::Failed(message) => Some((at, message.clone())),
            _ => None,
        }).collect();
        if let Some((at, message)) = failed.first() {
            let connection = run.targets()[*at].connection.clone();
            let first = format!("{}: {message}", run.targets()[*at].label());
            self.report_warning(Area::Query, Some(&connection), t!("multi_run.logged_failures", failed = failed.len(), total = results.len(), first = first).into_owned());
        }
        // A write that is not held back in a transaction changed the server: what the tree lists and the open tables show may be out of date.
        if wrote && !results.iter().any(|result| result.tx == Tx::Open) {
            self.refresh_after_multi_run(&run, cx);
        }
        if let Some(view) = self.multi_runs.get(&tab_id).cloned() {
            view.update(cx, |view, cx| view.finished(cx));
        }
        cx.notify();
    }

    /// The namespaces whose targets ended with something kept (done, and committed when they were in a transaction).
    fn refresh_after_multi_run(&mut self, run: &Run, cx: &mut Context<Self>) {
        let kept: Vec<Namespace> = run.snapshot().iter().zip(run.targets()).filter(|(result, _)| result.status == runner::Status::Done && matches!(result.tx, Tx::None | Tx::Committed)).map(|(_, target)| target.clone()).collect();
        let mut connections: Vec<String> = Vec::new();
        for target in &kept {
            let database = NavigatorNodeId::Database { connection: target.connection.clone(), database: target.database.clone() };
            // A target with no schema is a whole database (SQL Server): any of its loaded schemas may have changed.
            let schemas: Vec<String> = if target.schema.is_empty() {
                self.navigator.loaded_children(&database).into_iter().flatten().filter_map(|child| if let NavigatorNodeId::Schema { schema, .. } = child { Some(schema.clone()) } else { None }).collect()
            } else {
                vec![target.schema.clone()]
            };
            let mut nodes: Vec<NavigatorNodeId> = vec![database.clone()];
            for schema in schemas.into_iter().filter(|schema| !schema.is_empty()) {
                nodes.push(NavigatorNodeId::Schema { connection: target.connection.clone(), database: target.database.clone(), schema: schema.clone() });
                nodes.extend(ObjectGroup::ALL.into_iter().map(|group| navigator::object_group_id(&target.connection, &target.database, &schema, group)));
            }
            for node in nodes {
                self.reload_navigator_node(&node, cx);
            }
            self.invalidate_table_properties(&if target.schema.is_empty() { database } else { NavigatorNodeId::Schema { connection: target.connection.clone(), database: target.database.clone(), schema: target.schema.clone() } });
            if !connections.contains(&target.connection) {
                connections.push(target.connection.clone());
            }
        }
        let open: Vec<u64> = self.workspace.tabs().iter().filter(|tab| tab.query_mode.is_table_data() && connections.contains(&tab.connection_id) && !self.workspace.tab_has_staged_changes(tab.id)).map(|tab| tab.id).collect();
        for id in open {
            self.rerun_shown_result(id, false, cx);
        }
    }

    /// Commit all or Roll back all: ends every transaction that waits for the decision, off the UI thread.
    pub(super) fn end_multi_run_transactions(&mut self, tab_id: u64, commit: bool, cx: &mut Context<Self>) {
        let Some(run) = self.multi_run_controls.get(&tab_id).cloned() else { return };
        let Some(view) = self.multi_runs.get(&tab_id).cloned() else { return };
        let (tick, ticks) = smol::channel::bounded::<()>(1);
        let worker_run = Arc::clone(&run);
        let work = cx.background_executor().spawn(async move {
            smol::unblock(move || {
                runner::end_transactions(&worker_run, commit, &|| {
                    let _ = tick.try_send(());
                })
            })
            .await
        });
        let ticking = view.downgrade();
        cx.spawn(async move |_, cx| {
            while ticks.recv().await.is_ok() {
                if ticking.update(cx, |view, cx| view.tick(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            work.await;
            let _ = this.update(cx, |this, cx| {
                if commit {
                    if let Some(run) = this.multi_run_controls.get(&tab_id).cloned() {
                        this.refresh_after_multi_run(&run, cx);
                    }
                }
                if let Some(view) = this.multi_runs.get(&tab_id).cloned() {
                    view.update(cx, |view, cx| view.finished(cx));
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// A tab that goes away takes its run with it: what runs is cancelled, the transactions that wait are rolled back.
    pub(in crate::app) fn cancel_multi_run_of_tab(&mut self, tab_id: u64) {
        if let Some(run) = self.multi_run_controls.remove(&tab_id) {
            std::thread::spawn(move || {
                run.cancel();
                runner::end_transactions(&run, false, &|| {});
            });
        }
    }

    /// What closing the tab would cut off: a run that is going, or transactions that wait for the decision.
    pub(in crate::app) fn multi_run_busy(&self, tab_id: u64) -> Option<MultiRunBusy> {
        let run = self.multi_run_controls.get(&tab_id)?;
        if !run.is_finished() {
            return Some(MultiRunBusy::Running);
        }
        let open = run.open_transactions();
        (open > 0).then_some(MultiRunBusy::OpenTransactions(open))
    }
}

/// What closing a Run on Databases tab would cut off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum MultiRunBusy {
    Running,
    OpenTransactions(usize),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(database: &str, schema: &str) -> Namespace {
        Namespace { connection: "c".into(), database: database.into(), schema: schema.into() }
    }

    #[test]
    fn sql_server_offers_its_databases_as_targets_and_no_schema_rows() {
        let listed = vec![at("sales", "dbo"), at("sales", "audit"), at("hr", "dbo")];
        assert_eq!(run_targets(ConnectionKind::Mssql, listed), [at("sales", ""), at("hr", "")]);
        // The namespace of the editor is the same target as the database's rows.
        assert_eq!(run_target(ConnectionKind::Mssql, at("sales", "dbo")), at("sales", ""));
    }

    #[test]
    fn the_engines_whose_session_can_work_in_a_schema_keep_one_target_per_schema() {
        let listed = vec![at("db", "a"), at("db", "b"), at("db2", "a")];
        for kind in [ConnectionKind::Postgres, ConnectionKind::Oracle, ConnectionKind::Db2, ConnectionKind::Duckdb, ConnectionKind::Mysql] {
            assert_eq!(run_targets(kind, listed.clone()), listed, "{kind:?}");
        }
    }
}
