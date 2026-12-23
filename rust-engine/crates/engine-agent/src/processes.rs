//! `list_processes` and `kill_process`: the sessions a server is running, and the statements that
//! cancel a query or end a session, per engine. Pure text: nothing here talks to a server.
//!
//! Each engine's list is one `SELECT` that answers the same nine text columns (see [`COLUMNS`]); it
//! runs read-only through the session, never through the agent policy (it is tablex's own
//! statement, not the model's). **Nothing the model or the server sent is spliced into SQL as text
//! except a session id that was checked to be digits (or `sid,serial#`, or a query id of
//! letters, digits and `_.:-`) and a database name quoted as a string literal.**
//!
//! The lists are the ones the app's Process List reads (PostgreSQL `pg_stat_activity`, MySQL and
//! MariaDB `information_schema.PROCESSLIST`, ClickHouse `system.processes`, SQL Server's session
//! views, Oracle `v$session`), plus Db2 `MON_GET_CONNECTION`, Firebird `MON$ATTACHMENTS` and Trino `system.runtime.queries`.

use crate::error::AgentError;
use crate::ports::ConnectionKind;
use crate::result::QueryResult;
use serde::{Deserialize, Serialize};

/// The first character of the `database` of a statement the layer itself sends to a Redis cluster to say where it runs (`\u{1}nodes`,
/// `\u{1}masters`, `\u{1}on host:port`). A control character: the statement tools refuse it in a database name, so it never comes from
/// a model.
pub(crate) const REDIS_TARGET: char = '\u{1}';

/// The `database` that runs a statement on every node of a cluster (`CLIENT LIST`): the page has one row per node.
pub(crate) fn redis_each_node() -> String {
    format!("{REDIS_TARGET}nodes")
}

/// The `database` that runs a statement on every master of a cluster (`INFO`).
pub(crate) fn redis_each_master() -> String {
    format!("{REDIS_TARGET}masters")
}

/// The `database` that runs a statement on the cluster node `node` (`host:port`).
pub(crate) fn redis_on_node(node: &str) -> String {
    format!("{REDIS_TARGET}on {node}")
}

/// The `(node, text)` rows of a result of a statement run on each node of a cluster; `None` for one server (no `node` column, or
/// no node named), whose result is the statement's own.
pub(crate) fn per_node(result: &QueryResult) -> Option<Vec<(String, String)>> {
    if result.columns.len() != 2 || result.columns[0].name != "node" {
        return None;
    }
    let rows: Vec<(String, String)> = result.rows.iter().filter(|row| row.len() == 2).map(|row| (row[0].clone(), row[1].clone())).collect();
    rows.iter().any(|(node, _)| !node.is_empty()).then_some(rows)
}

/// The columns every list answers, in order.
pub(crate) const COLUMNS: [&str; 9] = ["id", "user", "database", "client", "state", "seconds", "wait", "query", "own"];

/// How much of a statement a row shows.
pub const QUERY_CHARS: usize = 1000;

/// Most sessions one call returns, whatever it asks.
pub const MAX_PROCESSES: usize = 500;

/// What a kill does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KillMode {
    /// Stops the statement the session is running; the session stays.
    Cancel,
    /// Ends the session (its connection); what it had open is rolled back.
    Terminate,
}

impl KillMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cancel => "cancel",
            Self::Terminate => "terminate",
        }
    }
}

/// The modes the server of `kind` has, for the message and the default.
pub(crate) fn modes(kind: ConnectionKind) -> &'static [KillMode] {
    use ConnectionKind::*;
    use KillMode::*;
    match kind {
        PostgreSql | MySql | MariaDb | Oracle => &[Cancel, Terminate],
        ClickHouse => &[Cancel],
        Mssql | Db2 | Redis => &[Terminate],
        // `killOp` stops an operation; the client's connection stays.
        MongoDb => &[Cancel],
        // `DELETE FROM MON$STATEMENTS` stops the statement of an attachment, `DELETE FROM MON$ATTACHMENTS` ends it.
        Firebird => &[Cancel, Terminate],
        // `system.runtime.kill_query` stops a query: Trino has no session to end (the client keeps its own).
        Trino => &[Cancel],
        // No portable list of running statements, and no statement that stops one (see `not_applicable`).
        Sqlite | DuckDb | Cassandra | Elasticsearch | Kafka | Nats | Dynamodb => &[],
    }
}

/// Why `kind` has no list of sessions, or `None`.
pub(crate) fn not_applicable(kind: ConnectionKind) -> Option<&'static str> {
    match kind {
        ConnectionKind::Sqlite | ConnectionKind::DuckDb => {
            Some("SQLite and DuckDB run inside the process that opened them: there is no server with other sessions")
        }
        ConnectionKind::Cassandra => Some(
            "Cassandra and ScyllaDB have no list of running statements that CQL can read on every version, and no statement that stops one: a node's own tools (nodetool) do that",
        ),
        ConnectionKind::Elasticsearch => Some(
            "Elasticsearch and OpenSearch list the running tasks as nested JSON (`GET _tasks?detailed=true`), not as rows of sessions: send that request with execute_query, and ask the user to stop one",
        ),
        ConnectionKind::Kafka => Some(
            "Kafka has no sessions of clients to list or end: the consumer groups and their members are what `SHOW GROUPS` and `DESCRIBE GROUP <id>` answer with execute_query",
        ),
        ConnectionKind::Nats => Some(
            "a NATS server lists its connections on its monitoring endpoint (`/connz`, HTTP), not through the protocol, and a client cannot end another one",
        ),
        ConnectionKind::Dynamodb => Some(crate::dynamodb::NO_PROCESSES),
        _ => None,
    }
}

/// A database name as a string literal (the name was checked not to hold a quote, a backslash or
/// a character without a shape; a name that does is refused, not escaped).
pub(crate) fn literal(name: &str) -> Result<String, AgentError> {
    if name.chars().any(|ch| ch == '\'' || ch == '\\' || ch.is_control()) {
        return Err(AgentError::invalid("this database name cannot be used to filter the sessions"));
    }
    Ok(format!("'{name}'"))
}

/// [`literal`] as `kind` reads it: SQL Server converts a literal without `N` to the database's code page, where what that
/// page lacks becomes `?`.
pub(crate) fn literal_of(kind: ConnectionKind, name: &str) -> Result<String, AgentError> {
    let quoted = literal(name)?;
    Ok(if kind == ConnectionKind::Mssql && !name.is_ascii() { format!("N{quoted}") } else { quoted })
}

/// The comment a Trino list starts with, so that its own row is told from the others.
pub(crate) const TRINO_MARKER: &str = "/*tablex:process-list*/";

/// The statement that lists the sessions of `kind` (at most [`MAX_PROCESSES`] rows are read by the
/// caller), optionally only those of `database`. `None` for a kind that has no SQL list.
pub(crate) fn list_sql(kind: ConnectionKind, database: Option<&str>) -> Result<Option<String>, AgentError> {
    let database = database.map(|name| literal_of(kind, name)).transpose()?;
    let rejects = || AgentError::invalid("`database` filters the sessions of PostgreSQL, MySQL, MariaDB, SQL Server and ClickHouse connections only");
    Ok(Some(match kind {
        ConnectionKind::PostgreSql => format!(
            "SELECT pid::text, COALESCE(usename::text, ''), COALESCE(datname::text, ''), COALESCE(client_addr::text, ''), \
             COALESCE(state, ''), COALESCE(round(EXTRACT(EPOCH FROM (clock_timestamp() - query_start))::numeric, 3)::text, ''), \
             COALESCE(wait_event_type || ':' || wait_event, ''), COALESCE(left(query, {QUERY_CHARS}), ''), (pid = pg_backend_pid())::text \
             FROM pg_catalog.pg_stat_activity WHERE backend_type = 'client backend'{} ORDER BY pid",
            database.map(|name| format!(" AND datname = {name}")).unwrap_or_default()
        ),
        ConnectionKind::MySql | ConnectionKind::MariaDb => format!(
            "SELECT CAST(ID AS CHAR), COALESCE(USER, ''), COALESCE(DB, ''), COALESCE(HOST, ''), COALESCE(COMMAND, ''), \
             CAST(COALESCE(TIME, 0) AS CHAR), COALESCE(STATE, ''), COALESCE(LEFT(INFO, {QUERY_CHARS}), ''), CAST(ID = CONNECTION_ID() AS CHAR) \
             FROM information_schema.PROCESSLIST{} ORDER BY ID",
            database.map(|name| format!(" WHERE DB = {name}")).unwrap_or_default()
        ),
        ConnectionKind::ClickHouse => format!(
            "SELECT query_id, user, current_database, toString(address), 'running', toString(round(elapsed, 3)), '', \
             substring(query, 1, {QUERY_CHARS}), toString(query_id = queryID()) FROM system.processes{} ORDER BY elapsed DESC",
            database.map(|name| format!(" WHERE current_database = {name}")).unwrap_or_default()
        ),
        ConnectionKind::Mssql => format!(
            "SELECT CAST(s.session_id AS varchar(10)), ISNULL(s.login_name, ''), ISNULL(DB_NAME(s.database_id), ''), ISNULL(s.host_name, ''), \
             ISNULL(s.status, ''), CAST(ISNULL(r.total_elapsed_time, 0) / 1000.0 AS varchar(40)), ISNULL(r.wait_type, ''), \
             ISNULL(LEFT(t.text, {QUERY_CHARS}), ''), CAST(CASE WHEN s.session_id = @@SPID THEN 1 ELSE 0 END AS varchar(1)) \
             FROM sys.dm_exec_sessions s LEFT JOIN sys.dm_exec_requests r ON r.session_id = s.session_id \
             OUTER APPLY sys.dm_exec_sql_text(r.sql_handle) t WHERE s.is_user_process = 1{} ORDER BY s.session_id",
            database.map(|name| format!(" AND DB_NAME(s.database_id) = {name}")).unwrap_or_default()
        ),
        ConnectionKind::Oracle => {
            if database.is_some() {
                return Err(rejects());
            }
            format!(
                "SELECT s.sid || ',' || s.serial#, NVL(s.username, ''), NVL(s.schemaname, ''), NVL(s.machine, ''), s.status, \
                 TO_CHAR(s.last_call_et), NVL(s.event, ''), NVL(SUBSTR(q.sql_text, 1, {QUERY_CHARS}), ''), \
                 CASE WHEN s.sid = SYS_CONTEXT('USERENV', 'SID') THEN '1' ELSE '0' END \
                 FROM v$session s LEFT JOIN v$sql q ON q.sql_id = s.sql_id AND q.child_number = s.sql_child_number \
                 WHERE s.type = 'USER' ORDER BY s.sid"
            )
        }
        ConnectionKind::Db2 => {
            if database.is_some() {
                return Err(rejects());
            }
            // As the app's Process List reads them: the connections (all members), each with the longest of its
            // activities (`SYSIBMADM.MON_CURRENT_SQL`, whose elapsed time is in seconds) and the session that holds
            // the lock it waits for (`SYSIBMADM.MON_LOCKWAITS`). A session with no activity waits for its next request.
            format!(
                "SELECT VARCHAR(c.APPLICATION_HANDLE), COALESCE(c.SESSION_AUTH_ID, ''), '', COALESCE(c.CLIENT_HOSTNAME, ''), \
                 COALESCE(q.ACTIVITY_STATE, c.WORKLOAD_OCCURRENCE_STATE, ''), \
                 CASE WHEN q.APPLICATION_HANDLE IS NULL THEN '' ELSE VARCHAR(COALESCE(q.ELAPSED_TIME_SEC, 0)) END, \
                 CASE WHEN w.HLD IS NULL THEN '' ELSE 'lock held by session ' || VARCHAR(w.HLD) END, \
                 VARCHAR(COALESCE(SUBSTR(q.STMT_TEXT, 1, {QUERY_CHARS}), ''), {QUERY_CHARS}), \
                 CASE WHEN c.APPLICATION_HANDLE = SYSPROC.MON_GET_APPLICATION_HANDLE() THEN '1' ELSE '0' END \
                 FROM TABLE(MON_GET_CONNECTION(CAST(NULL AS BIGINT), -2)) c \
                 LEFT JOIN (SELECT APPLICATION_HANDLE, ELAPSED_TIME_SEC, ACTIVITY_STATE, STMT_TEXT, \
                 ROW_NUMBER() OVER (PARTITION BY APPLICATION_HANDLE ORDER BY ELAPSED_TIME_SEC DESC) AS RN FROM SYSIBMADM.MON_CURRENT_SQL) q \
                 ON q.APPLICATION_HANDLE = c.APPLICATION_HANDLE AND q.RN = 1 \
                 LEFT JOIN (SELECT REQ_APPLICATION_HANDLE, MIN(HLD_APPLICATION_HANDLE) AS HLD FROM SYSIBMADM.MON_LOCKWAITS GROUP BY REQ_APPLICATION_HANDLE) w \
                 ON w.REQ_APPLICATION_HANDLE = c.APPLICATION_HANDLE \
                 ORDER BY c.APPLICATION_HANDLE"
            )
        }
        ConnectionKind::Firebird => {
            if database.is_some() {
                return Err(rejects());
            }
            // The attachments of the database (the server's own system ones left out) with the oldest statement each is running
            // now. Every statement the session runs is a transaction of its own, and the monitoring tables are a snapshot taken when
            // a transaction first reads them, so each call reads them anew. The seconds are of the active statement only.
            format!(
                "SELECT CAST(a.MON$ATTACHMENT_ID AS VARCHAR(20)), TRIM(COALESCE(a.MON$USER, '')), CAST('' AS VARCHAR(1)), COALESCE(a.MON$REMOTE_ADDRESS, ''), \
                 CASE WHEN q.MON$ATTACHMENT_ID IS NULL THEN 'idle' ELSE 'active' END, \
                 CASE WHEN q.MON$ATTACHMENT_ID IS NULL THEN '' ELSE CAST(DATEDIFF(SECOND, q.MON$TIMESTAMP, CURRENT_TIMESTAMP) AS VARCHAR(20)) END, \
                 CAST('' AS VARCHAR(1)), COALESCE(CAST(SUBSTRING(q.MON$SQL_TEXT FROM 1 FOR {QUERY_CHARS}) AS VARCHAR({QUERY_CHARS})), ''), \
                 CASE WHEN a.MON$ATTACHMENT_ID = CURRENT_CONNECTION THEN '1' ELSE '0' END \
                 FROM MON$ATTACHMENTS a LEFT JOIN (SELECT MON$ATTACHMENT_ID, MON$TIMESTAMP, MON$SQL_TEXT, \
                 ROW_NUMBER() OVER (PARTITION BY MON$ATTACHMENT_ID ORDER BY MON$TIMESTAMP) AS RN FROM MON$STATEMENTS WHERE MON$STATE = 1) q \
                 ON q.MON$ATTACHMENT_ID = a.MON$ATTACHMENT_ID AND q.RN = 1 WHERE a.MON$SYSTEM_FLAG = 0 ORDER BY a.MON$ATTACHMENT_ID"
            )
        }
        ConnectionKind::Trino => {
            if database.is_some() {
                return Err(rejects());
            }
            // The queries of the cluster that are not over: a Trino session lives in the client, so a query is what there is to list.
            // The marker in front of the text tells the statement's own row (a query has no session id to compare).
            format!(
                "{TRINO_MARKER} SELECT query_id, COALESCE(\"user\", ''), '', COALESCE(source, ''), state, \
                 CAST(round(greatest(date_diff('millisecond', created, now()), 0) / 1000.0, 3) AS varchar), '', substr(query, 1, {QUERY_CHARS}), \
                 CASE WHEN query LIKE '{TRINO_MARKER}%' THEN '1' ELSE '0' END \
                 FROM system.runtime.queries WHERE state NOT IN ('FINISHED', 'FAILED') ORDER BY created"
            )
        }
        ConnectionKind::Sqlite | ConnectionKind::DuckDb | ConnectionKind::MongoDb | ConnectionKind::Redis | ConnectionKind::Cassandra | ConnectionKind::Elasticsearch | ConnectionKind::Kafka | ConnectionKind::Nats | ConnectionKind::Dynamodb => {
            return Ok(None)
        }
    }))
}

/// The statement that says which session the agent's own is, so that it is never the target.
pub(crate) fn own_id_sql(kind: ConnectionKind) -> Option<&'static str> {
    Some(match kind {
        ConnectionKind::PostgreSql => "SELECT pg_backend_pid()::text",
        ConnectionKind::MySql | ConnectionKind::MariaDb => "SELECT CAST(CONNECTION_ID() AS CHAR)",
        ConnectionKind::Mssql => "SELECT CAST(@@SPID AS varchar(10))",
        // `SERIAL#` is not a USERENV attribute: the serial comes from the session view the list reads too.
        ConnectionKind::Oracle => "SELECT sid || ',' || serial# FROM v$session WHERE sid = SYS_CONTEXT('USERENV', 'SID')",
        ConnectionKind::Db2 => "SELECT CAST(MON_GET_APPLICATION_HANDLE() AS VARCHAR(20)) FROM SYSIBM.SYSDUMMY1",
        ConnectionKind::ClickHouse => "SELECT queryID()",
        ConnectionKind::Firebird => "SELECT CAST(CURRENT_CONNECTION AS VARCHAR(20)) FROM RDB$DATABASE",
        ConnectionKind::Redis => "CLIENT ID",
        _ => return None,
    })
}

/// Digits only, at most 20 of them (a PostgreSQL pid, a MySQL connection id, a SQL Server spid, a
/// Db2 application handle).
fn digits(id: &str) -> Result<&str, AgentError> {
    if !id.is_empty() && id.len() <= 20 && id.bytes().all(|byte| byte.is_ascii_digit()) {
        Ok(id)
    } else {
        Err(AgentError::invalid("`id` is the id list_processes shows: a number for this kind of server"))
    }
}

/// The statement that does `mode` to the session `id`, or why it cannot be built. The id is
/// validated here; the caller has checked that `kind` has `mode`.
pub(crate) fn action_sql(kind: ConnectionKind, id: &str, mode: KillMode) -> Result<String, AgentError> {
    use KillMode::*;
    Ok(match (kind, mode) {
        // Guarded in the statement itself: a session that is not a client backend, or the agent's own, matches nothing.
        (ConnectionKind::PostgreSql, Cancel) => format!(
            "SELECT pg_cancel_backend(pid)::text FROM pg_catalog.pg_stat_activity WHERE pid = {} AND pid <> pg_backend_pid() AND backend_type = 'client backend'",
            digits(id)?
        ),
        (ConnectionKind::PostgreSql, Terminate) => format!(
            "SELECT pg_terminate_backend(pid)::text FROM pg_catalog.pg_stat_activity WHERE pid = {} AND pid <> pg_backend_pid() AND backend_type = 'client backend'",
            digits(id)?
        ),
        (ConnectionKind::MySql | ConnectionKind::MariaDb, Cancel) => format!("KILL QUERY {}", digits(id)?),
        (ConnectionKind::MySql | ConnectionKind::MariaDb, Terminate) => format!("KILL {}", digits(id)?),
        (ConnectionKind::Mssql, Terminate) => format!("KILL {}", digits(id)?),
        (ConnectionKind::Db2, Terminate) => format!("CALL SYSPROC.ADMIN_CMD('FORCE APPLICATION ({})')", digits(id)?),
        (ConnectionKind::Oracle, mode) => {
            let (sid, serial) = id.split_once(',').ok_or_else(oracle_id_error)?;
            let (sid, serial) = (digits(sid).map_err(|_| oracle_id_error())?, digits(serial).map_err(|_| oracle_id_error())?);
            match mode {
                Cancel => format!("ALTER SYSTEM CANCEL SQL '{sid},{serial}'"),
                Terminate => format!("ALTER SYSTEM KILL SESSION '{sid},{serial}' IMMEDIATE"),
            }
        }
        // Guarded in the statement itself, as PostgreSQL's: the agent's own attachment matches nothing.
        (ConnectionKind::Firebird, Cancel) => format!(
            "DELETE FROM MON$STATEMENTS WHERE MON$ATTACHMENT_ID = {} AND MON$STATE = 1 AND MON$ATTACHMENT_ID <> CURRENT_CONNECTION",
            digits(id)?
        ),
        (ConnectionKind::Firebird, Terminate) => {
            format!("DELETE FROM MON$ATTACHMENTS WHERE MON$ATTACHMENT_ID = {} AND MON$ATTACHMENT_ID <> CURRENT_CONNECTION", digits(id)?)
        }
        (ConnectionKind::Redis, Terminate) => format!("CLIENT KILL ID {}", redis_client_id(id)?.0),
        (ConnectionKind::MongoDb, Cancel) => {
            // A number, or the `shard:number` text a sharded cluster gives; sent as JSON, never as text in a command.
            let op = match digits(id) {
                Ok(number) => serde_json::json!(number.parse::<u64>().map_err(|_| AgentError::invalid("`id` is too large"))?),
                Err(_) if !id.is_empty()
                    && id.len() <= 64
                    && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b':' | b'-')) =>
                {
                    serde_json::json!(id)
                }
                Err(_) => return Err(AgentError::invalid("`id` is the operation id list_processes shows")),
            };
            serde_json::json!({ "killOp": 1, "op": op }).to_string()
        }
        (ConnectionKind::Trino, Cancel) => {
            // `20261217_071938_02028_psdmq`: letters, digits and `_`.
            let plain = !id.is_empty() && id.len() <= 128 && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
            if !plain {
                return Err(AgentError::invalid("`id` is the query id list_processes shows (letters, digits and _)"));
            }
            format!("CALL system.runtime.kill_query(query_id => '{id}', message => 'stopped by an agent through tablex')")
        }
        (ConnectionKind::ClickHouse, Cancel) => {
            let plain = !id.is_empty()
                && id.len() <= 128
                && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b':' | b'-'));
            if !plain {
                return Err(AgentError::invalid("`id` is the query id list_processes shows (letters, digits and _ . : -)"));
            }
            format!("KILL QUERY WHERE query_id = '{id}' SYNC")
        }
        _ => {
            return Err(AgentError::Unsupported(format!(
                "{} has no `{}` for a session",
                kind.display_name(),
                mode.as_str()
            )))
        }
    })
}

/// `$currentOp` on `admin` for every user's operations and the idle connections, as the `aggregate`
/// command the session sends (what the app's Process List reads).
pub(crate) fn mongo_list_command() -> serde_json::Value {
    serde_json::json!({
        "aggregate": 1,
        "pipeline": [
            {"$currentOp": {"allUsers": true, "idleConnections": true}},
            {"$match": {"opid": {"$exists": true}}}
        ],
        "cursor": {"batchSize": 5000}
    })
}

/// A number the server wrote as plain JSON or as Extended JSON (`{"$numberInt": "7"}`).
fn number(value: &serde_json::Value) -> Option<f64> {
    match value {
        serde_json::Value::Number(number) => number.as_f64(),
        serde_json::Value::Object(object) if object.len() == 1 => {
            let (key, inner) = object.iter().next()?;
            matches!(key.as_str(), "$numberInt" | "$numberLong" | "$numberDouble" | "$numberDecimal")
                .then(|| inner.as_str()?.parse().ok())
                .flatten()
        }
        _ => None,
    }
}

/// An operation id as text: a number (plain or Extended JSON) or a string.
fn op_id(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(text) if !text.is_empty() => Some(text.clone()),
        other => number(other).filter(|n| n.fract() == 0.0 && *n >= 0.0).map(|n| format!("{n:.0}")),
    }
}

/// The operations in the reply of [`mongo_list_command`] (`cursor.firstBatch`, as canonical or
/// relaxed Extended JSON). The `$currentOp` this very call runs is the session's own. A server
/// without `$currentOp` (a compatible one) answers an error the caller shows.
pub(crate) fn mongo_items(
    reply: &serde_json::Value,
    redact: &dyn Fn(&str) -> String,
    clean: &dyn Fn(&str, usize) -> String,
) -> Vec<ProcessItem> {
    let Some(batch) = reply["cursor"]["firstBatch"].as_array() else {
        return Vec::new();
    };
    batch
        .iter()
        .filter_map(|op| {
            let id = op_id(&op["opid"])?;
            let text = |key: &str| op[key].as_str().unwrap_or("");
            let namespace = text("ns");
            let user = op["effectiveUsers"]
                .as_array()
                .map(|users| users.iter().filter_map(|user| user["user"].as_str()).collect::<Vec<_>>().join(", "))
                .unwrap_or_default();
            let active = op["active"].as_bool().unwrap_or(false);
            let seconds = number(&op["microsecs_running"])
                .map(|micros| micros / 1e6)
                .or_else(|| number(&op["secs_running"]))
                .filter(|s| s.is_finite() && *s >= 0.0);
            let own = op["command"]["pipeline"][0].get("$currentOp").is_some();
            let command = (!op["command"].is_null()).then(|| op["command"].to_string());
            let query = command.map(|text| {
                let lower = text.to_ascii_lowercase();
                if SECRET_WORDS.iter().any(|word| lower.contains(word)) {
                    "[not shown: the statement mentions a credential]".to_owned()
                } else {
                    clean(&redact(&text), QUERY_CHARS)
                }
            });
            Some(ProcessItem {
                id: clean(&id, 128),
                user: some(&user).map(|t| clean(&t, 128)),
                database: some(namespace.split('.').next().unwrap_or("")).map(|t| clean(&t, 128)),
                client: some(text("client")).map(|t| clean(&t, 200)),
                state: Some(if active { "active" } else { "idle" }.to_owned()),
                seconds: seconds.filter(|_| active),
                wait: op["waitingForLock"].as_bool().filter(|w| *w).map(|_| "lock".to_owned()),
                query,
                own,
            })
        })
        .collect()
}

/// The value of `key` in a `CLIENT LIST` line (`id=7 addr=127.0.0.1:51514 ... cmd=client|list`).
fn redis_field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.split_ascii_whitespace().find_map(|pair| pair.strip_prefix(key)?.strip_prefix('='))
}

/// The clients in the text of `CLIENT LIST`: one line of `key=value` pairs each. The client that
/// ran the command (`cmd=client|list`) is the session's own.
pub(crate) fn redis_items(text: &str, clean: &dyn Fn(&str, usize) -> String) -> Vec<ProcessItem> {
    text.lines()
        .filter_map(|line| {
            let field = |key: &str| redis_field(line, key).unwrap_or("");
            let id = field("id");
            if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            Some(ProcessItem {
                id: id.to_owned(),
                user: some(field("user")).map(|t| clean(&t, 128)),
                database: some(field("db")).map(|t| clean(&t, 32)),
                client: some(field("addr")).map(|t| clean(&t, 200)),
                state: some(field("flags")).map(|t| clean(&t, 32)),
                seconds: field("age").parse::<f64>().ok().filter(|s| s.is_finite()),
                wait: None,
                // The last command, not a statement that is running now.
                query: some(field("cmd")).map(|t| clean(&t, 100)),
                own: field("cmd") == "client|list",
            })
        })
        .collect()
}

/// The clients of every node of a cluster. A client's id counts per node, so the id `kill_process` takes names the node too:
/// `42@10.0.0.1:7000`.
pub(crate) fn redis_items_of_nodes(nodes: &[(String, String)], clean: &dyn Fn(&str, usize) -> String) -> Vec<ProcessItem> {
    nodes
        .iter()
        .flat_map(|(node, text)| {
            redis_items(text, clean).into_iter().map(move |mut item| {
                item.id = format!("{}@{node}", item.id);
                item
            })
        })
        .collect()
}

/// The number and the node of a Redis client id: `42` (one server) or `42@host:port` (a node of a cluster).
pub(crate) fn redis_client_id(id: &str) -> Result<(&str, Option<&str>), AgentError> {
    let Some((number, node)) = id.split_once('@') else {
        return Ok((digits(id)?, None));
    };
    let valid = !node.is_empty()
        && node.len() <= 255
        && node.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b':' | b'[' | b']'));
    if !valid {
        return Err(AgentError::invalid("`id` is the id list_processes shows: a number, then `@host:port` for a node of a cluster"));
    }
    Ok((digits(number)?, Some(node)))
}

fn oracle_id_error() -> AgentError {
    AgentError::invalid("`id` is the `sid,serial#` list_processes shows (two numbers with a comma)")
}

/// Words that make a statement not worth showing: it may hold a credential.
const SECRET_WORDS: [&str; 7] = ["password", "passwd", "identified by", "secret", "token", "api_key", "credential"];

/// One session of a server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProcessItem {
    /// What `kill_process` takes.
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// Where the session connects from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
    /// As the server says it (`active`, `idle`, `Sleep`, `running`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// How long it has been at it, when the server says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seconds: Option<f64>,
    /// What it waits on, when it waits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<String>,
    /// The statement it runs, cut to [`QUERY_CHARS`]; a statement that mentions a credential is not shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    /// The session this call itself runs on: `kill_process` never takes it.
    pub own: bool,
}

fn some(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty() && text != "NULL").then(|| text.to_owned())
}

/// The sessions in `result`, each row read by the order of [`COLUMNS`]. A row with fewer columns is
/// skipped. `redact` scrubs the secrets the connection is known to hold; `clean` is the layer's
/// control-character clipper.
pub(crate) fn items(
    result: &QueryResult,
    redact: &dyn Fn(&str) -> String,
    clean: &dyn Fn(&str, usize) -> String,
) -> Vec<ProcessItem> {
    result
        .rows
        .iter()
        .filter(|row| row.len() >= COLUMNS.len())
        .filter_map(|row| {
            let id = some(&row[0])?;
            let query = some(&row[7]).map(|text| {
                let lower = text.to_ascii_lowercase();
                if SECRET_WORDS.iter().any(|word| lower.contains(word)) {
                    "[not shown: the statement mentions a credential]".to_owned()
                } else {
                    clean(&redact(&text), QUERY_CHARS)
                }
            });
            Some(ProcessItem {
                id: clean(&id, 128),
                user: some(&row[1]).map(|text| clean(&text, 128)),
                database: some(&row[2]).map(|text| clean(&text, 128)),
                client: some(&row[3]).map(|text| clean(&text, 200)),
                state: some(&row[4]).map(|text| clean(&text, 64)),
                seconds: row[5].trim().parse::<f64>().ok().filter(|seconds| seconds.is_finite()),
                wait: some(&row[6]).map(|text| clean(&text, 128)),
                query,
                own: matches!(row[8].trim(), "1" | "true" | "t" | "TRUE"),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::result::ResultColumn;

    fn result(rows: Vec<Vec<&str>>) -> QueryResult {
        QueryResult {
            columns: COLUMNS.iter().map(|name| ResultColumn { name: (*name).into(), data_type: "text".into() }).collect(),
            row_count: rows.len(),
            rows: rows.into_iter().map(|row| row.into_iter().map(str::to_owned).collect()).collect(),
            truncated: false,
            truncation: None,
            cells_truncated: 0,
            affected_rows: None,
            row_limit: 100,
            read_only_enforced: true,
            elapsed_ms: 1,
            paging: Default::default(),
        }
    }

    #[test]
    fn every_sql_engine_has_a_list_that_answers_nine_columns_and_the_others_say_why() {
        for kind in ConnectionKind::ALL {
            let sql = list_sql(kind, None).unwrap();
            let sql_engine = !matches!(kind, ConnectionKind::Sqlite | ConnectionKind::DuckDb | ConnectionKind::MongoDb | ConnectionKind::Redis | ConnectionKind::Cassandra | ConnectionKind::Elasticsearch | ConnectionKind::Kafka | ConnectionKind::Nats | ConnectionKind::Dynamodb);
            assert_eq!(sql.is_some(), sql_engine, "{kind:?}");
            if matches!(kind, ConnectionKind::Sqlite | ConnectionKind::DuckDb | ConnectionKind::Cassandra | ConnectionKind::Elasticsearch | ConnectionKind::Kafka | ConnectionKind::Nats | ConnectionKind::Dynamodb) {
                assert!(not_applicable(kind).is_some());
            }
            // Nine selected expressions: eight commas at the top level of the select list.
            if let Some(sql) = sql {
                // Nine selected expressions: eight commas outside parentheses before the FROM that is.
                let (mut depth, mut commas, mut quoted) = (0_i32, 0, false);
                for (at, ch) in sql.char_indices() {
                    match ch {
                        '\'' => quoted = !quoted,
                        _ if quoted => {}
                        '(' => depth += 1,
                        ')' => depth -= 1,
                        ',' if depth == 0 => commas += 1,
                        _ if depth == 0 && sql[at..].starts_with(" FROM ") => break,
                        _ => {}
                    }
                }
                assert_eq!(commas, 8, "{kind:?}: {sql}");
            }
        }
    }

    #[test]
    fn a_database_filter_is_a_string_literal_and_never_a_quote_or_a_backslash() {
        let sql = list_sql(ConnectionKind::PostgreSql, Some("shop")).unwrap().unwrap();
        assert!(sql.contains("AND datname = 'shop'"), "{sql}");
        for bad in ["a'b", "a\\b", "a\nb"] {
            assert!(list_sql(ConnectionKind::MySql, Some(bad)).is_err(), "{bad:?}");
        }
        assert!(list_sql(ConnectionKind::Oracle, Some("x")).is_err());
        assert!(list_sql(ConnectionKind::Db2, Some("x")).is_err());
        assert!(list_sql(ConnectionKind::Firebird, Some("x")).is_err());
        assert!(list_sql(ConnectionKind::Trino, Some("x")).is_err());
        assert!(list_sql(ConnectionKind::Mssql, Some("x")).unwrap().unwrap().contains("DB_NAME(s.database_id) = 'x'"));
        assert!(list_sql(ConnectionKind::Mssql, Some("東京")).unwrap().unwrap().contains("DB_NAME(s.database_id) = N'東京'"));
        assert!(list_sql(ConnectionKind::PostgreSql, Some("東京")).unwrap().unwrap().contains("datname = '東京'"));
    }

    #[test]
    fn the_statements_that_end_or_cancel_a_session_take_only_a_checked_id() {
        use ConnectionKind::*;
        use KillMode::*;
        for (kind, id, mode, wanted) in [
            (PostgreSql, "4242", Terminate, "pg_terminate_backend(pid)::text FROM pg_catalog.pg_stat_activity WHERE pid = 4242 AND pid <> pg_backend_pid()"),
            (PostgreSql, "4242", Cancel, "pg_cancel_backend(pid)"),
            (MySql, "17", Cancel, "KILL QUERY 17"),
            (MariaDb, "17", Terminate, "KILL 17"),
            (Mssql, "55", Terminate, "KILL 55"),
            (Db2, "90", Terminate, "CALL SYSPROC.ADMIN_CMD('FORCE APPLICATION (90)')"),
            (Oracle, "12,345", Cancel, "ALTER SYSTEM CANCEL SQL '12,345'"),
            (Oracle, "12,345", Terminate, "ALTER SYSTEM KILL SESSION '12,345' IMMEDIATE"),
            (ClickHouse, "a1b2-c3.d4:e5_f6", Cancel, "KILL QUERY WHERE query_id = 'a1b2-c3.d4:e5_f6' SYNC"),
            (Firebird, "31", Terminate, "DELETE FROM MON$ATTACHMENTS WHERE MON$ATTACHMENT_ID = 31 AND MON$ATTACHMENT_ID <> CURRENT_CONNECTION"),
            (Trino, "20261217_071938_02028_psdmq", Cancel, "CALL system.runtime.kill_query(query_id => '20261217_071938_02028_psdmq', message =>"),
            (Firebird, "31", Cancel, "DELETE FROM MON$STATEMENTS WHERE MON$ATTACHMENT_ID = 31 AND MON$STATE = 1 AND MON$ATTACHMENT_ID <> CURRENT_CONNECTION"),
        ] {
            let sql = action_sql(kind, id, mode).unwrap();
            assert!(sql.contains(wanted), "{kind:?} {mode:?}: {sql}");
        }
        for (kind, id) in [
            (PostgreSql, "1; DROP TABLE t"),
            (PostgreSql, "-1"),
            (MySql, ""),
            (Mssql, "5 OR 1=1"),
            (Db2, "9)') --"),
            (Oracle, "12"),
            (Oracle, "12,3' OR '1'='1"),
            (ClickHouse, "x' OR 1=1 --"),
            (ClickHouse, ""),
            (Trino, "q' OR 1=1 --"),
            (Trino, ""),
            (Firebird, "31 OR 1=1"),
            (Firebird, "-1"),
        ] {
            let mode = modes(kind)[0];
            assert!(action_sql(kind, id, mode).is_err(), "{kind:?} {id:?}");
        }
        assert!(action_sql(Mssql, "1", Cancel).is_err());
        assert!(action_sql(ClickHouse, "x", Terminate).is_err());
        assert!(action_sql(Db2, "1", Cancel).is_err());
        assert!(action_sql(Trino, "q1", Terminate).is_err());
        assert!(modes(Sqlite).is_empty() && modes(DuckDb).is_empty());
    }

    #[test]
    fn mongo_operations_and_redis_clients_become_sessions() {
        let clean = |text: &str, max: usize| text.chars().take(max).collect::<String>();
        let reply = serde_json::json!({"cursor": {"firstBatch": [
            {"opid": {"$numberInt": "4321"}, "active": true, "microsecs_running": {"$numberLong": "12500000"}, "ns": "shop.orders",
             "client": "10.0.0.5:51024", "effectiveUsers": [{"user": "app", "db": "admin"}], "command": {"find": "orders"}, "waitingForLock": true},
            {"opid": "shard-a:77", "active": false, "ns": ""},
            {"opid": 9, "active": true, "command": {"aggregate": 1, "pipeline": [{"$currentOp": {}}]}},
            {"desc": "no id"}
        ]}, "ok": 1});
        let shown = mongo_items(&reply, &|text| text.to_owned(), &clean);
        assert_eq!(shown.len(), 3);
        assert_eq!((shown[0].id.as_str(), shown[0].seconds, shown[0].wait.as_deref()), ("4321", Some(12.5), Some("lock")));
        assert_eq!(shown[0].user.as_deref(), Some("app"));
        assert_eq!(shown[0].database.as_deref(), Some("shop"));
        assert_eq!(shown[1].id, "shard-a:77");
        assert!(shown[2].own && !shown[0].own);
        let text = "id=5 addr=10.0.0.1:5000 name= db=0 age=120 idle=3 flags=N cmd=get user=app
id=7 addr=127.0.0.1:1 db=0 age=1 idle=0 flags=N cmd=client|list user=default
not a client";
        let clients = redis_items(text, &clean);
        assert_eq!(clients.len(), 2);
        assert_eq!((clients[0].id.as_str(), clients[0].seconds, clients[0].own), ("5", Some(120.0), false));
        assert!(clients[1].own);
        assert_eq!(action_sql(ConnectionKind::Redis, "5", KillMode::Terminate).unwrap(), "CLIENT KILL ID 5");
        assert!(action_sql(ConnectionKind::Redis, "5 6", KillMode::Terminate).is_err());
        // A client of a cluster node: the node is not part of the statement, it is where the statement runs.
        assert_eq!(action_sql(ConnectionKind::Redis, "5@10.0.0.2:7001", KillMode::Terminate).unwrap(), "CLIENT KILL ID 5");
        assert_eq!(redis_client_id("5@10.0.0.2:7001").unwrap(), ("5", Some("10.0.0.2:7001")));
        assert!(redis_client_id("5@x y").is_err() && redis_client_id("5@").is_err() && redis_client_id("a@h:1").is_err());
        let nodes = vec![("10.0.0.1:7000".to_owned(), text.to_owned()), ("10.0.0.2:7001".to_owned(), "id=5 addr=1.2.3.4:1 db=0 age=1 idle=0 flags=N cmd=get user=u".to_owned())];
        let all = redis_items_of_nodes(&nodes, &clean);
        assert_eq!(all.iter().map(|item| item.id.as_str()).collect::<Vec<_>>(), ["5@10.0.0.1:7000", "7@10.0.0.1:7000", "5@10.0.0.2:7001"]);
        assert_eq!(action_sql(ConnectionKind::MongoDb, "4321", KillMode::Cancel).unwrap(), r#"{"killOp":1,"op":4321}"#);
        assert_eq!(action_sql(ConnectionKind::MongoDb, "sh:7", KillMode::Cancel).unwrap(), r#"{"killOp":1,"op":"sh:7"}"#);
        assert!(action_sql(ConnectionKind::MongoDb, "1}, {\"x", KillMode::Cancel).is_err());
        assert!(action_sql(ConnectionKind::MongoDb, "1", KillMode::Terminate).is_err());
    }

    #[test]
    fn rows_become_sessions_and_a_statement_with_a_credential_is_not_shown() {
        let result = result(vec![
            vec!["42", "app", "shop", "10.0.0.1", "active", "3.25", "Lock:relation", "SELECT 1", "0"],
            vec!["43", "alice", "shop", "", "idle", "", "", "ALTER USER bob PASSWORD 'x'", "0"],
            vec!["44", "me", "shop", "", "active", "0.001", "", "SELECT secret_agent FROM t", "1"],
            vec!["short"],
        ]);
        let shown = items(&result, &|text| text.replace("10.0.0.1", "***"), &|text, max| text.chars().take(max).collect());
        assert_eq!(shown.len(), 3);
        assert_eq!(shown[0].id, "42");
        assert_eq!(shown[0].seconds, Some(3.25));
        assert_eq!(shown[0].wait.as_deref(), Some("Lock:relation"));
        assert_eq!(shown[0].client.as_deref(), Some("10.0.0.1"));
        assert!(!shown[0].own);
        assert_eq!(shown[1].client, None);
        assert!(shown[1].query.as_deref().unwrap().contains("not shown"));
        assert!(shown[2].own);
        assert!(shown[2].query.as_deref().unwrap().contains("not shown"));
    }
}
