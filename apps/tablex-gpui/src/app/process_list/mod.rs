//! Process List: the sessions running on a server, and a way to cancel a query or kill a session. "Process List" in a connection's
//! menu and in the command palette opens one tab per connection.
//!
//! * `engine`: per kind of server, as data: the query that lists the sessions, the columns, and the statements of the actions
//!   (PostgreSQL, MySQL, MariaDB, SQL Server, Oracle, Db2, Firebird, ClickHouse; MongoDB's `$currentOp` / `killOp` and Redis' `CLIENT LIST` /
//!   `CLIENT KILL` are commands the tab's session of those kinds sends);
//! * `session`: the session of the tab's own it reads and acts through, off the UI thread;
//! * `view`: the tab.
//!
//! Safety. Reading is harmless; acting is not, so an action goes through a dialog that shows the statement, a read-only connection
//! (Settings › Connection types) cannot act, and a Production connection (or one that confirms executions) wants its explicit
//! confirmation ticked first, the same gates as the structure editor's.

mod engine;
mod session;
mod view;

use std::collections::HashMap;

use gpui::{Context, Entity, Window};

use super::*;
pub(in crate::app) use engine::{parse_version, ProcessEngine};

/// The text of a word of the engine tables (column titles, the action labels and questions, kept in English in their statics)
/// in the interface language.
pub(super) fn pl(english: &str) -> std::borrow::Cow<'static, str> {
    match english {
        "User" => t!("process_list.col_user"),
        "Database" => t!("process_list.col_database"),
        "State" => t!("process_list.col_state"),
        "Duration" => t!("process_list.col_duration"),
        "Query" => t!("process_list.col_query"),
        "Application" => t!("process_list.col_application"),
        "Client" => t!("process_list.col_client"),
        "Wait" => t!("process_list.col_wait"),
        "Backend start" => t!("process_list.col_backend_start"),
        "Transaction start" => t!("process_list.col_transaction_start"),
        "Query start" => t!("process_list.col_query_start"),
        "Command" => t!("process_list.col_command"),
        "Time" => t!("process_list.col_time"),
        "Host" => t!("process_list.col_host"),
        "Query ID" => t!("process_list.col_query_id"),
        "Elapsed" => t!("process_list.col_elapsed"),
        "Address" => t!("process_list.col_address"),
        "Read rows" => t!("process_list.col_read_rows"),
        "Memory" => t!("process_list.col_memory"),
        "Session" => t!("process_list.col_session"),
        "Login" => t!("process_list.col_login"),
        "Status" => t!("process_list.col_status"),
        "Program" => t!("process_list.col_program"),
        "Blocked by" => t!("process_list.col_blocked_by"),
        "Lock type" => t!("process_list.col_lock_type"),
        "Object" => t!("process_list.col_object"),
        "Mode" => t!("process_list.col_mode"),
        "Granted" => t!("process_list.col_granted"),
        "Details" => t!("process_list.col_lock_detail"),
        "Waiting since" => t!("process_list.col_waiting_since"),
        "Operation ID" => t!("process_list.col_operation_id"),
        "Type" => t!("process_list.col_type"),
        "Namespace" => t!("process_list.col_namespace"),
        "Name" => t!("process_list.col_name"),
        "Age" => t!("process_list.col_age"),
        "Idle" => t!("process_list.col_idle"),
        "Flags" => t!("process_list.col_flags"),
        "Cancel Query" => t!("process_list.cancel_query"),
        "Kill Session" => t!("process_list.kill_session"),
        "Cancel this query?" => t!("process_list.q_cancel_query"),
        "Kill this session?" => t!("process_list.q_kill_session"),
        "Cancel this operation?" => t!("process_list.q_cancel_operation"),
        "Kill this connection?" => t!("process_list.q_kill_connection"),
        "Kill this session? Its open transaction is rolled back." => t!("process_list.q_kill_session_rollback"),
        other => other.to_owned().into(),
    }
}
#[cfg(test)]
pub(in crate::app) use session::{InjectedSession, ProcessSession};
use session::SessionSource;
pub(in crate::app) use view::ProcessListView;
#[cfg(test)]
pub(in crate::app) use view::Snapshot;

/// What a tab says, and what a refresh gets, while its connection is closed.
const CLOSED: &str = "The connection is closed. Open it, then refresh.";

/// The entity of each Process List tab.
pub(in crate::app) type ProcessListViews = HashMap<u64, Entity<ProcessListView>>;

/// What the connection's settings say about acting on a session.
pub(super) struct ActionGate {
    /// Why acting is refused (a read-only connection); `None`: allowed.
    pub(super) read_only: Option<String>,
    /// The connection wants its explicit confirmation before it executes anything (Production, or confirm-execute).
    pub(super) needs_ack: bool,
    /// "Production · shop": the connection as the dialog names it.
    pub(super) subject: String,
}

/// An [`ActionGate`] and the connection's name as read, kept by the tab until what they were read from changes (the render asks every
/// frame; reading them builds strings).
pub(super) struct GateCache {
    pub(super) gate: ActionGate,
    /// `None`: the connection is not in the saved list.
    name: Option<String>,
    /// The connection profiles and the settings the gate was read from.
    policy: u64,
    settings: std::sync::Arc<crate::settings::Settings>,
}

impl GateCache {
    /// The connection's saved name; `None`: it is not in the saved list.
    pub(super) fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }
}

impl AppRoot {
    /// Whether the connection has sessions, operations or clients to list.
    pub(in crate::app) fn process_list_supported(&self, connection: &str) -> bool {
        self.saved_connections.iter().find(|saved| saved.matches_id(connection)).is_some_and(|saved| ProcessEngine::for_connection(saved).is_some())
    }

    /// What `connection`'s settings allow: read-only refuses, Production asks for its confirmation.
    pub(super) fn process_list_action_gate(&self, connection: &str) -> ActionGate {
        self.connection_action_gate(connection, tstatic!("process_list.cancelling_queries_and_killing"))
    }

    /// [`Self::process_list_action_gate`] for any action that changes a server: `what` names it in the read-only refusal.
    pub(super) fn connection_action_gate(&self, connection: &str, what: &str) -> ActionGate {
        let effective = self.effective_for(connection);
        let production = effective.connection_type.as_ref().is_some_and(|ty| ty.is_production());
        ActionGate {
            read_only: self.read_only_connection_message(connection, what),
            needs_ack: effective.confirm_execute || production,
            subject: self.connection_subject(connection, &effective),
        }
    }

    /// The gate and name of `connection` as they are now.
    pub(super) fn process_list_gate_cache(&self, connection: &str) -> GateCache {
        #[cfg(test)]
        self.process_list_gate_reads.set(self.process_list_gate_reads.get() + 1);
        self.connection_gate_cache(connection, tstatic!("process_list.cancelling_queries_and_killing"))
    }

    /// [`Self::process_list_gate_cache`] for any action that changes a server (see [`Self::connection_action_gate`]).
    pub(super) fn connection_gate_cache(&self, connection: &str, what: &str) -> GateCache {
        GateCache {
            gate: self.connection_action_gate(connection, what),
            name: self.saved_connections.iter().find(|saved| saved.matches_id(connection)).map(|saved| saved.name.clone()),
            policy: self.connection_policy.revision(),
            settings: std::sync::Arc::clone(&self.settings),
        }
    }

    /// `cache` still says what the connection's profile, the settings and the saved list say (no allocation).
    pub(super) fn process_list_gate_current(&self, connection: &str, cache: &GateCache) -> bool {
        cache.policy == self.connection_policy.revision()
            && std::sync::Arc::ptr_eq(&cache.settings, &self.settings)
            && self.saved_connections.iter().find(|saved| saved.matches_id(connection)).map(|saved| saved.name.as_str()) == cache.name.as_deref()
    }

    /// The tab is the one shown in a pane.
    pub(super) fn process_list_shown(&self, tab_id: u64) -> bool {
        self.workspace.panes().panes().any(|pane| pane.active() == Some(tab_id))
    }

    /// The connection is open (a fixture's has no driver session to look for; a Redis fixture's status says).
    fn process_list_connected(&self, connection: &str) -> bool {
        let redis = self.saved_connections.iter().find(|saved| saved.matches_id(connection)).is_some_and(|saved| saved.kind == ConnectionKind::Redis);
        if redis { self.redis_panel_connected(connection) } else { self.scenario_ui.service.is_some() || self.driver_runtime.sessions.contains_key(connection) }
    }

    /// Where the tab of `connection` gets its session: a second one of the connection (never a SQL tab's). A connection that is not open
    /// has none, so nothing is read or run through a tab after Disconnect.
    pub(super) fn process_list_source(&self, connection: &str) -> Result<SessionSource, String> {
        if !self.process_list_connected(connection) {
            return Err(CLOSED.to_owned());
        }
        #[cfg(test)]
        if let Some(make) = &self.process_list_injected {
            return Ok(SessionSource::Injected(std::sync::Arc::clone(make)));
        }
        let saved = self.saved_connections.iter().find(|saved| saved.matches_id(connection)).cloned().ok_or(t!("process_list.this_connection_no_longer_exists"))?;
        let spec = match saved.kind {
            ConnectionKind::Redis => self.secondary_session_spec_needing(&saved, connection, engine_driver_api::Capability::QueryRedisCommand, &t!("process_list.redis_driver_too_old")),
            ConnectionKind::Mongodb => self.secondary_session_spec_needing(&saved, connection, engine_driver_api::Capability::MongoCommand, &t!("process_list.mongo_driver_too_old")),
            _ => self.secondary_session_spec(&saved, connection),
        };
        spec.map(|spec| SessionSource::Driver(Box::new(spec), saved.kind))
    }

    /// "Process List" of a connection: its tab (one per connection), read from the server.
    pub(in crate::app) fn open_process_list(&mut self, connection: &str, window: &mut Window, cx: &mut Context<Self>) {
        let engine = self.saved_connections.iter().find(|saved| saved.matches_id(connection)).map(ProcessEngine::for_connection);
        let engine = match engine {
            None => return self.process_list_notice(tstatic!("process_list.this_connection_no_longer_exists"), cx),
            Some(None) => return self.process_list_notice(tstatic!("process_list.process_list_covers_postgresql_mysql"), cx),
            Some(Some(engine)) => engine,
        };
        if !self.process_list_connected(connection) {
            return self.process_list_notice(tstatic!("process_list.open_the_connection_first_its"), cx);
        }
        let existing = self.workspace.tabs().iter().find(|tab| tab.kind == TabKind::ProcessList && tab.connection_id == connection).map(|tab| tab.id);
        if let Some(tab_id) = existing {
            return self.activate_tab_ui(tab_id, cx);
        }
        let tab_id = self.workspace.open_process_list_tab(connection, tstatic!("process_list.process_list"));
        let root = cx.entity().downgrade();
        let connection_id = connection.to_owned();
        let view = cx.new(|cx| ProcessListView::new(root, tab_id, connection_id.clone(), engine, window, cx));
        self.process_lists.insert(tab_id, view.clone());
        self.activate_tab_ui(tab_id, cx);
        let source = self.process_list_source(&connection_id);
        view.update(cx, |view, cx| view.start(source, cx));
        cx.notify();
    }

    /// The connection's session is going (Disconnect, a lost or replaced session): each of its tabs lets go of its own session and stops
    /// its clock, and says so.
    pub(super) fn process_list_connection_released(&mut self, connection: &str, cx: &mut Context<Self>) {
        for view in self.process_list_views_of(connection) {
            view.update(cx, |view, cx| view.connection_released(cx));
        }
    }

    /// The connection is open again: its tabs read again and take their clock back.
    pub(super) fn process_list_connection_reopened(&mut self, connection: &str, cx: &mut Context<Self>) {
        for view in self.process_list_views_of(connection) {
            // Handed over: the view cannot ask the app while the app is being updated.
            let source = self.process_list_source(connection);
            view.update(cx, |view, cx| view.connection_reopened(source, cx));
        }
    }

    fn process_list_views_of(&self, connection: &str) -> Vec<Entity<ProcessListView>> {
        self.workspace
            .tabs()
            .iter()
            .filter(|tab| tab.kind == TabKind::ProcessList && tab.connection_id == connection)
            .filter_map(|tab| self.process_lists.get(&tab.id).cloned())
            .collect()
    }

    fn process_list_notice(&mut self, text: &str, cx: &mut Context<Self>) {
        self.sidebar.notice = Some(text.to_owned());
        cx.notify();
    }

    /// The command palette's: the active tab's connection, else the one selected in the navigator.
    pub(in crate::app) fn open_process_list_from_context(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.accounts_connection_from_context() {
            Some(connection) => self.open_process_list(&connection, window, cx),
            None => self.process_list_notice(tstatic!("process_list.select_a_connection_in_the_navigator"), cx),
        }
    }
}
