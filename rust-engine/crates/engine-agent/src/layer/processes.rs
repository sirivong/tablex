//! `list_processes` and `kill_process`: the sessions a server runs, and ending one of them or the
//! statement it runs. The statements are tablex's own (see [`crate::processes`]), run through the
//! connection's shared session with the layer's busy flag, statement timeout and cancellation; the
//! list runs read-only, a kill is a change put to the user (always: ending somebody's session is
//! dangerous), refused on a production connection and below `read_write`, and audited before it runs.

use super::*;
use crate::processes::{self, KillMode, MAX_PROCESSES};
use crate::stats;
use crate::tools::{KillProcessRequest, KillProcessResult, ListProcessesRequest, ListProcessesResult, ServerStatsResult};
use std::time::{SystemTime, UNIX_EPOCH};

/// Sessions a call returns when it names no `limit`.
const DEFAULT_PROCESSES: usize = 100;

impl ToolLayer {
    /// Runs one statement of tablex's own on the connection's session: busy-checked, cancellable
    /// and bound by the statement timeout. `change` is a statement that changes the server (a kill),
    /// not run read-only and sent as confirmed (the user said yes to exactly this text).
    fn run_own_statement(
        &self,
        info: &ConnectionInfo,
        slot: &OpenSession,
        text: &str,
        rows: usize,
        change: bool,
        cancel: &CancelToken,
    ) -> Result<QueryResult, AgentError> {
        self.run_own_statement_in(info, slot, text, None, rows, change, cancel)
    }

    /// [`run_own_statement`](Self::run_own_statement) in `database` (the session's own when `None`).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_own_statement_in(
        &self,
        info: &ConnectionInfo,
        slot: &OpenSession,
        text: &str,
        database: Option<&str>,
        rows: usize,
        change: bool,
        cancel: &CancelToken,
    ) -> Result<QueryResult, AgentError> {
        // The text of one cell may be all of `CLIENT LIST` or `INFO`: the cell limit is the result's.
        let limits = Limits { max_cell_bytes: self.limits.max_result_bytes, ..self.limits.clone() };
        self.run_own_statement_within(info, slot, text, database, self.limits.rows_for(Some(rows)), &limits, change, cancel)
    }

    /// [`run_own_statement_in`](Self::run_own_statement_in) with result limits of the caller's own.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_own_statement_within(
        &self,
        info: &ConnectionInfo,
        slot: &OpenSession,
        text: &str,
        database: Option<&str>,
        row_limit: usize,
        limits: &Limits,
        change: bool,
        cancel: &CancelToken,
    ) -> Result<QueryResult, AgentError> {
        let Some(_busy) = BusyGuard::acquire(&slot.busy) else {
            return Err(AgentError::Limit(
                "another statement is still running on this connection; wait for it or cancel it".into(),
            ));
        };
        let _active = ActiveStatement::begin(slot, cancel)?;
        let timeout = info.statement_timeout(&self.limits);
        let watchdog = Watchdog::arm(cancel, timeout);
        let outcome = slot.session.run(
            &RunRequest {
                language: slot.info.language,
                text,
                database,
                limits,
                row_limit,
                confirmed: change,
                read_only: !change,
            },
            cancel,
        );
        drop(watchdog);
        outcome.map_err(|error| match error {
            AgentError::Cancelled if cancel.timed_out() => AgentError::Limit(format!(
                "the statement was cancelled after the {} s statement timeout",
                timeout.as_secs()
            )),
            error => error,
        })
    }

    /// One MongoDB command of tablex's own on the `admin` database: busy-checked, cancellable and
    /// bound by the statement timeout. `write` goes through [`Session::mongo_write`] (a `killOp`).
    fn run_own_mongo(
        &self,
        info: &ConnectionInfo,
        slot: &OpenSession,
        command: &Value,
        write: bool,
        cancel: &CancelToken,
    ) -> Result<Value, AgentError> {
        let Some(_busy) = BusyGuard::acquire(&slot.busy) else {
            return Err(AgentError::Limit(
                "another statement is still running on this connection; wait for it or cancel it".into(),
            ));
        };
        let _active = ActiveStatement::begin(slot, cancel)?;
        let timeout = info.statement_timeout(&self.limits);
        let watchdog = Watchdog::arm(cancel, timeout);
        let outcome = if write {
            slot.session.mongo_write("admin", command, timeout, cancel)
        } else {
            slot.session.mongo_command("admin", command, timeout, cancel)
        };
        drop(watchdog);
        outcome.map_err(|error| match error {
            AgentError::Cancelled if cancel.timed_out() => AgentError::Limit(format!(
                "the statement was cancelled after the {} s statement timeout",
                timeout.as_secs()
            )),
            error => error,
        })
    }

    pub(super) fn list_processes(
        &self,
        request: ListProcessesRequest,
        cancel: &CancelToken,
        trace: &mut Trace,
    ) -> Result<ListProcessesResult, AgentError> {
        Self::check_not_cancelled(cancel)?;
        let (info, _access) = self.authorize(ToolName::ListProcesses, &request.connection_id)?;
        Self::check_database(request.database.as_deref())?;
        let slot = self.open_slot(&info, trace)?;
        Self::require_locked_file_access(&slot, ToolName::ListProcesses)?;
        let kind = slot.info.kind;
        if let Some(why) = processes::not_applicable(kind) {
            return Err(AgentError::Unsupported(format!("list_processes: {why}")));
        }
        let limit = request.limit.unwrap_or(DEFAULT_PROCESSES).clamp(1, MAX_PROCESSES);
        let redact = |text: &str| slot.masks.redact(text);
        let (mut processes, more) = match kind {
            ConnectionKind::MongoDb | ConnectionKind::Redis => {
                if request.database.is_some() {
                    return Err(AgentError::invalid("`database` filters the sessions of SQL servers only"));
                }
                if kind == ConnectionKind::MongoDb {
                    let command = processes::mongo_list_command();
                    trace.statement = Some(command.to_string());
                    let reply = self.run_own_mongo(&info, &slot, &command, false, cancel)?;
                    if reply["ok"].as_f64().is_some_and(|ok| ok == 0.0) || reply.get("errmsg").is_some() {
                        return Err(AgentError::Unsupported(format!(
                            "the server did not list its operations: {}",
                            clean(reply["errmsg"].as_str().unwrap_or("no reason given (it may not support $currentOp, or the user lacks the inprog privilege)"), 300)
                        )));
                    }
                    (processes::mongo_items(&reply, &redact, &|text, max| clean(text, max)), false)
                } else {
                    trace.statement = Some("CLIENT LIST".to_owned());
                    // Every node of a cluster lists its own clients; one server answers as it always did.
                    let result = self
                        .run_own_statement_in(&info, &slot, "CLIENT LIST", Some(&processes::redis_each_node()), 5000, false, cancel)
                        .map_err(|error| match error {
                            AgentError::Driver { code, message, retryable } => AgentError::Driver {
                                code,
                                message: format!("{message}. A Redis driver older than 0.1.4 does not allow CLIENT LIST: update the Redis driver in tablex's Driver Manager"),
                                retryable,
                            },
                            other => other,
                        })?;
                    match processes::per_node(&result) {
                        Some(nodes) => (processes::redis_items_of_nodes(&nodes, &|text, max| clean(text, max)), result.truncated),
                        None => {
                            let text = result.rows.iter().flatten().cloned().collect::<Vec<_>>().join("\n");
                            (processes::redis_items(&text, &|text, max| clean(text, max)), result.truncated)
                        }
                    }
                }
            }
            _ => {
                let Some(sql) = processes::list_sql(kind, request.database.as_deref())? else {
                    return Err(AgentError::Unsupported(format!(
                        "list_processes is not available on {} connections",
                        kind.display_name()
                    )));
                };
                trace.statement = Some(sql.clone());
                // One more than asked for: that it came says there are more.
                let result = self.run_own_statement(&info, &slot, &sql, limit + 1, false, cancel)?;
                (processes::items(&result, &redact, &|text, max| clean(text, max)), result.truncated)
            }
        };
        let truncated = processes.len() > limit || more;
        processes.truncate(limit);
        trace.rows = Some(processes.len() as u64);
        let note = match kind {
            ConnectionKind::PostgreSql => Some("the server shows other users' sessions in full only to a role that may (pg_read_all_stats, a superuser)"),
            ConnectionKind::Mssql => Some("without the VIEW SERVER STATE permission the server shows a login its own sessions only"),
            ConnectionKind::Oracle => Some("reading the session views needs SELECT_CATALOG_ROLE"),
            ConnectionKind::MongoDb => Some("seeing other users' operations needs the inprog privilege (clusterMonitor); only an operation can be cancelled (killOp), a client's connection stays"),
            ConnectionKind::Redis => Some("clients, not statements: the `query` is the last command, `seconds` the age of the connection; needs a Redis driver of 0.1.4 or later. On a cluster every node lists its own clients: an `id` is `number@host:port`, and the `own` ones are this call's own connections"),
            ConnectionKind::Db2 => Some("reading the monitoring functions needs the EXECUTE privilege on MON_GET_CONNECTION, SYSIBMADM.MON_CURRENT_SQL and SYSIBMADM.MON_LOCKWAITS and one of DATAACCESS, DBADM, SQLADM or WLMADM; Db2 can only end a session (terminate), not stop its statement"),
            ConnectionKind::Firebird => Some("an attachment is listed with its oldest active statement; an account that is not SYSDBA or the owner of the database sees its own attachments only, and can end only those"),
            ConnectionKind::Trino => Some("queries, not sessions (a Trino session lives in the client): the queries of the cluster that are not over; seeing other users' queries and stopping them needs the right access control rules"),
            _ => None,
        };
        Ok(ListProcessesResult {
            connection_id: info.id,
            kind,
            count: processes.len(),
            processes,
            truncated,
            sampled_at: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_secs()),
            note: note.map(str::to_owned),
        })
    }

    pub(super) fn server_stats(
        &self,
        connection_id: &str,
        cancel: &CancelToken,
        trace: &mut Trace,
    ) -> Result<ServerStatsResult, AgentError> {
        Self::check_not_cancelled(cancel)?;
        let (info, _access) = self.authorize(ToolName::ServerStats, connection_id)?;
        let slot = self.open_slot(&info, trace)?;
        Self::require_locked_file_access(&slot, ToolName::ServerStats)?;
        let kind = slot.info.kind;
        if let Some(why) = stats::not_available(kind) {
            return Err(AgentError::Unsupported(format!("server_stats: {why}")));
        }
        let mut redis_info = None;
        let (stats, note) = match kind {
            ConnectionKind::MongoDb => {
                let command = serde_json::json!({"serverStatus": 1});
                trace.statement = Some(command.to_string());
                let reply = self.run_own_mongo(&info, &slot, &command, false, cancel)?;
                (stats::mongo_items(&reply)?, Some("needs the clusterMonitor role; a compatible server that has no serverStatus answers fewer numbers"))
            }
            ConnectionKind::Redis => {
                trace.statement = Some("INFO".to_owned());
                // Every master of a cluster answers, and the numbers are added up (the uptime is the shortest).
                let result = self.run_own_statement_in(&info, &slot, "INFO", Some(&processes::redis_each_master()), 1000, false, cancel)?;
                match processes::per_node(&result) {
                    Some(nodes) => (
                        stats::redis_items_summed(nodes.iter().map(|(_, text)| text.as_str())),
                        Some("a cluster: the numbers of its masters added up, the uptime the shortest of them; replication is per node and not shown"),
                    ),
                    None => {
                        let text = result.rows.iter().flatten().cloned().collect::<Vec<_>>().join("\n");
                        let items = stats::redis_items(&text);
                        redis_info = Some(text);
                        (items, None)
                    }
                }
            }
            _ => {
                let Some((sql, map)) = stats::sql(kind) else {
                    return Err(AgentError::Unsupported(format!("server_stats is not available on {} connections", kind.display_name())));
                };
                trace.statement = Some(clean(sql, 300));
                let result = self.run_own_statement(&info, &slot, sql, 200, false, cancel)?;
                let note = match kind {
                    ConnectionKind::Mssql => Some("needs VIEW SERVER STATE (VIEW SERVER PERFORMANCE STATE on SQL Server 2022 and later); the `*_total` ones are cumulative counters the server counts per second since start"),
                    ConnectionKind::Oracle => Some("needs SELECT_CATALOG_ROLE"),
                    ConnectionKind::Db2 => Some("needs EXECUTE on MON_GET_DATABASE and MON_GET_TRANSACTION_LOG and one of DATAACCESS, DBADM, SQLADM or WLMADM; the counters are totals since the database was activated"),
                    ConnectionKind::Firebird => Some("the counters are totals of the database since its first attachment opened it, and start again when the last one leaves; `transactions_total` counts the transactions started, `oldest_active_transaction_gap` how many started since the oldest active one (a gap that keeps growing is a transaction holding back garbage collection); an account that is not SYSDBA or the owner sees its own attachments only"),
                    ConnectionKind::Trino => Some("the queries of the cluster by state, as the coordinator remembers them (its history is bounded; this call's own query is among the running ones), and its workers"),
                    _ => None,
                };
                (stats::from_rows(kind, map, &result.rows), note)
            }
        };
        // The replication numbers are an extra: what goes wrong reading them (no privilege, an older server, nothing replicates) is a
        // line of the note, never a failed call.
        let mut stats = stats;
        let (replication, replication_note) = self.replication_stats(&info, &slot, kind, redis_info.as_deref(), cancel);
        stats.extend(replication);
        let note = match (note, replication_note) {
            (Some(note), Some(extra)) => Some(format!("{note}; replication: {extra}")),
            (Some(note), None) => Some(note.to_owned()),
            (None, Some(extra)) => Some(format!("replication: {extra}")),
            (None, None) => None,
        };
        trace.rows = Some(stats.len() as u64);
        Ok(ServerStatsResult {
            connection_id: info.id,
            kind,
            stats,
            sampled_at: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_secs()),
            note,
        })
    }

    /// The `replication_*` numbers of the server (see [`stats`]), read-only, and a line for what could not be read.
    fn replication_stats(
        &self,
        info: &ConnectionInfo,
        slot: &OpenSession,
        kind: ConnectionKind,
        redis_info: Option<&str>,
        cancel: &CancelToken,
    ) -> (Vec<stats::StatItem>, Option<String>) {
        let words = |error: &AgentError| error.to_string().lines().next().unwrap_or_default().to_owned();
        match kind {
            ConnectionKind::MongoDb => {
                let command = serde_json::json!({"replSetGetStatus": 1});
                match self.run_own_mongo(info, slot, &command, false, cancel) {
                    Ok(reply) => match stats::mongo_replication_items(&reply) {
                        Ok(items) => (items, None),
                        Err(note) => (Vec::new(), Some(note)),
                    },
                    Err(error) => (Vec::new(), Some(words(&error))),
                }
            }
            ConnectionKind::Redis => (redis_info.map(stats::redis_replication_items).unwrap_or_default(), None),
            ConnectionKind::MySql | ConnectionKind::MariaDb => {
                // The statement of today first, the one of before the rename when the server does not know it.
                let first_ok = |statements: [&str; 2]| {
                    let mut failure = None;
                    for sql in statements {
                        match self.run_own_statement(info, slot, sql, 200, false, cancel) {
                            Ok(result) => return Ok(result),
                            Err(error) => failure = failure.or(Some(error)),
                        }
                    }
                    Err(failure.expect("two statements"))
                };
                match first_ok(stats::replica_status_sql(kind)) {
                    Ok(status) => {
                        let hosts = first_ok(stats::replica_hosts_sql(kind)).ok();
                        (stats::mysql_replication_items(&status, hosts.as_ref()), None)
                    }
                    Err(error) => (Vec::new(), Some(format!("needs REPLICATION CLIENT; {}", words(&error)))),
                }
            }
            _ => match stats::replication_sql(kind) {
                Some(sql) => match self.run_own_statement(info, slot, sql, 50, false, cancel) {
                    Ok(result) => (stats::from_rows(kind, &[], &result.rows), None),
                    Err(error) => (Vec::new(), Some(words(&error))),
                },
                None => (Vec::new(), None),
            },
        }
    }

    pub(super) fn kill_process(
        &self,
        request: KillProcessRequest,
        cancel: &CancelToken,
        trace: &mut Trace,
    ) -> Result<KillProcessResult, AgentError> {
        const WHAT: &str = "session kill";
        Self::check_not_cancelled(cancel)?;
        let (info, _access) = self.authorize(ToolName::KillProcess, &request.connection_id)?;
        // Ending somebody's session on a production server is never an agent's to do.
        if info.connection_type.production {
            return Err(AgentError::AccessDenied(format!(
                "connection `{}` is of the production type `{}`: kill_process is never available on it. Ask the user to do it in tablex",
                clean_name(&info.name, MAX_NAME_CHARS),
                clean_name(&info.connection_type.name, MAX_NAME_CHARS)
            )));
        }
        if info.allowed_databases.is_some() {
            return Err(AgentError::AccessDenied(format!(
                "connection `{}` is limited to some databases, and a session may belong to another one: kill_process is not available on it. Only the user can change that in tablex (the connection's `agent.databases` override)",
                clean_name(&info.name, MAX_NAME_CHARS)
            )));
        }
        let slot = self.open_slot(&info, trace)?;
        Self::require_locked_file_access(&slot, ToolName::KillProcess)?;
        let kind = slot.info.kind;
        let available = processes::modes(kind);
        if available.is_empty() {
            return Err(AgentError::Unsupported(match processes::not_applicable(kind) {
                Some(why) => format!("kill_process: {why}"),
                None => format!("kill_process is not available on {} connections", kind.display_name()),
            }));
        }
        let mode = match request.mode {
            Some(mode) if available.contains(&mode) => mode,
            Some(mode) => {
                return Err(AgentError::invalid(format!(
                    "{} has no `{}` for a session; it has {}",
                    kind.display_name(),
                    mode.as_str(),
                    available.iter().map(|mode| format!("`{}`", mode.as_str())).collect::<Vec<_>>().join(" and ")
                )))
            }
            None => available[0],
        };
        let id = request.id.trim();
        let statement = processes::action_sql(kind, id, mode)?;
        // A client of a cluster node (`42@host:port`) is ended on its node, whose id it is.
        let node = if kind == ConnectionKind::Redis { processes::redis_client_id(id)?.1 } else { None };
        let node_target = node.map(processes::redis_on_node);
        let shown = clean(&statement, 500);
        trace.statement = Some(shown.clone());
        // Never the session this call itself runs on.
        if let Some(own_sql) = processes::own_id_sql(kind) {
            let own = self.run_own_statement_in(&info, &slot, own_sql, node_target.as_deref(), 1, false, cancel)?;
            let number = if kind == ConnectionKind::Redis { processes::redis_client_id(id)?.0 } else { id };
            if own.rows.first().and_then(|row| row.first()).is_some_and(|own| own.trim() == number) {
                return Err(AgentError::invalid(
                    "that is the session this connection's tools run on: kill_process never ends it (close_session does)",
                ));
            }
        }
        let reason = match mode {
            KillMode::Cancel => "stops the statement another session is running",
            KillMode::Terminate => "ends another session of the server and rolls back what it had open",
        };
        if !self.approver.allows_dangerous(&info) {
            return Err(self.dangerous_not_run(WHAT, reason, &info));
        }
        // No point asking the user for a change that could not be audited.
        if self.audit.as_ref().is_some_and(|audit| !audit.is_healthy()) {
            return Err(AgentError::AuditUnavailable);
        }
        let name = clean_name(&info.name, MAX_NAME_CHARS);
        let approval = WriteApproval {
            connection_id: &info.id,
            connection_name: &name,
            connection_type: &info.connection_type.name,
            production: info.connection_type.production,
            language: slot.info.language,
            database: None,
            collection: None,
            statement: &shown,
            script: None,
            dangerous: Some(reason),
            approval: info.approval_level(),
            change: crate::policy::ChangeKind::Data,
            transaction: None,
        };
        self.ask_approval(ToolName::KillProcess, &info, &slot, &approval, WHAT, "approved", cancel, trace)?;
        // Audited BEFORE it runs: a kill that cannot be recorded is not sent.
        if let Some(audit) = &self.audit {
            let mut entry = AuditEntry::now(&self.front_end, ToolName::KillProcess.as_str()).with_origin(&trace.origin);
            entry.connection_id = Some(info.id.chars().take(128).collect());
            entry.statement = Some(slot.masks.redact(&shown));
            entry.outcome = "started".into();
            entry.approval = trace.approval.clone();
            if audit.record_blocking(entry).is_err() {
                return Err(AgentError::AuditUnavailable);
            }
        }
        let result = if kind == ConnectionKind::MongoDb {
            let command: Value = serde_json::from_str(&statement)
                .map_err(|error| AgentError::Internal(format!("the killOp command is not JSON: {error}")))?;
            let reply = self.run_own_mongo(&info, &slot, &command, true, cancel)?;
            if reply["ok"].as_f64().is_some_and(|ok| ok == 0.0) {
                return Err(AgentError::Unsupported(format!(
                    "the server refused killOp: {}",
                    clean(reply["errmsg"].as_str().unwrap_or("no reason given"), 300)
                )));
            }
            crate::result::QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
                row_count: 0,
                truncated: false,
                truncation: None,
                cells_truncated: 0,
                affected_rows: Some(1),
                row_limit: 0,
                read_only_enforced: false,
                elapsed_ms: 0,
                paging: Default::default(),
            }
        } else {
            match self.run_own_statement_in(&info, &slot, &statement, node_target.as_deref(), 5, true, cancel) {
                Ok(result) => result,
                // Oracle answers ORA-00031 to a `KILL SESSION ... IMMEDIATE` of a session it marked but cannot end this
                // second (one that is busy in a call): the kill is accepted, and the session ends as soon as it can.
                Err(AgentError::Driver { message, .. }) if kind == ConnectionKind::Oracle && mode == KillMode::Terminate && message.contains("ORA-00031") => {
                    trace.rows = Some(1);
                    return Ok(KillProcessResult {
                        connection_id: info.id,
                        id: clean(id, 128),
                        mode,
                        done: true,
                        note: Some("Oracle marked the session for kill (ORA-00031) and ends it as soon as its current call lets it".to_owned()),
                    });
                }
                Err(AgentError::Driver { code, message, retryable }) if kind == ConnectionKind::Redis => {
                    return Err(AgentError::Driver {
                        code,
                        message: format!("{message}. A Redis driver older than 0.1.4 does not allow CLIENT KILL: update the Redis driver in tablex's Driver Manager"),
                        retryable,
                    })
                }
                Err(other) => return Err(other),
            }
        };
        // PostgreSQL answers one row for a session it found, none for one that is gone or not a client backend.
        let (done, note) = match (kind, result.rows.first().and_then(|row| row.first())) {
            (ConnectionKind::PostgreSql, None) => (false, Some("no client session has this id (it may have ended already)".to_owned())),
            (ConnectionKind::PostgreSql, Some(answer)) if answer.trim() == "false" => (
                false,
                Some("the server did not signal the session (it may have ended already, or belong to a role you cannot signal)".to_owned()),
            ),
            // A DELETE from the monitoring tables that found no row: the attachment is gone, has no active statement, or is not one
            // this account may end.
            (ConnectionKind::Firebird, _) if result.affected_rows == Some(0) => (
                false,
                Some(match mode {
                    KillMode::Cancel => "no attachment with this id is running a statement (it may have finished, or belong to another user)".to_owned(),
                    KillMode::Terminate => "no attachment with this id was found (it may have ended already, or belong to another user)".to_owned(),
                }),
            ),
            _ => (true, None),
        };
        trace.rows = Some(u64::from(done));
        Ok(KillProcessResult {
            connection_id: info.id,
            id: clean(id, 128),
            mode,
            done,
            note,
        })
    }
}
