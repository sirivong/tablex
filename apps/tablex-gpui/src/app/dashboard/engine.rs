//! What each kind of server gives a dashboard, as data: the charts, the statement (or command) that reads the counters, and how its
//! answer becomes a [`Raw`] reading.
//!
//! PostgreSQL reads `pg_stat_activity`, `pg_stat_database` and `pg_locks` in one statement; MySQL and MariaDB `SHOW GLOBAL STATUS`;
//! ClickHouse `system.metrics` and `system.events`; Redis `INFO`; MongoDB the `serverStatus` command; SQL Server
//! `sys.dm_os_performance_counters` with the session counts of `sys.dm_exec_sessions`; Oracle `V$SYSSTAT` and `V$SESSION`; Db2
//! `MON_GET_DATABASE` and `MON_GET_TRANSACTION_LOG`; Firebird the `MON$` tables (`MON$DATABASE`, `MON$ATTACHMENTS`, `MON$IO_STATS`,
//! `MON$RECORD_STATS`, `MON$MEMORY_USAGE`). Every statement is a plain read. **Nothing typed or read from the server is spliced into SQL**: the statements are constants.
//!
//! Not here: SQLite and DuckDB. They are files read in the process of the app: there is no server whose load
//! changes between two readings, and what they could chart (the size of the file, its free pages) only moves when this app writes.

use std::sync::Arc;

use super::replication::{self, ReplProbe, Replication};
use super::series::{ChartDef, Expr, Raw, SeriesDef, Unit};
use super::session::DashSession;
use crate::connections::{ConnectionKind, SavedConnection};
use crate::sql_account::catalog::{ReadError, TextRows};
use engine_connect::preset::Quirk;

/// The kinds of server that have a dashboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum Family {
    Postgres,
    /// openGauss: the PostgreSQL counters, read by a statement of its own (no `FILTER`, no `backend_type`) and without Top queries.
    OpenGauss,
    /// MySQL and MariaDB.
    Mysql,
    Clickhouse,
    Redis,
    Mongo,
    SqlServer,
    Oracle,
    Db2,
    Firebird,
}

impl Family {
    /// The family of a saved connection; `None`: its server has no dashboard (a preset that is not the engine it speaks the
    /// protocol of: CockroachDB, TiDB, OceanBase, FerretDB and the like, do not keep these counters).
    pub(in crate::app) fn of(saved: &SavedConnection) -> Option<Self> {
        if saved.has_quirk(Quirk::NoProcessList) || saved.preset.is_some_and(|preset| matches!(preset.id, "tidb" | "ferretdb" | "oceanbase")) {
            return None;
        }
        if saved.preset.is_some_and(|preset| preset.id == "opengauss") {
            return Some(Self::OpenGauss);
        }
        Self::of_kind(saved.kind)
    }

    /// The family of a kind of connection; `None`: no dashboard (SQLite and DuckDB: see the module's notes).
    pub(in crate::app) fn of_kind(kind: ConnectionKind) -> Option<Self> {
        match kind {
            ConnectionKind::Postgres => Some(Self::Postgres),
            ConnectionKind::Mysql | ConnectionKind::Mariadb => Some(Self::Mysql),
            ConnectionKind::Clickhouse => Some(Self::Clickhouse),
            ConnectionKind::Redis => Some(Self::Redis),
            ConnectionKind::Mongodb => Some(Self::Mongo),
            ConnectionKind::Mssql => Some(Self::SqlServer),
            ConnectionKind::Oracle => Some(Self::Oracle),
            ConnectionKind::Db2 => Some(Self::Db2),
            ConnectionKind::Firebird => Some(Self::Firebird),
            ConnectionKind::Sqlite | ConnectionKind::Duckdb => None,
            // N/A: a Trino coordinator keeps a bounded history of queries and no counter that grows, so there is no rate to chart: what
            // it can say (queries running, queued, nodes) is the Process List's and the agent's `server_stats`.
            ConnectionKind::Trino => None,
            // N/A: Cassandra and ScyllaDB publish their counters through JMX and each node's metrics endpoint, not through a CQL statement a
            // connection can read, so there is nothing to chart.
            ConnectionKind::Cassandra => None,
            // N/A: the counters of a cluster are nested JSON (`_cluster/stats`, `_nodes/stats`), not rows a chart reads.
            ConnectionKind::Elasticsearch => None,
            // N/A: a broker's counters are JMX metrics, which no request of the protocol reads.
            ConnectionKind::Kafka => None,
            // N/A: the counters of a server are in its monitoring endpoint (`/varz`, HTTP), not in a request a connection of the protocol makes.
            ConnectionKind::Nats => None,
            // N/A: a table's load is in CloudWatch, another service, not in DynamoDB's API.
            ConnectionKind::Dynamodb => None,
        }
    }

    pub(super) fn charts(self) -> &'static [ChartDef] {
        match self {
            Self::Postgres | Self::OpenGauss => POSTGRES_CHARTS,
            Self::Mysql => MYSQL_CHARTS,
            Self::Clickhouse => CLICKHOUSE_CHARTS,
            Self::Redis => REDIS_CHARTS,
            Self::Mongo => MONGO_CHARTS,
            Self::SqlServer => MSSQL_CHARTS,
            Self::Oracle => ORACLE_CHARTS,
            Self::Db2 => DB2_CHARTS,
            Self::Firebird => FIREBIRD_CHARTS,
        }
    }
}

const fn gauge(label: &'static str, key: &'static str) -> SeriesDef {
    SeriesDef { label, expr: Expr::Gauge(key) }
}

const fn rate(label: &'static str, keys: &'static [&'static str]) -> SeriesDef {
    SeriesDef { label, expr: Expr::Rate(keys) }
}

const fn delta(label: &'static str, keys: &'static [&'static str]) -> SeriesDef {
    SeriesDef { label, expr: Expr::Delta(keys) }
}

const fn percent(part: &'static [&'static str], total: &'static [&'static str]) -> SeriesDef {
    SeriesDef { label: "", expr: Expr::Percent { part, total } }
}

const fn chart(id: &'static str, unit: Unit, series: &'static [SeriesDef]) -> ChartDef {
    ChartDef { id, unit, series }
}

// ---- PostgreSQL --------------------------------------------------------------------------------------------------------------

/// The columns of [`POSTGRES_SQL`], in order. The counters are totals since the statistics were reset, summed over the databases
/// of the server; the sessions are those of clients other than this one.
const POSTGRES_KEYS: [&str; 15] = [
    "sess_active",
    "sess_idle",
    "sess_idle_tx",
    "longest_query",
    "xact_commit",
    "xact_rollback",
    "tup_returned",
    "tup_fetched",
    "tup_inserted",
    "tup_updated",
    "tup_deleted",
    "blks_hit",
    "blks_read",
    "db_size",
    "locks_waiting",
];

/// The tag the dashboard's own statements carry, so `pg_stat_statements` can leave them out of Top queries.
const TAG: &str = "tablex dashboard";

const POSTGRES_SQL: &str = "/* tablex dashboard */ SELECT a.active, a.idle, a.idle_tx, a.longest, d.commits, d.rollbacks, d.returned, d.fetched, d.inserted, d.updated, d.deleted, d.hit, d.read, s.size, l.waiting \
FROM (SELECT count(*) FILTER (WHERE state = 'active')::float8 AS active, count(*) FILTER (WHERE state = 'idle')::float8 AS idle, \
count(*) FILTER (WHERE state LIKE 'idle in transaction%')::float8 AS idle_tx, \
COALESCE(max(EXTRACT(EPOCH FROM clock_timestamp() - query_start)) FILTER (WHERE state = 'active'), 0)::float8 AS longest \
FROM pg_stat_activity WHERE backend_type = 'client backend' AND pid <> pg_backend_pid()) a, \
(SELECT COALESCE(sum(xact_commit), 0)::float8 AS commits, COALESCE(sum(xact_rollback), 0)::float8 AS rollbacks, COALESCE(sum(tup_returned), 0)::float8 AS returned, \
COALESCE(sum(tup_fetched), 0)::float8 AS fetched, COALESCE(sum(tup_inserted), 0)::float8 AS inserted, COALESCE(sum(tup_updated), 0)::float8 AS updated, \
COALESCE(sum(tup_deleted), 0)::float8 AS deleted, COALESCE(sum(blks_hit), 0)::float8 AS hit, COALESCE(sum(blks_read), 0)::float8 AS read FROM pg_stat_database) d, \
(SELECT pg_database_size(current_database())::float8 AS size) s, \
(SELECT count(*)::float8 AS waiting FROM pg_locks WHERE NOT granted) l";

/// [`POSTGRES_SQL`] for openGauss, which has no aggregate `FILTER` and no `backend_type`: its own threads are the rows with no client
/// port, a client over a Unix socket has -1. The columns are the same.
const OPEN_GAUSS_SQL: &str = "/* tablex dashboard */ SELECT a.active, a.idle, a.idle_tx, a.longest, d.commits, d.rollbacks, d.returned, d.fetched, d.inserted, d.updated, d.deleted, d.hit, d.read, s.size, l.waiting \
FROM (SELECT COALESCE(sum(CASE WHEN state = 'active' THEN 1 ELSE 0 END), 0)::float8 AS active, COALESCE(sum(CASE WHEN state = 'idle' THEN 1 ELSE 0 END), 0)::float8 AS idle, \
COALESCE(sum(CASE WHEN state LIKE 'idle in transaction%' THEN 1 ELSE 0 END), 0)::float8 AS idle_tx, \
COALESCE(max(CASE WHEN state = 'active' THEN EXTRACT(EPOCH FROM clock_timestamp() - query_start) END), 0)::float8 AS longest \
FROM pg_stat_activity WHERE client_port IS NOT NULL AND pid <> pg_backend_pid()) a, \
(SELECT COALESCE(sum(xact_commit), 0)::float8 AS commits, COALESCE(sum(xact_rollback), 0)::float8 AS rollbacks, COALESCE(sum(tup_returned), 0)::float8 AS returned, \
COALESCE(sum(tup_fetched), 0)::float8 AS fetched, COALESCE(sum(tup_inserted), 0)::float8 AS inserted, COALESCE(sum(tup_updated), 0)::float8 AS updated, \
COALESCE(sum(tup_deleted), 0)::float8 AS deleted, COALESCE(sum(blks_hit), 0)::float8 AS hit, COALESCE(sum(blks_read), 0)::float8 AS read FROM pg_stat_database) d, \
(SELECT pg_database_size(current_database())::float8 AS size) s, \
(SELECT count(*)::float8 AS waiting FROM pg_locks WHERE NOT granted) l";

/// Whether the server has the `pg_stat_statements` extension created, and its version (the columns' names changed in 13).
const POSTGRES_TOP_PROBE: &str =
    "/* tablex dashboard */ SELECT current_setting('server_version_num'), (SELECT count(*) FROM pg_extension WHERE extname = 'pg_stat_statements')::text";

fn postgres_top_sql(version_num: u32) -> String {
    let (total, mean) = if version_num >= 130_000 { ("total_exec_time", "mean_exec_time") } else { ("total_time", "mean_time") };
    format!(
        "/* {TAG} */ SELECT left(regexp_replace(query, '\\s+', ' ', 'g'), 300), calls::float8, {total}::float8, {mean}::float8, rows::float8 \
FROM pg_stat_statements WHERE query NOT LIKE '%{TAG}%' ORDER BY {total} DESC LIMIT {TOP_ROWS}"
    )
}

const POSTGRES_CHARTS: &[ChartDef] = &[
    chart("sessions", Unit::Count, &[gauge("Active", "sess_active"), gauge("Idle", "sess_idle"), gauge("Idle in transaction", "sess_idle_tx")]),
    chart("tps", Unit::PerSec, &[rate("", &["xact_commit", "xact_rollback"])]),
    chart("rows_read", Unit::PerSec, &[rate("Returned", &["tup_returned"]), rate("Fetched", &["tup_fetched"])]),
    chart("rows_written", Unit::PerSec, &[rate("Inserted", &["tup_inserted"]), rate("Updated", &["tup_updated"]), rate("Deleted", &["tup_deleted"])]),
    chart("cache_hit", Unit::Percent, &[percent(&["blks_hit"], &["blks_hit", "blks_read"])]),
    chart("blocks_read", Unit::PerSec, &[rate("", &["blks_read"])]),
    chart("locks_waiting", Unit::Count, &[gauge("", "locks_waiting")]),
    chart("longest_query", Unit::Seconds, &[gauge("", "longest_query")]),
    chart("db_size", Unit::Bytes, &[gauge("", "db_size")]),
];

// ---- MySQL, MariaDB ----------------------------------------------------------------------------------------------------------

const MYSQL_STATUS: [&str; 13] = [
    "Threads_connected",
    "Threads_running",
    "Questions",
    "Innodb_buffer_pool_read_requests",
    "Innodb_buffer_pool_reads",
    "Innodb_rows_read",
    "Innodb_rows_inserted",
    "Innodb_rows_updated",
    "Innodb_rows_deleted",
    "Slow_queries",
    "Innodb_row_lock_waits",
    "Bytes_received",
    "Bytes_sent",
];

const MYSQL_SQL: &str = "SHOW GLOBAL STATUS WHERE Variable_name IN ('Threads_connected', 'Threads_running', 'Questions', 'Innodb_buffer_pool_read_requests', \
'Innodb_buffer_pool_reads', 'Innodb_rows_read', 'Innodb_rows_inserted', 'Innodb_rows_updated', 'Innodb_rows_deleted', 'Slow_queries', \
'Innodb_row_lock_waits', 'Bytes_received', 'Bytes_sent')";

const MYSQL_CHARTS: &[ChartDef] = &[
    chart("threads", Unit::Count, &[gauge("Connected", "Threads_connected"), gauge("Running", "Threads_running")]),
    chart("qps", Unit::PerSec, &[rate("", &["Questions"])]),
    chart("bp_hit", Unit::Percent, &[percent(&["bp_hit"], &["Innodb_buffer_pool_read_requests"])]),
    chart("rows_read", Unit::PerSec, &[rate("", &["Innodb_rows_read"])]),
    chart(
        "rows_written",
        Unit::PerSec,
        &[rate("Inserted", &["Innodb_rows_inserted"]), rate("Updated", &["Innodb_rows_updated"]), rate("Deleted", &["Innodb_rows_deleted"])],
    ),
    chart("slow_queries", Unit::Count, &[delta("", &["Slow_queries"])]),
    chart("lock_waits", Unit::Count, &[delta("", &["Innodb_row_lock_waits"])]),
    chart("traffic", Unit::BytesPerSec, &[rate("In", &["Bytes_received"]), rate("Out", &["Bytes_sent"])]),
];

// ---- ClickHouse --------------------------------------------------------------------------------------------------------------

const CLICKHOUSE_KEYS: [&str; 9] = ["m.Query", "m.TCPConnection", "m.HTTPConnection", "m.MemoryTracking", "e.Query", "e.SelectedRows", "e.InsertedRows", "e.FailedQuery", "e.Unused"];

const CLICKHOUSE_SQL: &str = "SELECT concat('m.', metric) AS name, toString(value) AS value FROM system.metrics WHERE metric IN ('Query', 'TCPConnection', 'HTTPConnection', 'MemoryTracking') \
UNION ALL SELECT concat('e.', event) AS name, toString(value) AS value FROM system.events WHERE event IN ('Query', 'SelectedRows', 'InsertedRows', 'FailedQuery')";

const CLICKHOUSE_CHARTS: &[ChartDef] = &[
    chart("running_queries", Unit::Count, &[gauge("", "m.Query")]),
    chart("connections", Unit::Count, &[gauge("TCP", "m.TCPConnection"), gauge("HTTP", "m.HTTPConnection")]),
    chart("memory", Unit::Bytes, &[gauge("", "m.MemoryTracking")]),
    chart("qps", Unit::PerSec, &[rate("", &["e.Query"])]),
    chart("rows_read", Unit::PerSec, &[rate("", &["e.SelectedRows"])]),
    chart("rows_inserted", Unit::PerSec, &[rate("", &["e.InsertedRows"])]),
    chart("failed_queries", Unit::Count, &[delta("", &["e.FailedQuery"])]),
];

// ---- Redis -------------------------------------------------------------------------------------------------------------------

const REDIS_KEYS: [&str; 5] = ["connected_clients", "total_commands_processed", "used_memory", "keyspace_hits", "keyspace_misses"];

const REDIS_CHARTS: &[ChartDef] = &[
    chart("clients", Unit::Count, &[gauge("", "connected_clients")]),
    chart("ops", Unit::PerSec, &[rate("", &["total_commands_processed"])]),
    chart("memory", Unit::Bytes, &[gauge("", "used_memory")]),
    chart("hit_ratio", Unit::Percent, &[percent(&["keyspace_hits"], &["keyspace_hits", "keyspace_misses"])]),
    chart("keys", Unit::Count, &[gauge("", "keys")]),
];

// ---- MongoDB -----------------------------------------------------------------------------------------------------------------

const MIB: f64 = 1_048_576.0;

/// What the charts read of the `serverStatus` document: the key, where it is in the document, and the factor that gives it its unit.
/// A section the server does not have (a mongos has no `wiredTiger`, a 4.4 counts no `metrics.document`) gives no key, so its charts
/// have no data.
const MONGO_FIELDS: [(&str, &[&str], f64); 19] = [
    ("op_insert", &["opcounters", "insert"], 1.0),
    ("op_query", &["opcounters", "query"], 1.0),
    ("op_update", &["opcounters", "update"], 1.0),
    ("op_delete", &["opcounters", "delete"], 1.0),
    ("op_getmore", &["opcounters", "getmore"], 1.0),
    ("op_command", &["opcounters", "command"], 1.0),
    ("conn_current", &["connections", "current"], 1.0),
    ("conn_active", &["connections", "active"], 1.0),
    ("net_in", &["network", "bytesIn"], 1.0),
    ("net_out", &["network", "bytesOut"], 1.0),
    ("mem_resident", &["mem", "resident"], MIB),
    ("wt_cache_used", &["wiredTiger", "cache", "bytes currently in the cache"], 1.0),
    ("wt_cache_max", &["wiredTiger", "cache", "maximum bytes configured"], 1.0),
    ("clients_readers", &["globalLock", "activeClients", "readers"], 1.0),
    ("clients_writers", &["globalLock", "activeClients", "writers"], 1.0),
    ("doc_returned", &["metrics", "document", "returned"], 1.0),
    ("doc_inserted", &["metrics", "document", "inserted"], 1.0),
    ("doc_updated", &["metrics", "document", "updated"], 1.0),
    ("doc_deleted", &["metrics", "document", "deleted"], 1.0),
];

const MONGO_CHARTS: &[ChartDef] = &[
    chart("connections", Unit::Count, &[gauge("Connected", "conn_current"), gauge("Active", "conn_active")]),
    chart("ops_read", Unit::PerSec, &[rate("Query", &["op_query"]), rate("Getmore", &["op_getmore"])]),
    chart("ops_write", Unit::PerSec, &[rate("Inserted", &["op_insert"]), rate("Updated", &["op_update"]), rate("Deleted", &["op_delete"])]),
    chart("ops", Unit::PerSec, &[rate("", &["op_command"])]),
    chart("docs_read", Unit::PerSec, &[rate("", &["doc_returned"])]),
    chart("docs_written", Unit::PerSec, &[rate("Inserted", &["doc_inserted"]), rate("Updated", &["doc_updated"]), rate("Deleted", &["doc_deleted"])]),
    chart("traffic", Unit::BytesPerSec, &[rate("In", &["net_in"]), rate("Out", &["net_out"])]),
    chart("memory", Unit::Bytes, &[gauge("", "mem_resident")]),
    chart("wt_cache", Unit::Bytes, &[gauge("Used", "wt_cache_used"), gauge("Maximum", "wt_cache_max")]),
    chart("active_clients", Unit::Count, &[gauge("Readers", "clients_readers"), gauge("Writers", "clients_writers")]),
];

// ---- SQL Server --------------------------------------------------------------------------------------------------------------

/// What the charts read of `sys.dm_os_performance_counters`: the object (its name after the `SQLServer:` or `MSSQL$instance:` prefix),
/// the counter, the key and the factor that gives it its unit. The per-second counters of this view are running totals (the server
/// keeps no rate), so the charts take their growth; the buffer cache hit ratio is a fraction of two counters (see [`parse_mssql`]).
const MSSQL_COUNTERS: [(&str, &str, &str, f64); 9] = [
    ("SQL Statistics", "Batch Requests/sec", "batch_requests", 1.0),
    ("Databases", "Transactions/sec", "transactions", 1.0),
    ("Locks", "Lock Waits/sec", "lock_waits", 1.0),
    ("Locks", "Number of Deadlocks/sec", "deadlocks", 1.0),
    ("Buffer Manager", "Page life expectancy", "page_life", 1.0),
    ("Buffer Manager", "Buffer cache hit ratio", "hit_ratio", 1.0),
    ("Buffer Manager", "Buffer cache hit ratio base", "hit_ratio_base", 1.0),
    ("General Statistics", "User Connections", "user_connections", 1.0),
    ("Memory Manager", "Total Server Memory (KB)", "server_memory", 1024.0),
];

/// The keys [`parse_mssql`] gives: the counters, `buffer_hit` (the two `hit_ratio` counters as a percentage) and the session counts.
#[cfg(test)]
const MSSQL_KEYS: [&str; 11] =
    ["batch_requests", "transactions", "lock_waits", "deadlocks", "page_life", "buffer_hit", "user_connections", "server_memory", "sess_running", "sess_sleeping", "blocked"];

/// Three columns: object, counter, value. The counters of the server (the total of the instances where a counter has them: `_Total`;
/// the node counters of `Buffer Node` are left out by the instance) and the user sessions this one is not, by state; the requests
/// that wait on a blocker. Needs `VIEW SERVER STATE` (`VIEW SERVER PERFORMANCE STATE` from 2022); without it the first part fails.
const MSSQL_SQL: &str = "/* tablex dashboard */ SELECT RTRIM(object_name), RTRIM(counter_name), CAST(cntr_value AS varchar(40)) FROM sys.dm_os_performance_counters \
WHERE RTRIM(instance_name) IN ('', '_Total') AND RTRIM(counter_name) IN ('Batch Requests/sec', 'Transactions/sec', 'Lock Waits/sec', 'Number of Deadlocks/sec', \
'Page life expectancy', 'Buffer cache hit ratio', 'Buffer cache hit ratio base', 'User Connections', 'Total Server Memory (KB)') \
UNION ALL SELECT 'sessions', UPPER(status), CAST(COUNT(*) AS varchar(10)) FROM sys.dm_exec_sessions WHERE is_user_process = 1 AND session_id <> @@SPID GROUP BY UPPER(status) \
UNION ALL SELECT 'requests', 'BLOCKED', CAST(COUNT(*) AS varchar(10)) FROM sys.dm_exec_requests WHERE blocking_session_id > 0";

const MSSQL_CHARTS: &[ChartDef] = &[
    chart("sessions", Unit::Count, &[gauge("Active", "sess_running"), gauge("Idle", "sess_sleeping")]),
    chart("tps", Unit::PerSec, &[rate("", &["transactions"])]),
    chart("batch_requests", Unit::PerSec, &[rate("", &["batch_requests"])]),
    chart("cache_hit", Unit::Percent, &[gauge("", "buffer_hit")]),
    chart("page_life", Unit::Seconds, &[gauge("", "page_life")]),
    chart("connections", Unit::Count, &[gauge("", "user_connections")]),
    chart("locks_waiting", Unit::Count, &[gauge("", "blocked")]),
    chart("lock_wait_rate", Unit::PerSec, &[rate("", &["lock_waits"])]),
    chart("deadlocks", Unit::PerSec, &[rate("", &["deadlocks"])]),
    chart("memory", Unit::Bytes, &[gauge("", "server_memory")]),
];

// ---- Oracle ------------------------------------------------------------------------------------------------------------------

/// What the charts read of `V$SYSSTAT`: the statistic's name and the key. They are running totals since the instance started.
const ORACLE_STATS: [(&str, &str); 9] = [
    ("user commits", "user_commits"),
    ("user rollbacks", "user_rollbacks"),
    ("physical reads", "physical_reads"),
    ("physical writes", "physical_writes"),
    ("redo size", "redo_size"),
    ("parse count (total)", "parse_total"),
    ("parse count (hard)", "parse_hard"),
    ("execute count", "executions"),
    ("session logical reads", "logical_reads"),
];

/// `physical reads cache` (the reads of the buffer cache; `physical reads` counts direct reads too) is read for the hit ratio only.
const ORACLE_CACHE_READS: &str = "physical reads cache";

/// Two columns: name and value. `V$SYSSTAT`'s statistics, and the user sessions other than this one by status (`V$SESSION`), and the
/// sessions that wait on a blocker. Reading the views needs `SELECT_CATALOG_ROLE` (or `SELECT` on `V_$SYSSTAT` and `V_$SESSION`).
const ORACLE_SQL: &str = "SELECT name, TO_CHAR(value) FROM v$sysstat WHERE name IN ('user commits', 'user rollbacks', 'physical reads', 'physical writes', 'redo size', \
'parse count (total)', 'parse count (hard)', 'execute count', 'session logical reads', 'physical reads cache') \
UNION ALL SELECT 'sess_' || LOWER(status), TO_CHAR(COUNT(*)) FROM v$session WHERE type = 'USER' AND sid <> SYS_CONTEXT('USERENV', 'SID') GROUP BY status \
UNION ALL SELECT 'sess_blocked', TO_CHAR(COUNT(*)) FROM v$session WHERE type = 'USER' AND blocking_session IS NOT NULL";

#[cfg(test)]
const ORACLE_KEYS: [&str; 13] = [
    "user_commits",
    "user_rollbacks",
    "physical_reads",
    "physical_writes",
    "redo_size",
    "parse_total",
    "parse_hard",
    "executions",
    "logical_reads",
    "cache_hits",
    "sess_active",
    "sess_inactive",
    "sess_blocked",
];

const ORACLE_CHARTS: &[ChartDef] = &[
    chart("sessions", Unit::Count, &[gauge("Active", "sess_active"), gauge("Idle", "sess_inactive")]),
    chart("tps", Unit::PerSec, &[rate("", &["user_commits", "user_rollbacks"])]),
    chart("executions", Unit::PerSec, &[rate("", &["executions"])]),
    chart("cache_hit", Unit::Percent, &[percent(&["cache_hits"], &["logical_reads"])]),
    chart("physical_io", Unit::PerSec, &[rate("Reads", &["physical_reads"]), rate("Writes", &["physical_writes"])]),
    chart("redo", Unit::BytesPerSec, &[rate("", &["redo_size"])]),
    chart("parses", Unit::PerSec, &[rate("Total", &["parse_total"]), rate("Hard", &["parse_hard"])]),
    chart("locks_waiting", Unit::Count, &[gauge("", "sess_blocked")]),
];

// ---- Db2 ---------------------------------------------------------------------------------------------------------------------

/// The columns of [`DB2_SQL`], in order. The counters are totals since the database was activated, summed over its members; the
/// buffer pool reads are the data and index pages. `log_available` is empty when the log is infinite.
const DB2_KEYS: [&str; 17] = [
    "conns",
    "executing",
    "commits",
    "rollbacks",
    "rows_read",
    "rows_returned",
    "rows_inserted",
    "rows_updated",
    "rows_deleted",
    "lock_waits",
    "deadlocks",
    "lock_timeouts",
    "sort_overflows",
    "pool_l_reads",
    "pool_p_reads",
    "log_used",
    "log_available",
];

/// One row from `MON_GET_DATABASE` and `MON_GET_TRANSACTION_LOG` (all members). The monitoring functions need EXECUTE on them and
/// one of DATAACCESS, DBADM, SQLADM or WLMADM; without them the server refuses with its own message, which the tab shows.
const DB2_SQL: &str = "SELECT d.conns, d.executing, d.commits, d.rollbacks, d.rows_read, d.rows_returned, d.rows_inserted, d.rows_updated, d.rows_deleted, \
d.lock_waits, d.deadlocks, d.lock_timeouts, d.sort_overflows, d.logical_reads, d.physical_reads, l.log_used, l.log_available \
FROM (SELECT SUM(APPLS_CUR_CONS) AS conns, SUM(APPLS_IN_DB2) AS executing, SUM(TOTAL_APP_COMMITS) AS commits, SUM(TOTAL_APP_ROLLBACKS) AS rollbacks, \
SUM(ROWS_READ) AS rows_read, SUM(ROWS_RETURNED) AS rows_returned, SUM(ROWS_INSERTED) AS rows_inserted, SUM(ROWS_UPDATED) AS rows_updated, \
SUM(ROWS_DELETED) AS rows_deleted, SUM(LOCK_WAITS) AS lock_waits, SUM(DEADLOCKS) AS deadlocks, SUM(LOCK_TIMEOUTS) AS lock_timeouts, \
SUM(SORT_OVERFLOWS) AS sort_overflows, SUM(POOL_DATA_L_READS + POOL_INDEX_L_READS) AS logical_reads, \
SUM(POOL_DATA_P_READS + POOL_INDEX_P_READS) AS physical_reads FROM TABLE(MON_GET_DATABASE(-2))) d, \
(SELECT SUM(TOTAL_LOG_USED) AS log_used, SUM(CASE WHEN TOTAL_LOG_AVAILABLE >= 0 THEN TOTAL_LOG_AVAILABLE END) AS log_available \
FROM TABLE(MON_GET_TRANSACTION_LOG(-2))) l";

const DB2_CHARTS: &[ChartDef] = &[
    chart("connections", Unit::Count, &[gauge("Connected", "conns"), gauge("Running", "executing")]),
    chart("commits", Unit::PerSec, &[rate("Committed", &["commits"]), rate("Rolled back", &["rollbacks"])]),
    chart("rows_read", Unit::PerSec, &[rate("Read", &["rows_read"]), rate("Returned", &["rows_returned"])]),
    chart("rows_written", Unit::PerSec, &[rate("Inserted", &["rows_inserted"]), rate("Updated", &["rows_updated"]), rate("Deleted", &["rows_deleted"])]),
    chart("lock_events", Unit::Count, &[delta("Lock waits", &["lock_waits"]), delta("Deadlocks", &["deadlocks"]), delta("Lock timeouts", &["lock_timeouts"])]),
    chart("bp_hit", Unit::Percent, &[percent(&["bp_hit"], &["pool_l_reads"])]),
    chart("sort_overflows", Unit::Count, &[delta("", &["sort_overflows"])]),
    chart("log_used", Unit::Bytes, &[gauge("Used", "log_used"), gauge("Available", "log_available")]),
];

// ---- Firebird ----------------------------------------------------------------------------------------------------------------

/// The columns of [`FIREBIRD_SQL`], in order. The attachments are those of clients other than this one; the counters are
/// totals of the database since it was opened by its first attachment (`MON$STAT_GROUP = 0`): the server starts them again when the last
/// attachment leaves, which a chart reads as a counter that was reset. `next_tx` is the number the next transaction gets, so its rate
/// is the transactions started per second; `tx_gap` is how far it is ahead of the oldest active one (a gap that keeps growing is
/// a transaction that holds the garbage collection back).
const FIREBIRD_KEYS: [&str; 17] = [
    "att_active",
    "att_idle",
    "att_idle_tx",
    "longest_query",
    "next_tx",
    "tx_gap",
    "db_size",
    "page_reads",
    "page_writes",
    "page_fetches",
    "seq_reads",
    "idx_reads",
    "rec_inserts",
    "rec_updates",
    "rec_deletes",
    "mem_used",
    "mem_max",
];

/// One row from `MON$DATABASE`, `MON$ATTACHMENTS`, `MON$STATEMENTS`, `MON$TRANSACTIONS`, `MON$IO_STATS`, `MON$RECORD_STATS` and
/// `MON$MEMORY_USAGE`. Every statement the session runs is a transaction of its own (the driver commits after it), and the tables are a
/// snapshot taken when a transaction first reads them: each reading is therefore fresh. An account that is not SYSDBA or the owner
/// sees its own attachments only.
const FIREBIRD_SQL: &str = "SELECT a.att_active, a.att_idle, a.att_idle_tx, q.longest, d.next_tx, d.tx_gap, d.db_size, \
io.page_reads, io.page_writes, io.page_fetches, r.seq_reads, r.idx_reads, r.inserts, r.updates, r.deletes, m.mem_used, m.mem_max \
FROM (SELECT CAST(MON$NEXT_TRANSACTION AS DOUBLE PRECISION) AS next_tx, CAST(MON$NEXT_TRANSACTION - MON$OLDEST_ACTIVE AS DOUBLE PRECISION) AS tx_gap, \
CAST(MON$PAGES AS DOUBLE PRECISION) * MON$PAGE_SIZE AS db_size FROM MON$DATABASE) d, \
(SELECT COALESCE(SUM(CASE WHEN EXISTS (SELECT 1 FROM MON$STATEMENTS s WHERE s.MON$ATTACHMENT_ID = x.MON$ATTACHMENT_ID AND s.MON$STATE = 1) THEN 1 ELSE 0 END), 0) AS att_active, \
COALESCE(SUM(CASE WHEN NOT EXISTS (SELECT 1 FROM MON$STATEMENTS s WHERE s.MON$ATTACHMENT_ID = x.MON$ATTACHMENT_ID AND s.MON$STATE = 1) \
AND NOT EXISTS (SELECT 1 FROM MON$TRANSACTIONS t WHERE t.MON$ATTACHMENT_ID = x.MON$ATTACHMENT_ID) THEN 1 ELSE 0 END), 0) AS att_idle, \
COALESCE(SUM(CASE WHEN NOT EXISTS (SELECT 1 FROM MON$STATEMENTS s WHERE s.MON$ATTACHMENT_ID = x.MON$ATTACHMENT_ID AND s.MON$STATE = 1) \
AND EXISTS (SELECT 1 FROM MON$TRANSACTIONS t WHERE t.MON$ATTACHMENT_ID = x.MON$ATTACHMENT_ID) THEN 1 ELSE 0 END), 0) AS att_idle_tx \
FROM MON$ATTACHMENTS x WHERE x.MON$SYSTEM_FLAG = 0 AND x.MON$ATTACHMENT_ID <> CURRENT_CONNECTION) a, \
(SELECT COALESCE(MAX(DATEDIFF(SECOND, MON$TIMESTAMP, CURRENT_TIMESTAMP)), 0) AS longest FROM MON$STATEMENTS \
WHERE MON$STATE = 1 AND MON$ATTACHMENT_ID <> CURRENT_CONNECTION) q, \
(SELECT CAST(COALESCE(SUM(MON$PAGE_READS), 0) AS DOUBLE PRECISION) AS page_reads, CAST(COALESCE(SUM(MON$PAGE_WRITES), 0) AS DOUBLE PRECISION) AS page_writes, \
CAST(COALESCE(SUM(MON$PAGE_FETCHES), 0) AS DOUBLE PRECISION) AS page_fetches FROM MON$IO_STATS WHERE MON$STAT_GROUP = 0) io, \
(SELECT CAST(COALESCE(SUM(MON$RECORD_SEQ_READS), 0) AS DOUBLE PRECISION) AS seq_reads, CAST(COALESCE(SUM(MON$RECORD_IDX_READS), 0) AS DOUBLE PRECISION) AS idx_reads, \
CAST(COALESCE(SUM(MON$RECORD_INSERTS), 0) AS DOUBLE PRECISION) AS inserts, CAST(COALESCE(SUM(MON$RECORD_UPDATES), 0) AS DOUBLE PRECISION) AS updates, \
CAST(COALESCE(SUM(MON$RECORD_DELETES), 0) AS DOUBLE PRECISION) AS deletes FROM MON$RECORD_STATS WHERE MON$STAT_GROUP = 0) r, \
(SELECT CAST(COALESCE(SUM(MON$MEMORY_USED), 0) AS DOUBLE PRECISION) AS mem_used, CAST(COALESCE(SUM(MON$MAX_MEMORY_USED), 0) AS DOUBLE PRECISION) AS mem_max \
FROM MON$MEMORY_USAGE WHERE MON$STAT_GROUP = 0) m";

/// Whether `MON$RECORD_STATS` counts record waits (a column the later releases of Firebird 3 and every later version have).
const FIREBIRD_WAITS_PROBE: &str =
    "SELECT COUNT(*) FROM RDB$RELATION_FIELDS WHERE RDB$RELATION_NAME = 'MON$RECORD_STATS' AND RDB$FIELD_NAME = 'MON$RECORD_WAITS'";

/// The record waits of the database: how often a transaction had to wait for another to end (a lock on a record it wanted to change).
const FIREBIRD_WAITS_SQL: &str = "SELECT CAST(COALESCE(SUM(MON$RECORD_WAITS), 0) AS DOUBLE PRECISION) FROM MON$RECORD_STATS WHERE MON$STAT_GROUP = 0";

const FIREBIRD_CHARTS: &[ChartDef] = &[
    chart("sessions", Unit::Count, &[gauge("Active", "att_active"), gauge("Idle", "att_idle"), gauge("Idle in transaction", "att_idle_tx")]),
    chart("tps", Unit::PerSec, &[rate("", &["next_tx"])]),
    chart("rows_read", Unit::PerSec, &[rate("Sequential", &["seq_reads"]), rate("Indexed", &["idx_reads"])]),
    chart("rows_written", Unit::PerSec, &[rate("Inserted", &["rec_inserts"]), rate("Updated", &["rec_updates"]), rate("Deleted", &["rec_deletes"])]),
    chart("cache_hit", Unit::Percent, &[percent(&["cache_hits"], &["page_fetches"])]),
    chart("physical_io", Unit::PerSec, &[rate("Reads", &["page_reads"]), rate("Writes", &["page_writes"])]),
    chart("lock_waits", Unit::Count, &[delta("", &["rec_waits"])]),
    chart("longest_query", Unit::Seconds, &[gauge("", "longest_query")]),
    chart("tx_gap", Unit::Count, &[gauge("", "tx_gap")]),
    chart("db_size", Unit::Bytes, &[gauge("", "db_size")]),
    chart("memory", Unit::Bytes, &[gauge("Used", "mem_used"), gauge("Maximum", "mem_max")]),
];

// ---- parsing -----------------------------------------------------------------------------------------------------------------

/// A finite number out of a cell; `None` for NULL and for what is not a number.
pub(super) fn number(cell: Option<&String>) -> Option<f64> {
    cell?.trim().parse::<f64>().ok().filter(|value| value.is_finite())
}

/// The cells of the one row [`POSTGRES_SQL`] answers, by [`POSTGRES_KEYS`].
pub(super) fn parse_postgres(rows: &TextRows) -> Result<Vec<(&'static str, f64)>, ReadError> {
    let row = rows.first().ok_or_else(|| ReadError::Malformed("the server did not answer its statistics".into()))?;
    Ok(POSTGRES_KEYS.iter().enumerate().filter_map(|(at, key)| Some((*key, number(row.get(at)?.as_ref())?))).collect())
}

/// The cells of the one row [`DB2_SQL`] answers, by [`DB2_KEYS`], and the buffer pool hits (the logical reads the disk was not asked
/// for).
pub(super) fn parse_db2(rows: &TextRows) -> Result<Vec<(&'static str, f64)>, ReadError> {
    let row = rows.first().ok_or_else(|| ReadError::Malformed("the server did not answer its monitor elements".into()))?;
    let mut values: Vec<(&'static str, f64)> = DB2_KEYS.iter().enumerate().filter_map(|(at, key)| Some((*key, number(row.get(at)?.as_ref())?))).collect();
    let find = |values: &[(&'static str, f64)], key: &str| values.iter().find(|(name, _)| *name == key).map(|(_, value)| *value);
    if let (Some(logical), Some(physical)) = (find(&values, "pool_l_reads"), find(&values, "pool_p_reads")) {
        values.push(("bp_hit", logical - physical));
    }
    Ok(values)
}

/// The cells of the one row [`FIREBIRD_SQL`] answers, by [`FIREBIRD_KEYS`], and the page fetches the cache served (the fetches that
/// were not reads from the file).
pub(super) fn parse_firebird(rows: &TextRows) -> Result<Vec<(&'static str, f64)>, ReadError> {
    let row = rows.first().ok_or_else(|| ReadError::Malformed("the server did not answer its monitoring tables".into()))?;
    let mut values: Vec<(&'static str, f64)> = FIREBIRD_KEYS.iter().enumerate().filter_map(|(at, key)| Some((*key, number(row.get(at)?.as_ref())?))).collect();
    let find = |values: &[(&'static str, f64)], key: &str| values.iter().find(|(name, _)| *name == key).map(|(_, value)| *value);
    if let (Some(fetches), Some(reads)) = (find(&values, "page_fetches"), find(&values, "page_reads")) {
        values.push(("cache_hits", (fetches - reads).max(0.0)));
    }
    Ok(values)
}

/// A row of two cells (a name and a number) as such.
fn name_value(row: &[Option<String>]) -> Option<(&str, f64)> {
    Some((row.first()?.as_deref()?, number(row.get(1)?.as_ref())?))
}

/// The rows (name, value) of `SHOW GLOBAL STATUS`, and the hits the buffer pool served (requests that were not reads from disk).
pub(super) fn parse_mysql(rows: &TextRows) -> Vec<(&'static str, f64)> {
    let mut values: Vec<(&'static str, f64)> = rows
        .iter()
        .filter_map(|row| {
            let (name, value) = name_value(row)?;
            Some((*MYSQL_STATUS.iter().find(|key| key.eq_ignore_ascii_case(name))?, value))
        })
        .collect();
    let find = |values: &[(&'static str, f64)], key: &str| values.iter().find(|(name, _)| *name == key).map(|(_, value)| *value);
    if let (Some(requests), Some(reads)) = (find(&values, "Innodb_buffer_pool_read_requests"), find(&values, "Innodb_buffer_pool_reads")) {
        values.push(("bp_hit", requests - reads));
    }
    values
}

/// The rows (name, value) of the ClickHouse statement, by [`CLICKHOUSE_KEYS`].
pub(super) fn parse_clickhouse(rows: &TextRows) -> Vec<(&'static str, f64)> {
    rows.iter()
        .filter_map(|row| {
            let (name, value) = name_value(row)?;
            Some((*CLICKHOUSE_KEYS.iter().find(|key| **key == name)?, value))
        })
        .collect()
}

/// One `INFO` text that says what several servers say together: each counter of [`REDIS_KEYS`] added up, and the keys of all of
/// them as `db0`.
pub(super) fn add_up_redis_info<'a>(infos: impl IntoIterator<Item = &'a str>) -> String {
    let mut totals: Vec<(&'static str, f64)> = Vec::new();
    let mut masters = 0;
    for info in infos {
        masters += 1;
        for (key, value) in parse_redis_info(info) {
            match totals.iter_mut().find(|(name, _)| *name == key) {
                Some((_, total)) => *total += value,
                None => totals.push((key, value)),
            }
        }
    }
    let mut text = String::new();
    for (key, total) in &totals {
        if *key == "keys" {
            text.push_str(&format!("db0:keys={total},expires=0\r\n"));
        } else {
            text.push_str(&format!("{key}:{total}\r\n"));
        }
    }
    // What the Replication section reads of a cluster: replication is per node, and these are the numbers of `masters` of them.
    text.push_str(&format!("{}:{masters}\r\n", replication::CLUSTER_MASTERS));
    text
}

/// The numbers of an `INFO` text: the counters of [`REDIS_KEYS`], and `keys`, the keys of all databases (`db0:keys=3,expires=0`).
pub(super) fn parse_redis_info(info: &str) -> Vec<(&'static str, f64)> {
    let mut values = Vec::new();
    let mut keys = None::<f64>;
    for line in info.lines() {
        let Some((name, value)) = line.split_once(':') else { continue };
        if let Some(key) = REDIS_KEYS.iter().find(|key| **key == name) {
            if let Ok(number) = value.trim().parse::<f64>() {
                values.push((*key, number));
            }
        } else if name.strip_prefix("db").is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit())) {
            let count = value.split(',').find_map(|part| part.strip_prefix("keys=")).and_then(|count| count.trim().parse::<f64>().ok());
            keys = keys.map(|sum| sum + count.unwrap_or(0.0)).or(count);
        }
    }
    // A server with no database keys has no Keyspace lines: that is zero keys, not an unknown.
    values.push(("keys", keys.unwrap_or(0.0)));
    values
}

/// The rows of [`MSSQL_SQL`] (object, counter, value) by [`MSSQL_KEYS`]. The ratio is the fraction its two counters make, as a
/// percentage; a state nobody is in has no row, which is zero sessions.
pub(super) fn parse_mssql(rows: &TextRows) -> Vec<(&'static str, f64)> {
    let mut raw: Vec<(&'static str, f64)> = Vec::new();
    for row in rows {
        let (Some(Some(object)), Some(Some(counter)), Some(value)) = (row.first(), row.get(1), number(row.get(2).and_then(Option::as_ref))) else { continue };
        // `SQLServer:Buffer Manager`, `MSSQL$INSTANCE:Buffer Manager`: the object is what follows the prefix.
        let object = object.rsplit_once(':').map_or(object.as_str(), |(_, name)| name).trim();
        let counter = counter.trim();
        let key = match (object, counter) {
            ("sessions", "RUNNING") => Some(("sess_running", 1.0)),
            ("sessions", "SLEEPING") => Some(("sess_sleeping", 1.0)),
            ("requests", "BLOCKED") => Some(("blocked", 1.0)),
            _ => MSSQL_COUNTERS.iter().find(|(wanted_object, wanted_counter, ..)| *wanted_object == object && *wanted_counter == counter).map(|(_, _, key, factor)| (*key, *factor)),
        };
        if let Some((key, factor)) = key {
            raw.push((key, value * factor));
        }
    }
    let find = |key: &str| raw.iter().find(|(name, _)| *name == key).map(|(_, value)| *value);
    let mut values: Vec<(&'static str, f64)> = raw.iter().copied().filter(|(key, _)| !key.starts_with("hit_ratio")).collect();
    if let (Some(hits), Some(base)) = (find("hit_ratio"), find("hit_ratio_base")) {
        if base > 0.0 {
            values.push(("buffer_hit", (hits / base * 100.0).clamp(0.0, 100.0)));
        }
    }
    for state in ["sess_running", "sess_sleeping"] {
        if !values.iter().any(|(key, _)| *key == state) {
            values.push((state, 0.0));
        }
    }
    values
}

/// The rows of [`ORACLE_SQL`] (name, value) by [`ORACLE_KEYS`], and `cache_hits`: the logical reads the cache served.
pub(super) fn parse_oracle(rows: &TextRows) -> Vec<(&'static str, f64)> {
    let mut cache_reads = None;
    let mut values: Vec<(&'static str, f64)> = rows
        .iter()
        .filter_map(|row| {
            let (name, value) = name_value(row)?;
            if name == ORACLE_CACHE_READS {
                cache_reads = Some(value);
                return None;
            }
            let key = match name {
                "sess_active" => "sess_active",
                "sess_inactive" => "sess_inactive",
                "sess_blocked" => "sess_blocked",
                _ => ORACLE_STATS.iter().find(|(stat, _)| *stat == name)?.1,
            };
            Some((key, value))
        })
        .collect();
    let logical = values.iter().find(|(key, _)| *key == "logical_reads").map(|(_, value)| *value);
    if let (Some(logical), Some(reads)) = (logical, cache_reads) {
        values.push(("cache_hits", (logical - reads).max(0.0)));
    }
    for state in ["sess_active", "sess_inactive"] {
        if !values.iter().any(|(key, _)| *key == state) {
            values.push((state, 0.0));
        }
    }
    values
}

/// A failed read of a server's views as one line of its own when the account is the reason (a missing privilege), else as it came.
fn view_access_error(error: ReadError, denied_words: &[&str], message: String) -> ReadError {
    let text = error.to_string();
    if denied_words.iter().any(|word| text.contains(word)) { ReadError::Denied(message) } else { error }
}

/// A finite number of a reply in canonical Extended JSON: plain, or `{"$numberInt" | "$numberLong" | "$numberDouble": "text"}`.
pub(super) fn ejson_number(value: &serde_json::Value) -> Option<f64> {
    let number = match value {
        serde_json::Value::Number(number) => number.as_f64()?,
        serde_json::Value::Object(object) => object.iter().find(|(key, _)| matches!(key.as_str(), "$numberInt" | "$numberLong" | "$numberDouble"))?.1.as_str()?.parse::<f64>().ok()?,
        _ => return None,
    };
    number.is_finite().then_some(number)
}

/// The counters of a `serverStatus` reply, by [`MONGO_FIELDS`]. A server that answers `ok: 0` (no `clusterMonitor` role, a shared
/// tier that has no `serverStatus`) is an error with its own words; a section it leaves out is a missing key, never an error.
pub(super) fn parse_mongo_server_status(reply: &serde_json::Value) -> Result<Vec<(&'static str, f64)>, ReadError> {
    match ejson_number(&reply["ok"]) {
        Some(ok) if ok != 0.0 => {}
        Some(_) => return Err(ReadError::from_server(reply["errmsg"].as_str().unwrap_or("the server refused serverStatus").to_owned())),
        None => return Err(ReadError::Malformed("serverStatus did not answer".into())),
    }
    Ok(MONGO_FIELDS
        .iter()
        .filter_map(|(key, path, factor)| {
            let node = path.iter().fold(reply, |node, step| &node[*step]);
            Some((*key, ejson_number(node)? * factor))
        })
        .collect())
}

// ---- reading -----------------------------------------------------------------------------------------------------------------

/// How many statements Top queries shows.
pub(super) const TOP_ROWS: usize = 10;
/// Top queries is read at most this often (seconds): the view is heavier than a counter read.
const TOP_EVERY: f64 = 5.0;

/// One row of Top queries (PostgreSQL's `pg_stat_statements`).
#[derive(Debug, Clone, PartialEq)]
pub(in crate::app) struct TopQuery {
    pub(in crate::app) query: String,
    pub(in crate::app) calls: f64,
    pub(in crate::app) total_ms: f64,
    pub(in crate::app) mean_ms: f64,
    pub(in crate::app) rows: f64,
}

/// What a reading says about Top queries.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::app) enum Top {
    /// The server has no such view (or says nothing of it): the card is hidden.
    Hidden,
    /// Not read this time: the card keeps what it had.
    Keep,
    Rows(Vec<TopQuery>),
}

/// One reading of a server.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::app) struct Sample {
    pub(in crate::app) raw: Raw,
    pub(in crate::app) top: Top,
    /// The Replication section: what the server says of its replication (see `replication`).
    pub(in crate::app) repl: Replication,
}

/// What a session has learned about its server, kept with the session (a new session learns it again).
#[derive(Debug, Default)]
pub(in crate::app) struct Probe {
    top: TopState,
    top_read_at: Option<f64>,
    /// What the Replication section has learned (the flavor of a MySQL server, a MongoDB that is no replica set, the oplog's window).
    pub(super) repl: ReplProbe,
    /// Firebird: whether `MON$RECORD_STATS` has the record waits.
    firebird_waits: Option<bool>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum TopState {
    #[default]
    Unknown,
    Absent,
    /// The extension is there; the server's version number picks the columns.
    Present(u32),
}

pub(in crate::app) type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

impl Family {
    /// Reads the server once: the counters and, on PostgreSQL with the extension, Top queries. `clock` stamps the reading.
    pub(in crate::app) fn sample(self, session: &mut dyn DashSession, probe: &mut Probe, clock: &Clock) -> Result<Sample, ReadError> {
        // Redis's `INFO` is the counters and, in its Replication section, the replication too: read once.
        let mut redis_info = None;
        let (values, top) = match self {
            Self::Postgres => {
                let values = parse_postgres(&session.rows(POSTGRES_SQL)?)?;
                (values, self.read_top(session, probe, clock))
            }
            Self::OpenGauss => (parse_postgres(&session.rows(OPEN_GAUSS_SQL)?)?, Top::Hidden),
            Self::Mysql => (parse_mysql(&session.rows(MYSQL_SQL)?), Top::Hidden),
            Self::Clickhouse => (parse_clickhouse(&session.rows(CLICKHOUSE_SQL)?), Top::Hidden),
            Self::Redis => {
                let info = session.redis_info()?;
                let values = parse_redis_info(&info);
                redis_info = Some(info);
                (values, Top::Hidden)
            }
            Self::Mongo => (parse_mongo_server_status(&session.server_status()?)?, Top::Hidden),
            Self::SqlServer => {
                let denied = ["VIEW SERVER STATE", "VIEW SERVER PERFORMANCE STATE", "VIEW DATABASE STATE", "does not have permission"];
                let rows = session.rows(MSSQL_SQL).map_err(|error| view_access_error(error, &denied, t!("dashboard.mssql_no_view_state").into_owned()))?;
                (parse_mssql(&rows), Top::Hidden)
            }
            Self::Oracle => {
                let rows = session.rows(ORACLE_SQL).map_err(|error| view_access_error(error, &["ORA-00942", "ORA-01031"], t!("dashboard.oracle_no_v_views").into_owned()))?;
                (parse_oracle(&rows), Top::Hidden)
            }
            Self::Db2 => {
                let rows = session.rows(DB2_SQL).map_err(|error| view_access_error(error, &["SQL0551N"], t!("dashboard.db2_no_monitoring").into_owned()))?;
                (parse_db2(&rows)?, Top::Hidden)
            }
            Self::Firebird => (self.read_firebird(session, probe)?, Top::Hidden),
        };
        // After the counters, and never a reason for a failed reading: what goes wrong here is a note in the section.
        let repl = replication::read(self, session, &mut probe.repl, redis_info.as_deref());
        Ok(Sample { raw: Raw { at: clock(), values }, top, repl })
    }

    /// The counters of a Firebird database. The record waits are an extra (a release without the column has none, and what goes
    /// wrong reading them never fails the reading).
    fn read_firebird(self, session: &mut dyn DashSession, probe: &mut Probe) -> Result<Vec<(&'static str, f64)>, ReadError> {
        let mut values = parse_firebird(&session.rows(FIREBIRD_SQL)?)?;
        let has_waits = *probe.firebird_waits.get_or_insert_with(|| {
            session.rows(FIREBIRD_WAITS_PROBE).ok().and_then(|rows| rows.first()?.first()?.as_deref()?.trim().parse::<u32>().ok()).is_some_and(|count| count > 0)
        });
        if has_waits {
            if let Some(waits) = session.rows(FIREBIRD_WAITS_SQL).ok().and_then(|rows| number(rows.first()?.first()?.as_ref())) {
                values.push(("rec_waits", waits));
            }
        }
        Ok(values)
    }

    /// Top queries of a PostgreSQL server. Whatever goes wrong here (no extension, not preloaded, no privilege) hides the card: it is
    /// an extra, never a reason for a failed reading.
    fn read_top(self, session: &mut dyn DashSession, probe: &mut Probe, clock: &Clock) -> Top {
        if probe.top == TopState::Unknown {
            probe.top = match session.rows(POSTGRES_TOP_PROBE) {
                Ok(rows) => {
                    let version = rows.first().and_then(|row| row.first()?.as_deref()?.trim().parse::<u32>().ok()).unwrap_or(0);
                    let present = rows.first().and_then(|row| row.get(1)?.as_deref()?.trim().parse::<u32>().ok()).unwrap_or(0) > 0;
                    if present { TopState::Present(version) } else { TopState::Absent }
                }
                Err(_) => TopState::Absent,
            };
        }
        let TopState::Present(version) = probe.top else { return Top::Hidden };
        let now = clock();
        if probe.top_read_at.is_some_and(|at| now - at < TOP_EVERY) {
            return Top::Keep;
        }
        match session.rows(&postgres_top_sql(version)) {
            Ok(rows) => {
                probe.top_read_at = Some(now);
                Top::Rows(parse_top(&rows))
            }
            Err(_) => {
                probe.top = TopState::Absent;
                Top::Hidden
            }
        }
    }
}

fn parse_top(rows: &TextRows) -> Vec<TopQuery> {
    rows.iter()
        .filter_map(|row| {
            Some(TopQuery {
                query: row.first()?.clone()?,
                calls: number(row.get(1)?.as_ref())?,
                total_ms: number(row.get(2)?.as_ref())?,
                mean_ms: number(row.get(3)?.as_ref())?,
                rows: number(row.get(4)?.as_ref())?,
            })
        })
        .take(TOP_ROWS)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_rows(rows: &[&[&str]]) -> TextRows {
        rows.iter().map(|row| row.iter().map(|cell| Some((*cell).to_owned())).collect()).collect()
    }

    fn get(values: &[(&'static str, f64)], key: &str) -> Option<f64> {
        values.iter().find(|(name, _)| *name == key).map(|(_, value)| *value)
    }

    /// The presets that speak the catalog of their kind (Neon, Supabase, ElastiCache, ...) have the dashboard of the kind; the ones
    /// without a session list (Amazon Redshift, PlanetScale) have none.
    #[test]
    fn a_service_preset_has_the_dashboard_of_its_kind_unless_its_server_lacks_the_counters() {
        let saved = |kind, preset| SavedConnection {
            id: uuid::Uuid::nil(),
            name: String::new(),
            uri: String::new(),
            kind,
            save_password: false,
            is_pinned: false,
            disabled: false,
            ssh_tunnel: false,
            preset: engine_connect::preset::by_id(preset),
        };
        assert_eq!(Family::of(&saved(ConnectionKind::Postgres, "neon")), Some(Family::Postgres));
        assert_eq!(Family::of(&saved(ConnectionKind::Postgres, "supabase")), Some(Family::Postgres));
        assert_eq!(Family::of(&saved(ConnectionKind::Postgres, "opengauss")), Some(Family::OpenGauss), "its counters are read by a statement of its own");
        assert_eq!(Family::of(&saved(ConnectionKind::Redis, "elasticache")), Some(Family::Redis));
        assert_eq!(Family::of(&saved(ConnectionKind::Redis, "memorydb")), Some(Family::Redis));
        assert_eq!(Family::of(&saved(ConnectionKind::Mysql, "singlestore")), Some(Family::Mysql));
        assert_eq!(Family::of(&saved(ConnectionKind::Postgres, "redshift")), None);
        assert_eq!(Family::of(&saved(ConnectionKind::Mysql, "planetscale")), None);
        for id in ["materialize", "questdb", "starrocks", "doris", "oceanbase", "databend", "pglite"] {
            let kind = engine_connect::preset::by_id(id).unwrap().kind;
            assert_eq!(Family::of(&saved(kind, id)), None, "{id} keeps none of the counters of its kind");
        }
        assert_eq!(Family::of(&saved(ConnectionKind::Mssql, "azuresql")), Some(Family::SqlServer));
        assert_eq!(Family::of(&saved(ConnectionKind::Db2, "db2")), Some(Family::Db2));
        assert_eq!(Family::of(&saved(ConnectionKind::Mongodb, "mongodb")), Some(Family::Mongo));
        assert_eq!(Family::of(&saved(ConnectionKind::Mongodb, "ferretdb")), None, "FerretDB is not MongoDB: it keeps few of the counters of serverStatus");
    }

    #[test]
    fn every_chart_reads_keys_its_engine_provides() {
        let provided: [(Family, Vec<&str>); 10] = [
            (Family::Postgres, POSTGRES_KEYS.to_vec()),
            (Family::OpenGauss, POSTGRES_KEYS.to_vec()),
            (Family::Mysql, MYSQL_STATUS.iter().copied().chain(["bp_hit"]).collect()),
            (Family::Clickhouse, CLICKHOUSE_KEYS.to_vec()),
            (Family::Redis, REDIS_KEYS.iter().copied().chain(["keys"]).collect()),
            (Family::Mongo, MONGO_FIELDS.iter().map(|(key, _, _)| *key).collect()),
            (Family::SqlServer, MSSQL_KEYS.to_vec()),
            (Family::Oracle, ORACLE_KEYS.to_vec()),
            (Family::Db2, DB2_KEYS.iter().copied().chain(["bp_hit"]).collect()),
            (Family::Firebird, FIREBIRD_KEYS.iter().copied().chain(["cache_hits", "rec_waits"]).collect()),
        ];
        for (family, keys) in provided {
            for chart in family.charts() {
                assert!(!chart.series.is_empty() && chart.series.len() <= 3, "{family:?} {}", chart.id);
                for series in chart.series {
                    let used: Vec<&str> = match series.expr {
                        Expr::Gauge(key) => vec![key],
                        Expr::Rate(keys) | Expr::Delta(keys) => keys.to_vec(),
                        Expr::Percent { part, total } => part.iter().chain(total).copied().collect(),
                    };
                    for key in used {
                        assert!(keys.contains(&key), "{family:?} chart {} reads {key}, which no reading provides", chart.id);
                    }
                }
            }
        }
    }

    #[test]
    fn postgres_statement_has_a_column_for_each_key_and_reads_no_one_else_s_text() {
        // The select list names the keys' columns in order.
        let list = POSTGRES_SQL.split(" FROM ").next().unwrap();
        assert_eq!(list.split(',').count(), POSTGRES_KEYS.len(), "{list}");
        assert!(POSTGRES_SQL.contains("pid <> pg_backend_pid()"), "the dashboard's own session is not counted");
        assert!(POSTGRES_SQL.starts_with("/* tablex dashboard */") && postgres_top_sql(150_000).contains("NOT LIKE '%tablex dashboard%'"));
    }

    /// openGauss answers the same fifteen columns without the syntax it lacks (`FILTER`, `backend_type`).
    #[test]
    fn the_opengauss_statement_has_the_postgres_columns_without_what_it_lacks() {
        let list = OPEN_GAUSS_SQL.split(" FROM ").next().unwrap();
        assert_eq!(list, POSTGRES_SQL.split(" FROM ").next().unwrap());
        assert!(!OPEN_GAUSS_SQL.contains("FILTER") && !OPEN_GAUSS_SQL.contains("backend_type"));
        assert!(OPEN_GAUSS_SQL.contains("pid <> pg_backend_pid()") && OPEN_GAUSS_SQL.starts_with("/* tablex dashboard */"));
    }

    #[test]
    fn a_postgres_row_becomes_its_keys() {
        let row: Vec<String> = (1..=15).map(|n| n.to_string()).collect();
        let rows = vec![row.into_iter().map(Some).collect::<Vec<_>>()];
        let values = parse_postgres(&rows).unwrap();
        assert_eq!(values.len(), 15);
        assert_eq!(get(&values, "sess_active"), Some(1.0));
        assert_eq!(get(&values, "locks_waiting"), Some(15.0));
        assert!(parse_postgres(&Vec::new()).is_err());
        // A NULL or a word is a missing key, not a zero.
        let mut odd = rows[0].clone();
        odd[3] = None;
        odd[4] = Some("n/a".into());
        let values = parse_postgres(&vec![odd]).unwrap();
        assert_eq!((get(&values, "longest_query"), get(&values, "xact_commit"), values.len()), (None, None, 13));
    }

    #[test]
    fn mysql_status_keeps_its_counters_and_derives_the_buffer_pool_hits() {
        let rows = text_rows(&[&["Threads_connected", "7"], &["Questions", "12345"], &["Innodb_buffer_pool_read_requests", "1000"], &["Innodb_buffer_pool_reads", "10"], &["Uptime", "5"]]);
        let values = parse_mysql(&rows);
        assert_eq!(get(&values, "Threads_connected"), Some(7.0));
        assert_eq!(get(&values, "bp_hit"), Some(990.0));
        assert_eq!(get(&values, "Uptime"), None, "only what the charts read");
        // Status names are case-insensitive on some servers.
        assert_eq!(get(&parse_mysql(&text_rows(&[&["questions", "3"]])), "Questions"), Some(3.0));
        assert_eq!(get(&parse_mysql(&text_rows(&[&["Questions", "3"]])), "bp_hit"), None, "no pool, no derived key");
    }

    #[test]
    fn db2_statement_has_a_column_for_each_key_and_a_row_becomes_its_keys() {
        let list = DB2_SQL.split(" FROM ").next().unwrap();
        assert_eq!(list.split(',').count(), DB2_KEYS.len(), "{list}");
        assert!(DB2_SQL.contains("MON_GET_DATABASE(-2)") && DB2_SQL.contains("MON_GET_TRANSACTION_LOG(-2)"));
        let row: Vec<String> = (1..=17).map(|n| n.to_string()).collect();
        let values = parse_db2(&vec![row.into_iter().map(Some).collect::<Vec<_>>()]).unwrap();
        assert_eq!((get(&values, "conns"), get(&values, "log_available")), (Some(1.0), Some(17.0)));
        // Hits are the logical reads that did not go to disk.
        assert_eq!(get(&values, "bp_hit"), Some(14.0 - 15.0));
        assert!(parse_db2(&Vec::new()).is_err());
        // A NULL (an infinite log has no space left to give) or a word is a missing key, not a zero; without reads there are no hits.
        let odd = vec![(1..=17).map(|n| if n == 17 || n == 14 { None } else { Some(n.to_string()) }).collect::<Vec<_>>()];
        let values = parse_db2(&odd).unwrap();
        assert_eq!((get(&values, "log_available"), get(&values, "pool_l_reads"), get(&values, "bp_hit"), values.len()), (None, None, None, 15));
    }

    #[test]
    fn firebird_statement_has_a_column_for_each_key_and_a_row_becomes_its_keys() {
        let list = FIREBIRD_SQL.split(" FROM ").next().unwrap();
        assert_eq!(list.split(',').count(), FIREBIRD_KEYS.len(), "{list}");
        assert!(FIREBIRD_SQL.contains("MON$ATTACHMENT_ID <> CURRENT_CONNECTION"), "the dashboard's own session is not counted");
        assert!(FIREBIRD_SQL.contains("MON$STAT_GROUP = 0") && FIREBIRD_SQL.contains("MON$SYSTEM_FLAG = 0"));
        let row: Vec<String> = (1..=17).map(|n| n.to_string()).collect();
        let values = parse_firebird(&vec![row.into_iter().map(Some).collect::<Vec<_>>()]).unwrap();
        assert_eq!((get(&values, "att_active"), get(&values, "mem_max")), (Some(1.0), Some(17.0)));
        // The cache served the fetches that were not reads: 10 fetches, 8 reads.
        assert_eq!((get(&values, "page_reads"), get(&values, "page_fetches"), get(&values, "cache_hits")), (Some(8.0), Some(10.0), Some(2.0)));
        assert!(parse_firebird(&Vec::new()).is_err());
        // A NULL or a word is a missing key, not a zero; without the fetches there are no hits.
        let odd = vec![(1..=17).map(|n| if n == 10 { None } else if n == 4 { Some("n/a".to_owned()) } else { Some(n.to_string()) }).collect::<Vec<_>>()];
        let values = parse_firebird(&odd).unwrap();
        assert_eq!((get(&values, "page_fetches"), get(&values, "longest_query"), get(&values, "cache_hits"), values.len()), (None, None, None, 15));
    }

    #[test]
    fn firebird_reads_the_record_waits_only_where_the_server_counts_them() {
        struct Server {
            waits_column: bool,
            asked: Vec<String>,
        }
        impl DashSession for Server {
            fn rows(&mut self, sql: &str) -> Result<TextRows, ReadError> {
                self.asked.push(sql.chars().take(40).collect());
                Ok(if sql == FIREBIRD_SQL {
                    text_rows(&[&["1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "11", "12", "13", "14", "15", "16", "17"]])
                } else if sql == FIREBIRD_WAITS_PROBE {
                    text_rows(&[&[if self.waits_column { "1" } else { "0" }]])
                } else {
                    text_rows(&[&["42"]])
                })
            }
            fn redis_info(&mut self) -> Result<String, ReadError> {
                Ok(String::new())
            }
            fn server_status(&mut self) -> Result<serde_json::Value, ReadError> {
                Ok(serde_json::Value::Null)
            }
        }
        let clock: Clock = Arc::new(|| 1.0);
        let mut probe = Probe::default();
        let mut with = Server { waits_column: true, asked: Vec::new() };
        let sample = Family::Firebird.sample(&mut with, &mut probe, &clock).unwrap();
        assert_eq!(get(&sample.raw.values, "rec_waits"), Some(42.0));
        // The probe is asked once per session: the second reading is the counters and the waits.
        Family::Firebird.sample(&mut with, &mut probe, &clock).unwrap();
        assert_eq!(with.asked.iter().filter(|sql| sql.starts_with("SELECT COUNT(*) FROM RDB$RELATION_FIELDS")).count(), 1);
        let mut without = Server { waits_column: false, asked: Vec::new() };
        let sample = Family::Firebird.sample(&mut without, &mut Probe::default(), &clock).unwrap();
        assert_eq!((get(&sample.raw.values, "rec_waits"), sample.raw.values.len()), (None, 18));
        assert_eq!(sample.top, Top::Hidden);
    }

    #[test]
    fn db2_without_the_monitoring_privilege_is_one_line_of_its_own() {
        struct Refused;
        impl DashSession for Refused {
            fn rows(&mut self, _: &str) -> Result<TextRows, ReadError> {
                Err(ReadError::from_server("SQL0551N  \"APP\" does not have the required authorization or privilege to perform operation \"EXECUTE\" on object \"SYSPROC.MON_GET_DATABASE\".  SQLSTATE=42501".into()))
            }
            fn redis_info(&mut self) -> Result<String, ReadError> {
                Ok(String::new())
            }
            fn server_status(&mut self) -> Result<serde_json::Value, ReadError> {
                Ok(serde_json::Value::Null)
            }
        }
        let clock: Clock = Arc::new(|| 1.0);
        let error = Family::Db2.sample(&mut Refused, &mut Probe::default(), &clock).unwrap_err();
        assert!(matches!(error, ReadError::Denied(_)) && error.to_string().contains("DATAACCESS") && !error.to_string().contains('\n'), "{error}");
    }

    #[test]
    fn clickhouse_metrics_and_events_are_told_apart_by_their_prefix() {
        let values = parse_clickhouse(&text_rows(&[&["m.Query", "2"], &["e.Query", "900"], &["e.SelectedRows", "1e3"], &["x.Other", "1"]]));
        assert_eq!((get(&values, "m.Query"), get(&values, "e.Query"), get(&values, "e.SelectedRows")), (Some(2.0), Some(900.0), Some(1000.0)));
        assert_eq!(values.len(), 3);
    }

    #[test]
    fn the_info_of_several_masters_is_one_report_with_the_counters_added_up() {
        let one = "connected_clients:3\r\nused_memory:100\r\ntotal_commands_processed:10\r\ndb0:keys=4,expires=0\r\n";
        let two = "connected_clients:2\r\nused_memory:50\r\ntotal_commands_processed:5\r\nkeyspace_hits:7\r\ndb0:keys=6,expires=1\r\n";
        let added = add_up_redis_info([one, two]);
        let values = parse_redis_info(&added);
        let get = |name: &str| values.iter().find(|(key, _)| *key == name).map(|(_, value)| *value);
        assert_eq!(get("connected_clients"), Some(5.0));
        assert_eq!(get("used_memory"), Some(150.0));
        assert_eq!(get("total_commands_processed"), Some(15.0));
        assert_eq!(get("keyspace_hits"), Some(7.0));
        assert_eq!(get("keys"), Some(10.0));
    }

    #[test]
    fn redis_info_gives_the_counters_and_the_keys_of_every_database() {
        let info = "# Clients\r\nconnected_clients:4\r\n\r\n# Memory\r\nused_memory:1048576\r\nused_memory_human:1.00M\r\n# Stats\r\ntotal_commands_processed:100\r\nkeyspace_hits:90\r\nkeyspace_misses:10\r\n# Keyspace\r\ndb0:keys=3,expires=0,avg_ttl=0\r\ndb5:keys=4,expires=1,avg_ttl=7\r\n";
        let values = parse_redis_info(info);
        assert_eq!(get(&values, "connected_clients"), Some(4.0));
        assert_eq!(get(&values, "used_memory"), Some(1_048_576.0));
        assert_eq!(get(&values, "keys"), Some(7.0));
        assert_eq!(get(&values, "used_memory_human"), None);
        assert_eq!(get(&parse_redis_info("# Keyspace\r\n"), "keys"), Some(0.0), "an empty server has no keys");
    }

    struct Script {
        statements: Vec<String>,
        answers: Vec<(&'static str, Result<TextRows, ReadError>)>,
    }

    impl DashSession for Script {
        fn rows(&mut self, sql: &str) -> Result<TextRows, ReadError> {
            // The Replication section reads after the counters: these scripts are not about it (a note, never a failed sample).
            if ["dataguard", "IsHadrEnabled", "pg_stat_replication", "pg_is_in_recovery", "system.replicas"].iter().any(|word| sql.contains(word)) {
                return Err(ReadError::Failed("not scripted".into()));
            }
            self.statements.push(sql.to_owned());
            let at = self.answers.iter().position(|(needle, _)| sql.contains(needle)).unwrap_or_else(|| panic!("an unexpected statement: {sql}"));
            self.answers[at].1.clone()
        }

        fn redis_info(&mut self) -> Result<String, ReadError> {
            Ok(String::new())
        }

        fn server_status(&mut self) -> Result<serde_json::Value, ReadError> {
            Err(ReadError::Malformed("no MongoDB here".into()))
        }
    }

    /// A MongoDB server that answers `serverStatus` with `reply`.
    struct MongoScript(Result<serde_json::Value, ReadError>);

    impl DashSession for MongoScript {
        fn rows(&mut self, _: &str) -> Result<TextRows, ReadError> {
            Err(ReadError::Malformed("no SQL here".into()))
        }

        fn redis_info(&mut self) -> Result<String, ReadError> {
            Err(ReadError::Malformed("no Redis here".into()))
        }

        fn server_status(&mut self) -> Result<serde_json::Value, ReadError> {
            self.0.clone()
        }
    }

    /// A 7.0 replica-set member as the driver gives it: canonical Extended JSON (`$numberLong`, `$numberDouble`), every section the
    /// charts read, and sections they do not.
    fn status_7_0() -> serde_json::Value {
        let long = |n: i64| serde_json::json!({ "$numberLong": n.to_string() });
        serde_json::json!({
            "host": "rs-a:27017", "version": "7.0.14", "process": "mongod", "pid": long(1), "uptime": { "$numberDouble": "86400.0" },
            "asserts": { "regular": 0, "warning": 0, "msg": 0, "user": 12, "tripwire": 0, "rollovers": 0 },
            "connections": { "current": 41, "available": 51159, "totalCreated": 900, "active": 3 },
            "globalLock": { "totalTime": long(86_400_000_000), "currentQueue": { "total": 0, "readers": 0, "writers": 0 }, "activeClients": { "total": 12, "readers": 2, "writers": 1 } },
            "mem": { "bits": 64, "resident": 2048, "virtual": 5120, "supported": true },
            "metrics": { "document": { "deleted": long(10), "inserted": long(2000), "returned": long(500_000), "updated": long(300) }, "commands": { "find": { "total": long(7) } } },
            "network": { "bytesIn": long(5_000_000_000), "bytesOut": long(9_000_000_000), "numRequests": long(100) },
            "opcounters": { "insert": long(2000), "query": long(7000), "update": long(300), "delete": long(10), "getmore": long(50), "command": long(120_000) },
            "repl": { "setName": "rs", "ismaster": true },
            "wiredTiger": { "cache": { "bytes currently in the cache": long(1_500_000_000), "maximum bytes configured": long(3_221_225_472), "tracked dirty bytes in the cache": long(1) } },
            "ok": { "$numberDouble": "1.0" }
        })
    }

    /// A 4.4 standalone: no `wiredTiger` (an in-memory engine), no `metrics.document`, plain numbers.
    fn status_4_4() -> serde_json::Value {
        serde_json::json!({
            "version": "4.4.29", "uptime": 5000.0,
            "connections": { "current": 3, "available": 819_197 },
            "globalLock": { "activeClients": { "total": 0, "readers": 0, "writers": 0 } },
            "mem": { "resident": 120, "virtual": 1500 },
            "metrics": { "commands": {} },
            "network": { "bytesIn": 1000, "bytesOut": 2000 },
            "opcounters": { "insert": 1, "query": 2, "update": 3, "delete": 4, "getmore": 5, "command": 6 },
            "ok": 1.0
        })
    }

    #[test]
    fn a_mongodb_server_status_gives_its_counters_in_the_unit_of_their_chart() {
        let values = parse_mongo_server_status(&status_7_0()).unwrap();
        assert_eq!(values.len(), MONGO_FIELDS.len());
        assert_eq!((get(&values, "op_query"), get(&values, "op_command")), (Some(7000.0), Some(120_000.0)));
        assert_eq!((get(&values, "conn_current"), get(&values, "conn_active")), (Some(41.0), Some(3.0)));
        assert_eq!((get(&values, "net_in"), get(&values, "net_out")), (Some(5.0e9), Some(9.0e9)));
        assert_eq!(get(&values, "mem_resident"), Some(2048.0 * 1_048_576.0), "megabytes become bytes");
        assert_eq!((get(&values, "wt_cache_used"), get(&values, "wt_cache_max")), (Some(1.5e9), Some(3_221_225_472.0)));
        assert_eq!((get(&values, "clients_readers"), get(&values, "clients_writers")), (Some(2.0), Some(1.0)));
        assert_eq!((get(&values, "doc_returned"), get(&values, "doc_deleted")), (Some(500_000.0), Some(10.0)));
    }

    #[test]
    fn a_server_without_a_section_leaves_its_keys_out_and_is_not_an_error() {
        let values = parse_mongo_server_status(&status_4_4()).unwrap();
        for missing in ["conn_active", "wt_cache_used", "wt_cache_max", "doc_returned", "doc_inserted", "doc_updated", "doc_deleted"] {
            assert_eq!(get(&values, missing), None, "{missing}");
        }
        assert_eq!((get(&values, "op_getmore"), get(&values, "net_out"), get(&values, "mem_resident")), (Some(5.0), Some(2000.0), Some(120.0 * 1_048_576.0)));
        assert_eq!(values.len(), 12);
        // A word, a NaN and a missing document are not numbers.
        let odd = serde_json::json!({ "ok": 1, "opcounters": { "insert": "many", "query": { "$numberDouble": "NaN" } }, "mem": 7 });
        assert_eq!(parse_mongo_server_status(&odd).unwrap(), []);
    }

    #[test]
    fn a_server_that_refuses_server_status_is_one_error_in_its_own_words() {
        let denied = serde_json::json!({ "ok": { "$numberDouble": "0.0" }, "errmsg": "not authorized on admin to execute command { serverStatus: 1 }", "code": 13, "codeName": "Unauthorized" });
        let error = parse_mongo_server_status(&denied).unwrap_err();
        assert_eq!(error.to_string(), "not authorized on admin to execute command { serverStatus: 1 }");
        assert!(parse_mongo_server_status(&serde_json::json!({ "ok": 0 })).is_err());
        assert!(parse_mongo_server_status(&serde_json::Value::Null).is_err(), "not a reply at all");
        let mut session = MongoScript(Ok(denied));
        assert!(Family::Mongo.sample(&mut session, &mut Probe::default(), &clock_at(vec![1.0])).is_err());
    }

    #[test]
    fn mongodb_counters_become_per_second_rates_and_a_reset_is_a_gap() {
        use super::super::series::eval_chart;
        let mut session = MongoScript(Ok(status_7_0()));
        let mut probe = Probe::default();
        let clock = clock_at(vec![100.0, 110.0, 120.0]);
        let first = Family::Mongo.sample(&mut session, &mut probe, &clock).unwrap();
        assert_eq!((first.raw.at, &first.top), (100.0, &Top::Hidden));
        // Ten seconds later: 100 queries, 20 inserts, 5 updates, nothing deleted, 10 000 bytes in.
        let mut next = status_7_0();
        for (section, key, grown) in [("opcounters", "query", 7100), ("opcounters", "insert", 2020), ("opcounters", "update", 305), ("opcounters", "delete", 10), ("network", "bytesIn", 5_000_010_000i64)] {
            next[section][key] = serde_json::json!({ "$numberLong": grown.to_string() });
        }
        session.0 = Ok(next);
        let second = Family::Mongo.sample(&mut session, &mut probe, &clock).unwrap();
        let chart = |id: &str| MONGO_CHARTS.iter().find(|chart| chart.id == id).unwrap();
        assert_eq!(eval_chart(chart("ops_read"), &second.raw, Some(&first.raw)), [Some(10.0), Some(0.0)]);
        assert_eq!(eval_chart(chart("ops_write"), &second.raw, Some(&first.raw)), [Some(2.0), Some(0.5), Some(0.0)]);
        assert_eq!(eval_chart(chart("traffic"), &second.raw, Some(&first.raw)), [Some(1000.0), Some(0.0)]);
        assert_eq!(eval_chart(chart("connections"), &second.raw, None), [Some(41.0), Some(3.0)], "gauges need no second reading");
        // The server restarted: its counters start again from a small number, which is a gap, not a negative rate.
        session.0 = Ok(status_4_4());
        let restarted = Family::Mongo.sample(&mut session, &mut probe, &clock).unwrap();
        assert_eq!(eval_chart(chart("ops_read"), &restarted.raw, Some(&second.raw)), [None, None]);
        assert_eq!(eval_chart(chart("docs_read"), &restarted.raw, Some(&second.raw)), [None], "a missing section is no data");
    }

    /// What `MSSQL_SQL` answers on a SQL Server 2019 (a named instance's objects are prefixed `MSSQL$NAME:`).
    fn mssql_rows(prefix: &str, batches: &str, ratio: &str, base: &str) -> TextRows {
        text_rows(&[
            &[&format!("{prefix}:SQL Statistics"), "Batch Requests/sec", batches],
            &[&format!("{prefix}:Databases"), "Transactions/sec", "88000"],
            &[&format!("{prefix}:Locks"), "Lock Waits/sec", "120"],
            &[&format!("{prefix}:Locks"), "Number of Deadlocks/sec", "2"],
            &[&format!("{prefix}:Buffer Manager"), "Page life expectancy", "5400"],
            &[&format!("{prefix}:Buffer Manager"), "Buffer cache hit ratio", ratio],
            &[&format!("{prefix}:Buffer Manager"), "Buffer cache hit ratio base", base],
            &[&format!("{prefix}:General Statistics"), "User Connections", "17"],
            &[&format!("{prefix}:Memory Manager"), "Total Server Memory (KB)", "2097152"],
            &["sessions", "RUNNING", "3"],
            &["requests", "BLOCKED", "1"],
        ])
    }

    #[test]
    fn sql_server_counters_become_keys_in_their_unit_and_the_ratio_is_a_fraction() {
        let values = parse_mssql(&mssql_rows("SQLServer", "1000000", "9900", "10000"));
        assert_eq!((get(&values, "batch_requests"), get(&values, "transactions"), get(&values, "lock_waits"), get(&values, "deadlocks")), (Some(1_000_000.0), Some(88_000.0), Some(120.0), Some(2.0)));
        assert_eq!((get(&values, "page_life"), get(&values, "user_connections"), get(&values, "buffer_hit")), (Some(5400.0), Some(17.0), Some(99.0)));
        assert_eq!(get(&values, "server_memory"), Some(2_097_152.0 * 1024.0), "kilobytes become bytes");
        assert_eq!((get(&values, "sess_running"), get(&values, "sess_sleeping"), get(&values, "blocked")), (Some(3.0), Some(0.0), Some(1.0)), "a state nobody is in is zero");
        assert_eq!(get(&values, "hit_ratio"), None, "only the keys the charts read");
        // A named instance has its own prefix; a server with no base counter has no ratio.
        let named = parse_mssql(&mssql_rows("MSSQL$SALES", "5", "1", "0"));
        assert_eq!((get(&named, "batch_requests"), get(&named, "buffer_hit")), (Some(5.0), None));
        // A NULL or a word is a missing key.
        let odd = text_rows(&[&["SQLServer:SQL Statistics", "Batch Requests/sec", "n/a"], &["SQLServer:Locks", "Other", "1"]]);
        assert_eq!(parse_mssql(&odd), [("sess_running", 0.0), ("sess_sleeping", 0.0)]);
    }

    #[test]
    fn sql_server_statement_reads_only_the_totals_and_is_constant() {
        assert!(MSSQL_SQL.starts_with("/* tablex dashboard */ SELECT") && MSSQL_SQL.contains("sys.dm_os_performance_counters") && MSSQL_SQL.contains("sys.dm_exec_sessions"));
        assert!(MSSQL_SQL.contains("IN ('', '_Total')") && MSSQL_SQL.contains("session_id <> @@SPID"), "the totals only, and not the dashboard's own session");
        for (_, counter, ..) in MSSQL_COUNTERS {
            assert!(MSSQL_SQL.contains(&format!("'{counter}'")), "{counter}");
        }
    }

    #[test]
    fn sql_server_counters_become_rates_and_a_restart_is_a_gap() {
        use super::super::series::eval_chart;
        let mut session = Script { statements: Vec::new(), answers: vec![("sys.dm_os_performance_counters", Ok(mssql_rows("SQLServer", "1000", "9900", "10000")))] };
        let mut probe = Probe::default();
        let clock = clock_at(vec![100.0, 110.0, 120.0]);
        let first = Family::SqlServer.sample(&mut session, &mut probe, &clock).unwrap();
        assert_eq!((first.raw.at, &first.top), (100.0, &Top::Hidden));
        // Ten seconds later: 500 batches, 100 transactions, 10 lock waits.
        session.answers[0].1 = Ok(text_rows(&[
            &["SQLServer:SQL Statistics", "Batch Requests/sec", "1500"],
            &["SQLServer:Databases", "Transactions/sec", "88100"],
            &["SQLServer:Locks", "Lock Waits/sec", "130"],
            &["SQLServer:Locks", "Number of Deadlocks/sec", "2"],
        ]));
        let second = Family::SqlServer.sample(&mut session, &mut probe, &clock).unwrap();
        let chart = |id: &str| MSSQL_CHARTS.iter().find(|chart| chart.id == id).unwrap();
        assert_eq!(eval_chart(chart("batch_requests"), &second.raw, Some(&first.raw)), [Some(50.0)]);
        assert_eq!(eval_chart(chart("tps"), &second.raw, Some(&first.raw)), [Some(10.0)]);
        assert_eq!(eval_chart(chart("lock_wait_rate"), &second.raw, Some(&first.raw)), [Some(1.0)]);
        assert_eq!(eval_chart(chart("deadlocks"), &second.raw, Some(&first.raw)), [Some(0.0)]);
        assert_eq!(eval_chart(chart("cache_hit"), &first.raw, None), [Some(99.0)], "a gauge needs no second reading");
        // The server restarted: its counters start again.
        session.answers[0].1 = Ok(mssql_rows("SQLServer", "20", "9900", "10000"));
        let restarted = Family::SqlServer.sample(&mut session, &mut probe, &clock).unwrap();
        assert_eq!(eval_chart(chart("batch_requests"), &restarted.raw, Some(&second.raw)), [None]);
    }

    #[test]
    fn a_login_without_view_server_state_gets_one_line_that_says_what_to_grant() {
        let denied = "Msg 300, Level 14: VIEW SERVER STATE permission was denied on object 'server', database 'master'.";
        let mut session = Script { statements: Vec::new(), answers: vec![("sys.dm_os_performance_counters", Err(ReadError::from_server(denied.into())))] };
        let error = Family::SqlServer.sample(&mut session, &mut Probe::default(), &clock_at(vec![1.0])).unwrap_err();
        assert!(matches!(error, ReadError::Denied(_)) && error.to_string().contains("grant it VIEW SERVER STATE") && !error.to_string().contains('\n'), "{error}");
        // Any other failure keeps the server's words.
        let mut session = Script { statements: Vec::new(), answers: vec![("sys.dm_os_performance_counters", Err(ReadError::from_server("Login timeout expired".into())))] };
        assert_eq!(Family::SqlServer.sample(&mut session, &mut Probe::default(), &clock_at(vec![1.0])).unwrap_err().to_string(), "Login timeout expired");
    }

    /// What `ORACLE_SQL` answers on an Oracle 19c PDB.
    fn oracle_rows(commits: &str, logical: &str, cache_reads: &str) -> TextRows {
        text_rows(&[
            &["user commits", commits],
            &["user rollbacks", "12"],
            &["physical reads", "52000"],
            &["physical reads cache", cache_reads],
            &["physical writes", "9000"],
            &["redo size", "734003200"],
            &["parse count (total)", "40000"],
            &["parse count (hard)", "300"],
            &["execute count", "120000"],
            &["session logical reads", logical],
            &["sess_active", "2"],
            &["sess_blocked", "0"],
            &["sess_killed", "1"],
        ])
    }

    #[test]
    fn oracle_statistics_become_keys_and_the_cache_hits_are_the_reads_the_cache_served() {
        let values = parse_oracle(&oracle_rows("5000", "1000000", "50000"));
        assert_eq!((get(&values, "user_commits"), get(&values, "user_rollbacks"), get(&values, "physical_reads"), get(&values, "physical_writes")), (Some(5000.0), Some(12.0), Some(52_000.0), Some(9000.0)));
        assert_eq!((get(&values, "redo_size"), get(&values, "parse_total"), get(&values, "parse_hard"), get(&values, "executions")), (Some(734_003_200.0), Some(40_000.0), Some(300.0), Some(120_000.0)));
        assert_eq!(get(&values, "cache_hits"), Some(950_000.0));
        assert_eq!((get(&values, "sess_active"), get(&values, "sess_inactive"), get(&values, "sess_blocked")), (Some(2.0), Some(0.0), Some(0.0)), "a status nobody has is zero");
        assert_eq!(get(&values, "sess_killed"), None, "only what the charts read");
        assert_eq!(get(&values, "physical reads cache"), None);
        // No logical reads statistic: no ratio. Scientific notation (TO_CHAR of a big number) is a number.
        assert_eq!(get(&parse_oracle(&text_rows(&[&["physical reads cache", "5"]])), "cache_hits"), None);
        assert_eq!(get(&parse_oracle(&text_rows(&[&["redo size", "1.5E+12"]])), "redo_size"), Some(1.5e12));
    }

    #[test]
    fn oracle_statement_reads_the_two_views_and_not_its_own_session() {
        assert!(ORACLE_SQL.contains("FROM v$sysstat") && ORACLE_SQL.contains("FROM v$session") && ORACLE_SQL.contains("SYS_CONTEXT('USERENV', 'SID')"));
        assert!(!ORACLE_SQL.contains(';'), "one statement, no terminator");
        for (name, _) in ORACLE_STATS {
            assert!(ORACLE_SQL.contains(&format!("'{name}'")), "{name}");
        }
        assert!(ORACLE_SQL.contains(&format!("'{ORACLE_CACHE_READS}'")));
    }

    #[test]
    fn oracle_counters_become_rates_and_the_hit_ratio_is_the_interval_s() {
        use super::super::series::eval_chart;
        let mut session = Script { statements: Vec::new(), answers: vec![("v$sysstat", Ok(oracle_rows("5000", "1000000", "50000")))] };
        let mut probe = Probe::default();
        let clock = clock_at(vec![100.0, 110.0, 120.0]);
        let first = Family::Oracle.sample(&mut session, &mut probe, &clock).unwrap();
        // Ten seconds later: 50 commits, 1 000 000 more logical reads of which 10 000 went to disk, 300 redo bytes.
        session.answers[0].1 = Ok(text_rows(&[
            &["user commits", "5050"],
            &["user rollbacks", "12"],
            &["physical reads", "62000"],
            &["physical reads cache", "60000"],
            &["session logical reads", "2000000"],
            &["redo size", "734003500"],
        ]));
        let second = Family::Oracle.sample(&mut session, &mut probe, &clock).unwrap();
        let chart = |id: &str| ORACLE_CHARTS.iter().find(|chart| chart.id == id).unwrap();
        assert_eq!(eval_chart(chart("tps"), &second.raw, Some(&first.raw)), [Some(5.0)]);
        assert_eq!(eval_chart(chart("redo"), &second.raw, Some(&first.raw)), [Some(30.0)]);
        assert_eq!(eval_chart(chart("cache_hit"), &second.raw, Some(&first.raw)), [Some(99.0)]);
        assert_eq!(eval_chart(chart("physical_io"), &second.raw, Some(&first.raw)), [Some(1000.0), None], "a statistic the server did not give is no data");
        assert_eq!(eval_chart(chart("sessions"), &first.raw, None), [Some(2.0), Some(0.0)]);
        // The instance restarted: the statistics start again.
        session.answers[0].1 = Ok(oracle_rows("1", "10", "5"));
        let restarted = Family::Oracle.sample(&mut session, &mut probe, &clock).unwrap();
        assert_eq!(eval_chart(chart("tps"), &restarted.raw, Some(&second.raw)), [None]);
        assert_eq!(eval_chart(chart("cache_hit"), &restarted.raw, Some(&second.raw)), [None]);
    }

    #[test]
    fn an_oracle_account_without_the_views_gets_one_line_that_says_what_to_grant() {
        for code in ["ORA-00942: table or view does not exist", "ORA-01031: insufficient privileges"] {
            let mut session = Script { statements: Vec::new(), answers: vec![("v$sysstat", Err(ReadError::from_server(code.into())))] };
            let error = Family::Oracle.sample(&mut session, &mut Probe::default(), &clock_at(vec![1.0])).unwrap_err();
            assert!(matches!(error, ReadError::Denied(_)) && error.to_string().contains("SELECT_CATALOG_ROLE") && !error.to_string().contains('\n'), "{error}");
        }
        let mut session = Script { statements: Vec::new(), answers: vec![("v$sysstat", Err(ReadError::from_server("ORA-12541: TNS:no listener".into())))] };
        assert_eq!(Family::Oracle.sample(&mut session, &mut Probe::default(), &clock_at(vec![1.0])).unwrap_err().to_string(), "ORA-12541: TNS:no listener");
    }

    fn pg_row() -> TextRows {
        vec![(1..=15).map(|n| Some(n.to_string())).collect()]
    }

    fn top_row() -> TextRows {
        text_rows(&[&["SELECT 1", "10", "250.5", "25.05", "10"]])
    }

    fn clock_at(times: Vec<f64>) -> Clock {
        let next = std::sync::Mutex::new(times.into_iter());
        Arc::new(move || next.lock().unwrap().next().unwrap_or(f64::MAX))
    }

    #[test]
    fn top_queries_are_probed_once_read_at_most_every_few_seconds_and_hidden_when_absent() {
        let mut session = Script {
            statements: Vec::new(),
            answers: vec![("/* tablex dashboard */ SELECT a.active", Ok(pg_row())), ("server_version_num", Ok(text_rows(&[&["150004", "1"]]))), ("FROM pg_stat_statements", Ok(top_row()))],
        };
        let mut probe = Probe::default();
        // Each sample asks the clock twice: for the top gate, then for its stamp (a gate that finds the extension absent asks once).
        let clock = clock_at(vec![100.0, 100.0, 101.0, 101.0, 106.0, 106.0]);
        let first = Family::Postgres.sample(&mut session, &mut probe, &clock).unwrap();
        assert!(matches!(&first.top, Top::Rows(rows) if rows.len() == 1 && rows[0].calls == 10.0 && rows[0].mean_ms == 25.05), "{first:?}");
        assert_eq!(first.raw.at, 100.0);
        let second = Family::Postgres.sample(&mut session, &mut probe, &clock).unwrap();
        assert_eq!(second.top, Top::Keep, "read again only after a few seconds");
        let third = Family::Postgres.sample(&mut session, &mut probe, &clock).unwrap();
        assert!(matches!(third.top, Top::Rows(_)));
        let probes = session.statements.iter().filter(|sql| sql.contains("server_version_num")).count();
        assert_eq!(probes, 1, "the extension is probed once per session");
        assert!(session.statements.iter().any(|sql| sql.contains("total_exec_time")), "PostgreSQL 15 names its columns total_exec_time");

        // No extension: hidden, and nothing else is asked.
        let mut session = Script { statements: Vec::new(), answers: vec![("/* tablex dashboard */ SELECT a.active", Ok(pg_row())), ("server_version_num", Ok(text_rows(&[&["120000", "0"]])))] };
        let sample = Family::Postgres.sample(&mut session, &mut Probe::default(), &clock_at(vec![1.0, 1.0, 1.0])).unwrap();
        assert_eq!(sample.top, Top::Hidden);
        // A view that errors (not preloaded) hides the card instead of failing the reading, and PostgreSQL 12 names its columns total_time.
        let mut session = Script {
            statements: Vec::new(),
            answers: vec![
                ("/* tablex dashboard */ SELECT a.active", Ok(pg_row())),
                ("server_version_num", Ok(text_rows(&[&["120000", "1"]]))),
                ("FROM pg_stat_statements", Err(ReadError::from_server("pg_stat_statements must be loaded via shared_preload_libraries".into()))),
            ],
        };
        let sample = Family::Postgres.sample(&mut session, &mut Probe::default(), &clock_at(vec![1.0, 1.0, 1.0])).unwrap();
        assert_eq!(sample.top, Top::Hidden);
        assert!(session.statements.last().unwrap().contains("total_time") && !session.statements.last().unwrap().contains("exec_time"));
    }

    #[test]
    fn a_failed_statement_fails_the_reading() {
        let mut session = Script { statements: Vec::new(), answers: vec![("SHOW GLOBAL STATUS", Err(ReadError::from_server("denied".into())))] };
        assert!(Family::Mysql.sample(&mut session, &mut Probe::default(), &clock_at(vec![1.0])).is_err());
    }
}
