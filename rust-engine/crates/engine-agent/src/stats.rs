//! `server_stats`: one snapshot of the numbers a server shows on its load, per engine, as
//! `name -> value` with a unit. The sources are the ones the app's Server Dashboard reads
//! (PostgreSQL `pg_stat_*`, MySQL and MariaDB `SHOW GLOBAL STATUS`, ClickHouse `system.metrics` and
//! `system.events`, SQL Server `sys.dm_os_performance_counters`, Oracle `v$sysstat`, Db2 `MON_GET_DATABASE`, Firebird the `MON$` tables, Trino `system.runtime`,
//! Redis `INFO`, MongoDB `serverStatus`). Pure text and parsing; nothing here talks to a server.
//!
//! Names say what they are: `*_total` is a counter that only grows since the server started (a
//! rate needs two samples, `sampled_at` apart), `*_bytes`, `*_seconds` and `*_percent` carry their
//! unit, anything else is a count or a level read now.

use crate::error::AgentError;
use crate::ports::ConnectionKind;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One number of the snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatItem {
    pub name: String,
    pub value: f64,
    /// `count`, `bytes`, `seconds`, `percent` or `counter` (grows since the server started).
    pub unit: String,
}

fn unit_of(name: &str) -> &'static str {
    if name.ends_with("_total") {
        "counter"
    } else if name.ends_with("_bytes") {
        "bytes"
    } else if name.ends_with("_seconds") {
        "seconds"
    } else if name.ends_with("_percent") {
        "percent"
    } else {
        "count"
    }
}

fn item(name: &str, value: f64) -> StatItem {
    StatItem { name: name.to_owned(), value, unit: unit_of(name).to_owned() }
}

/// Why `kind` has no snapshot, or `None`.
pub(crate) fn not_available(kind: ConnectionKind) -> Option<&'static str> {
    match kind {
        ConnectionKind::Sqlite | ConnectionKind::DuckDb => {
            Some("SQLite and DuckDB run inside the process that opened them: there is no server load to show")
        }
        ConnectionKind::Cassandra => Some(
            "Cassandra and ScyllaDB publish their counters through JMX and the metrics endpoint of each node, not through a CQL statement a single connection can read",
        ),
        ConnectionKind::Elasticsearch => Some(
            "Elasticsearch and OpenSearch report their load as nested JSON (`GET _cluster/stats`, `GET _nodes/stats`), not as rows a statistics table can show: send that request with execute_query",
        ),
        ConnectionKind::Kafka => Some(
            "Kafka reports its load through JMX metrics of each broker, not through a request a single connection can answer: `SHOW CLUSTER`, `SHOW BROKERS` and `LAG <group>` (execute_query) are what the connection can read",
        ),
        ConnectionKind::Nats => Some(
            "a NATS server reports its load on its monitoring endpoint (`/varz`, HTTP), not through the protocol: `nats_read` with kind `info` has the server and JetStream usage",
        ),
        ConnectionKind::Dynamodb => Some(crate::dynamodb::NO_STATS),
        _ => None,
    }
}

/// The statement that answers `(source name, value)` rows for a SQL engine, and the names it reads
/// mapped to ours.
pub(crate) fn sql(kind: ConnectionKind) -> Option<(&'static str, &'static [(&'static str, &'static str)])> {
    Some(match kind {
        ConnectionKind::PostgreSql => (
            "SELECT 'sessions_active', count(*) FILTER (WHERE state = 'active')::text FROM pg_catalog.pg_stat_activity WHERE backend_type = 'client backend' \
             UNION ALL SELECT 'sessions_idle', count(*) FILTER (WHERE state = 'idle')::text FROM pg_catalog.pg_stat_activity WHERE backend_type = 'client backend' \
             UNION ALL SELECT 'sessions_idle_in_transaction', count(*) FILTER (WHERE state LIKE 'idle in transaction%')::text FROM pg_catalog.pg_stat_activity WHERE backend_type = 'client backend' \
             UNION ALL SELECT 'longest_query_seconds', COALESCE(round(max(EXTRACT(EPOCH FROM (clock_timestamp() - query_start))) FILTER (WHERE state = 'active')::numeric, 3), 0)::text FROM pg_catalog.pg_stat_activity WHERE backend_type = 'client backend' \
             UNION ALL SELECT 'commits_total', COALESCE(sum(xact_commit), 0)::text FROM pg_catalog.pg_stat_database \
             UNION ALL SELECT 'rollbacks_total', COALESCE(sum(xact_rollback), 0)::text FROM pg_catalog.pg_stat_database \
             UNION ALL SELECT 'rows_returned_total', COALESCE(sum(tup_returned), 0)::text FROM pg_catalog.pg_stat_database \
             UNION ALL SELECT 'rows_fetched_total', COALESCE(sum(tup_fetched), 0)::text FROM pg_catalog.pg_stat_database \
             UNION ALL SELECT 'rows_inserted_total', COALESCE(sum(tup_inserted), 0)::text FROM pg_catalog.pg_stat_database \
             UNION ALL SELECT 'rows_updated_total', COALESCE(sum(tup_updated), 0)::text FROM pg_catalog.pg_stat_database \
             UNION ALL SELECT 'rows_deleted_total', COALESCE(sum(tup_deleted), 0)::text FROM pg_catalog.pg_stat_database \
             UNION ALL SELECT 'deadlocks_total', COALESCE(sum(deadlocks), 0)::text FROM pg_catalog.pg_stat_database \
             UNION ALL SELECT 'cache_hit_percent', COALESCE(round(100.0 * sum(blks_hit) / NULLIF(sum(blks_hit) + sum(blks_read), 0), 2), 0)::text FROM pg_catalog.pg_stat_database \
             UNION ALL SELECT 'database_size_bytes', pg_database_size(current_database())::text \
             UNION ALL SELECT 'locks_waiting', count(*)::text FROM pg_catalog.pg_locks WHERE NOT granted",
            &[],
        ),
        ConnectionKind::MySql | ConnectionKind::MariaDb => (
            "SHOW GLOBAL STATUS WHERE Variable_name IN ('Uptime', 'Threads_connected', 'Threads_running', 'Connections', 'Aborted_connects', 'Questions', 'Slow_queries', \
             'Com_commit', 'Com_rollback', 'Innodb_buffer_pool_read_requests', 'Innodb_buffer_pool_reads', 'Innodb_row_lock_waits', 'Bytes_received', 'Bytes_sent', 'Innodb_deadlocks')",
            &[
                ("Uptime", "uptime_seconds"),
                ("Threads_connected", "sessions_connected"),
                ("Threads_running", "sessions_running"),
                ("Connections", "connections_total"),
                ("Aborted_connects", "aborted_connects_total"),
                ("Questions", "queries_total"),
                ("Slow_queries", "slow_queries_total"),
                ("Com_commit", "commits_total"),
                ("Com_rollback", "rollbacks_total"),
                ("Innodb_buffer_pool_read_requests", "buffer_pool_read_requests_total"),
                ("Innodb_buffer_pool_reads", "buffer_pool_disk_reads_total"),
                ("Innodb_row_lock_waits", "row_lock_waits_total"),
                ("Bytes_received", "received_bytes_total"),
                ("Bytes_sent", "sent_bytes_total"),
                ("Innodb_deadlocks", "deadlocks_total"),
            ],
        ),
        ConnectionKind::ClickHouse => (
            "SELECT concat('m.', metric) AS name, toString(value) AS value FROM system.metrics WHERE metric IN ('Query', 'TCPConnection', 'HTTPConnection', 'MemoryTracking', 'BackgroundMergesAndMutationsPoolTask') \
             UNION ALL SELECT concat('e.', event) AS name, toString(value) AS value FROM system.events WHERE event IN ('Query', 'SelectedRows', 'InsertedRows', 'FailedQuery', 'SelectedBytes')",
            &[
                ("m.Query", "queries_running"),
                ("m.TCPConnection", "tcp_connections"),
                ("m.HTTPConnection", "http_connections"),
                ("m.MemoryTracking", "memory_bytes"),
                ("m.BackgroundMergesAndMutationsPoolTask", "background_tasks"),
                ("e.Query", "queries_total"),
                ("e.SelectedRows", "rows_read_total"),
                ("e.InsertedRows", "rows_inserted_total"),
                ("e.FailedQuery", "failed_queries_total"),
                ("e.SelectedBytes", "read_bytes_total"),
            ],
        ),
        ConnectionKind::Mssql => (
            "SELECT RTRIM(counter_name), CAST(cntr_value AS varchar(40)) FROM sys.dm_os_performance_counters \
             WHERE counter_name IN ('User Connections', 'Batch Requests/sec', 'Transactions/sec', 'Page life expectancy', 'Lock Waits/sec', 'Number of Deadlocks/sec', 'Total Server Memory (KB)', 'SQL Compilations/sec') \
             AND (instance_name = '' OR RTRIM(instance_name) = '_Total') \
             UNION ALL SELECT 'sessions_' + LOWER(status), CAST(COUNT(*) AS varchar(10)) FROM sys.dm_exec_sessions WHERE is_user_process = 1 AND session_id <> @@SPID GROUP BY LOWER(status) \
             UNION ALL SELECT 'requests_blocked', CAST(COUNT(*) AS varchar(10)) FROM sys.dm_exec_requests WHERE blocking_session_id > 0",
            &[
                ("User Connections", "user_connections"),
                ("Batch Requests/sec", "batch_requests_total"),
                ("Transactions/sec", "transactions_total"),
                ("Page life expectancy", "page_life_expectancy_seconds"),
                ("Lock Waits/sec", "lock_waits_total"),
                ("Number of Deadlocks/sec", "deadlocks_total"),
                ("Total Server Memory (KB)", "server_memory_kb"),
                ("SQL Compilations/sec", "compilations_total"),
                ("requests_blocked", "requests_blocked"),
            ],
        ),
        ConnectionKind::Oracle => (
            "SELECT name, TO_CHAR(value) FROM v$sysstat WHERE name IN ('user commits', 'user rollbacks', 'physical reads', 'physical writes', 'redo size', 'parse count (total)', 'execute count', 'session logical reads') \
             UNION ALL SELECT 'sess_' || LOWER(status), TO_CHAR(COUNT(*)) FROM v$session WHERE type = 'USER' AND sid <> SYS_CONTEXT('USERENV', 'SID') GROUP BY status \
             UNION ALL SELECT 'sess_blocked', TO_CHAR(COUNT(*)) FROM v$session WHERE type = 'USER' AND blocking_session IS NOT NULL",
            &[
                ("user commits", "commits_total"),
                ("user rollbacks", "rollbacks_total"),
                ("physical reads", "physical_reads_total"),
                ("physical writes", "physical_writes_total"),
                ("redo size", "redo_bytes_total"),
                ("parse count (total)", "parses_total"),
                ("execute count", "statements_total"),
                ("session logical reads", "logical_reads_total"),
                ("sess_active", "sessions_active"),
                ("sess_inactive", "sessions_inactive"),
                ("sess_blocked", "sessions_blocked"),
            ],
        ),
        // The app's dashboard statement (`MON_GET_DATABASE` and `MON_GET_TRANSACTION_LOG`, all members; the counters
        // are totals since the database was activated), one row, turned into (name, value) rows. It needs EXECUTE on
        // the monitoring functions and one of DATAACCESS, DBADM, SQLADM or WLMADM. `log_available` is NULL when the
        // log is infinite: that number is then left out.
        ConnectionKind::Db2 => (
            "SELECT u.n, VARCHAR(u.v) FROM (SELECT d.conns, d.executing, d.commits, d.rollbacks, d.rows_read, d.rows_returned, d.rows_inserted, d.rows_updated, d.rows_deleted, \
             d.lock_waits, d.deadlocks, d.lock_timeouts, d.sort_overflows, d.logical_reads, d.physical_reads, l.log_used, l.log_available \
             FROM (SELECT SUM(APPLS_CUR_CONS) AS conns, SUM(APPLS_IN_DB2) AS executing, SUM(TOTAL_APP_COMMITS) AS commits, SUM(TOTAL_APP_ROLLBACKS) AS rollbacks, \
             SUM(ROWS_READ) AS rows_read, SUM(ROWS_RETURNED) AS rows_returned, SUM(ROWS_INSERTED) AS rows_inserted, SUM(ROWS_UPDATED) AS rows_updated, \
             SUM(ROWS_DELETED) AS rows_deleted, SUM(LOCK_WAITS) AS lock_waits, SUM(DEADLOCKS) AS deadlocks, SUM(LOCK_TIMEOUTS) AS lock_timeouts, \
             SUM(SORT_OVERFLOWS) AS sort_overflows, SUM(POOL_DATA_L_READS + POOL_INDEX_L_READS) AS logical_reads, \
             SUM(POOL_DATA_P_READS + POOL_INDEX_P_READS) AS physical_reads FROM TABLE(MON_GET_DATABASE(-2))) d, \
             (SELECT SUM(TOTAL_LOG_USED) AS log_used, SUM(CASE WHEN TOTAL_LOG_AVAILABLE >= 0 THEN TOTAL_LOG_AVAILABLE END) AS log_available \
             FROM TABLE(MON_GET_TRANSACTION_LOG(-2))) l) t, \
             LATERAL (VALUES ('sessions_connected', CAST(t.conns AS DECIMAL(31, 0))), ('sessions_running', CAST(t.executing AS DECIMAL(31, 0))), \
             ('commits_total', CAST(t.commits AS DECIMAL(31, 0))), ('rollbacks_total', CAST(t.rollbacks AS DECIMAL(31, 0))), \
             ('rows_read_total', CAST(t.rows_read AS DECIMAL(31, 0))), ('rows_returned_total', CAST(t.rows_returned AS DECIMAL(31, 0))), \
             ('rows_inserted_total', CAST(t.rows_inserted AS DECIMAL(31, 0))), ('rows_updated_total', CAST(t.rows_updated AS DECIMAL(31, 0))), \
             ('rows_deleted_total', CAST(t.rows_deleted AS DECIMAL(31, 0))), ('lock_waits_total', CAST(t.lock_waits AS DECIMAL(31, 0))), \
             ('deadlocks_total', CAST(t.deadlocks AS DECIMAL(31, 0))), ('lock_timeouts_total', CAST(t.lock_timeouts AS DECIMAL(31, 0))), \
             ('sort_overflows_total', CAST(t.sort_overflows AS DECIMAL(31, 0))), \
             ('buffer_pool_logical_reads_total', CAST(t.logical_reads AS DECIMAL(31, 0))), \
             ('buffer_pool_physical_reads_total', CAST(t.physical_reads AS DECIMAL(31, 0))), \
             ('buffer_pool_hit_percent', CAST(ROUND(100.0 * (t.logical_reads - t.physical_reads) / NULLIF(t.logical_reads, 0), 2) AS DECIMAL(31, 2))), \
             ('log_used_bytes', CAST(t.log_used AS DECIMAL(31, 0))), ('log_available_bytes', CAST(t.log_available AS DECIMAL(31, 0)))) AS u(n, v)",
            &[],
        ),
        // The monitoring tables the app's dashboard reads (`MON$DATABASE`, `MON$ATTACHMENTS`, `MON$STATEMENTS`, `MON$TRANSACTIONS`,
        // `MON$IO_STATS`, `MON$RECORD_STATS`, `MON$MEMORY_USAGE`), as (name, value) rows. The counters are totals of the database since its first
        // attachment opened it (group 0 of the statistics); `transactions_total` is the number the next transaction gets, so it counts the
        // transactions started. The sessions are those of clients other than this one. Firebird 3 and later.
        ConnectionKind::Firebird => (
            "SELECT 'sessions_active', CAST(COUNT(*) AS VARCHAR(40)) FROM MON$ATTACHMENTS x WHERE x.MON$SYSTEM_FLAG = 0 AND x.MON$ATTACHMENT_ID <> CURRENT_CONNECTION \
             AND EXISTS (SELECT 1 FROM MON$STATEMENTS s WHERE s.MON$ATTACHMENT_ID = x.MON$ATTACHMENT_ID AND s.MON$STATE = 1) \
             UNION ALL SELECT 'sessions_idle', CAST(COUNT(*) AS VARCHAR(40)) FROM MON$ATTACHMENTS x WHERE x.MON$SYSTEM_FLAG = 0 AND x.MON$ATTACHMENT_ID <> CURRENT_CONNECTION \
             AND NOT EXISTS (SELECT 1 FROM MON$STATEMENTS s WHERE s.MON$ATTACHMENT_ID = x.MON$ATTACHMENT_ID AND s.MON$STATE = 1) \
             AND NOT EXISTS (SELECT 1 FROM MON$TRANSACTIONS t WHERE t.MON$ATTACHMENT_ID = x.MON$ATTACHMENT_ID) \
             UNION ALL SELECT 'sessions_idle_in_transaction', CAST(COUNT(*) AS VARCHAR(40)) FROM MON$ATTACHMENTS x WHERE x.MON$SYSTEM_FLAG = 0 AND x.MON$ATTACHMENT_ID <> CURRENT_CONNECTION \
             AND NOT EXISTS (SELECT 1 FROM MON$STATEMENTS s WHERE s.MON$ATTACHMENT_ID = x.MON$ATTACHMENT_ID AND s.MON$STATE = 1) \
             AND EXISTS (SELECT 1 FROM MON$TRANSACTIONS t WHERE t.MON$ATTACHMENT_ID = x.MON$ATTACHMENT_ID) \
             UNION ALL SELECT 'longest_query_seconds', CAST(COALESCE(MAX(DATEDIFF(SECOND, MON$TIMESTAMP, CURRENT_TIMESTAMP)), 0) AS VARCHAR(40)) FROM MON$STATEMENTS \
             WHERE MON$STATE = 1 AND MON$ATTACHMENT_ID <> CURRENT_CONNECTION \
             UNION ALL SELECT 'transactions_total', CAST(MON$NEXT_TRANSACTION AS VARCHAR(40)) FROM MON$DATABASE \
             UNION ALL SELECT 'oldest_active_transaction_gap', CAST(MON$NEXT_TRANSACTION - MON$OLDEST_ACTIVE AS VARCHAR(40)) FROM MON$DATABASE \
             UNION ALL SELECT 'database_size_bytes', CAST(CAST(MON$PAGES AS BIGINT) * MON$PAGE_SIZE AS VARCHAR(40)) FROM MON$DATABASE \
             UNION ALL SELECT 'page_reads_total', CAST(COALESCE(SUM(MON$PAGE_READS), 0) AS VARCHAR(40)) FROM MON$IO_STATS WHERE MON$STAT_GROUP = 0 \
             UNION ALL SELECT 'page_writes_total', CAST(COALESCE(SUM(MON$PAGE_WRITES), 0) AS VARCHAR(40)) FROM MON$IO_STATS WHERE MON$STAT_GROUP = 0 \
             UNION ALL SELECT 'page_fetches_total', CAST(COALESCE(SUM(MON$PAGE_FETCHES), 0) AS VARCHAR(40)) FROM MON$IO_STATS WHERE MON$STAT_GROUP = 0 \
             UNION ALL SELECT 'cache_hit_percent', CAST(COALESCE(ROUND(100.0 * (SUM(MON$PAGE_FETCHES) - SUM(MON$PAGE_READS)) / NULLIF(SUM(MON$PAGE_FETCHES), 0), 2), 0) AS VARCHAR(40)) \
             FROM MON$IO_STATS WHERE MON$STAT_GROUP = 0 \
             UNION ALL SELECT 'rows_read_sequential_total', CAST(COALESCE(SUM(MON$RECORD_SEQ_READS), 0) AS VARCHAR(40)) FROM MON$RECORD_STATS WHERE MON$STAT_GROUP = 0 \
             UNION ALL SELECT 'rows_read_indexed_total', CAST(COALESCE(SUM(MON$RECORD_IDX_READS), 0) AS VARCHAR(40)) FROM MON$RECORD_STATS WHERE MON$STAT_GROUP = 0 \
             UNION ALL SELECT 'rows_inserted_total', CAST(COALESCE(SUM(MON$RECORD_INSERTS), 0) AS VARCHAR(40)) FROM MON$RECORD_STATS WHERE MON$STAT_GROUP = 0 \
             UNION ALL SELECT 'rows_updated_total', CAST(COALESCE(SUM(MON$RECORD_UPDATES), 0) AS VARCHAR(40)) FROM MON$RECORD_STATS WHERE MON$STAT_GROUP = 0 \
             UNION ALL SELECT 'rows_deleted_total', CAST(COALESCE(SUM(MON$RECORD_DELETES), 0) AS VARCHAR(40)) FROM MON$RECORD_STATS WHERE MON$STAT_GROUP = 0 \
             UNION ALL SELECT 'memory_bytes', CAST(COALESCE(SUM(MON$MEMORY_USED), 0) AS VARCHAR(40)) FROM MON$MEMORY_USAGE WHERE MON$STAT_GROUP = 0 \
             UNION ALL SELECT 'memory_peak_bytes', CAST(COALESCE(SUM(MON$MAX_MEMORY_USED), 0) AS VARCHAR(40)) FROM MON$MEMORY_USAGE WHERE MON$STAT_GROUP = 0",
            &[],
        ),
        // `system.runtime`: the queries of the cluster by state (a Trino session lives in the client, so queries are what runs) and
        // its workers. `queries_total` counts those the coordinator still remembers (its history is bounded).
        ConnectionKind::Trino => (
            "SELECT 'queries_running', CAST(count(*) AS varchar) FROM system.runtime.queries WHERE state IN ('PLANNING', 'STARTING', 'RUNNING', 'FINISHING') \
             UNION ALL SELECT 'queries_queued', CAST(count(*) AS varchar) FROM system.runtime.queries WHERE state IN ('QUEUED', 'WAITING_FOR_RESOURCES', 'DISPATCHING') \
             UNION ALL SELECT 'queries_failed_total', CAST(count(*) AS varchar) FROM system.runtime.queries WHERE state = 'FAILED' \
             UNION ALL SELECT 'queries_total', CAST(count(*) AS varchar) FROM system.runtime.queries \
             UNION ALL SELECT 'longest_query_seconds', CAST(COALESCE(max(date_diff('second', created, now())), 0) AS varchar) FROM system.runtime.queries \
             WHERE state IN ('PLANNING', 'STARTING', 'RUNNING', 'FINISHING') \
             UNION ALL SELECT 'nodes_active', CAST(count(*) AS varchar) FROM system.runtime.nodes WHERE state = 'active' \
             UNION ALL SELECT 'nodes_inactive', CAST(count(*) AS varchar) FROM system.runtime.nodes WHERE state <> 'active'",
            &[],
        ),
        _ => return None,
    })
}

/// The `(name, value)` rows of [`sql`], with the PostgreSQL ones (which already carry our names) and
/// the mapped others. SQL Server's `Total Server Memory (KB)` is turned into bytes.
pub(crate) fn from_rows(kind: ConnectionKind, map: &[(&str, &str)], rows: &[Vec<String>]) -> Vec<StatItem> {
    rows.iter()
        .filter(|row| row.len() >= 2)
        .filter_map(|row| {
            let source = row[0].trim();
            let value = row[1].trim().parse::<f64>().ok().filter(|value| value.is_finite())?;
            let name = if map.is_empty() { source } else { map.iter().find(|(from, _)| *from == source)?.1 };
            Some(match (kind, name) {
                (ConnectionKind::Mssql, "server_memory_kb") => item("server_memory_bytes", value * 1024.0),
                _ => item(name, value),
            })
        })
        .collect()
}

/// The numbers of a Redis `INFO` text that say how the server is doing.
pub(crate) fn redis_items(text: &str) -> Vec<StatItem> {
    const KEYS: [(&str, &str); 12] = [
        ("connected_clients", "clients_connected"),
        ("blocked_clients", "clients_blocked"),
        ("used_memory", "memory_bytes"),
        ("total_commands_processed", "commands_total"),
        ("total_connections_received", "connections_total"),
        ("keyspace_hits", "keyspace_hits_total"),
        ("keyspace_misses", "keyspace_misses_total"),
        ("evicted_keys", "evicted_keys_total"),
        ("expired_keys", "expired_keys_total"),
        ("instantaneous_ops_per_sec", "ops_per_second_count"),
        ("uptime_in_seconds", "uptime_seconds"),
        ("rejected_connections", "rejected_connections_total"),
    ];
    let mut out: Vec<StatItem> = text
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            let name = KEYS.iter().find(|(from, _)| *from == key.trim())?.1;
            Some(item(name, value.trim().parse::<f64>().ok().filter(|v| v.is_finite())?))
        })
        .collect();
    // `db0:keys=3,expires=0` lines: the keys of all databases.
    let keys: f64 = text
        .lines()
        .filter(|line| line.starts_with("db") && line.contains(":keys="))
        .filter_map(|line| line.split("keys=").nth(1)?.split(',').next()?.trim().parse::<f64>().ok())
        .sum();
    out.push(item("keys", keys));
    out
}

/// The numbers of the `INFO` of several servers as the cluster's: each is added up, but the uptime, which is the shortest of them.
pub(crate) fn redis_items_summed<'a>(texts: impl IntoIterator<Item = &'a str>) -> Vec<StatItem> {
    let mut total: Vec<StatItem> = Vec::new();
    for text in texts {
        for item in redis_items(text) {
            match total.iter_mut().find(|known| known.name == item.name) {
                Some(known) if item.name == "uptime_seconds" => known.value = known.value.min(item.value),
                Some(known) => known.value += item.value,
                None => total.push(item),
            }
        }
    }
    total
}

fn ejson_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::Object(object) if object.len() == 1 => {
            let (key, inner) = object.iter().next()?;
            matches!(key.as_str(), "$numberInt" | "$numberLong" | "$numberDouble").then(|| inner.as_str()?.parse().ok()).flatten()
        }
        _ => None,
    }
}

/// The counters of a `serverStatus` reply. `ok: 0` is an error with the server's words; a section
/// the server leaves out is a missing number, never an error.
pub(crate) fn mongo_items(reply: &Value) -> Result<Vec<StatItem>, AgentError> {
    if ejson_number(&reply["ok"]).is_some_and(|ok| ok == 0.0) {
        return Err(AgentError::Unsupported(format!(
            "the server refused serverStatus: {}",
            reply["errmsg"].as_str().unwrap_or("no reason given (it may need the clusterMonitor role)")
        )));
    }
    const FIELDS: [(&str, &[&str], f64); 14] = [
        ("connections_current", &["connections", "current"], 1.0),
        ("connections_available", &["connections", "available"], 1.0),
        ("connections_total", &["connections", "totalCreated"], 1.0),
        ("inserts_total", &["opcounters", "insert"], 1.0),
        ("queries_total", &["opcounters", "query"], 1.0),
        ("updates_total", &["opcounters", "update"], 1.0),
        ("deletes_total", &["opcounters", "delete"], 1.0),
        ("commands_total", &["opcounters", "command"], 1.0),
        ("resident_memory_bytes", &["mem", "resident"], 1_048_576.0),
        ("virtual_memory_bytes", &["mem", "virtual"], 1_048_576.0),
        ("received_bytes_total", &["network", "bytesIn"], 1.0),
        ("sent_bytes_total", &["network", "bytesOut"], 1.0),
        ("queued_operations", &["globalLock", "currentQueue", "total"], 1.0),
        ("uptime_seconds", &["uptime"], 1.0),
    ];
    Ok(FIELDS
        .iter()
        .filter_map(|(name, path, factor)| {
            let value = path.iter().try_fold(reply, |at, key| at.get(*key))?;
            Some(item(name, ejson_number(value)? * factor))
        })
        .collect())
}

// ---- replication ----------------------------------------------------------------------------------------------------------------
//
// What the app's Server Dashboard shows in its Replication section, as the same kind of numbers (`replication_*`), read-only: how many
// replicas a server has, whether it is one, the worst lag, and what a broken replication looks like (stopped threads, members that are
// down). Per engine the read can fail (no privilege, an older server, no replication at all): that is a note, never a failed call.

/// The statement that answers `(name, value)` rows of the replication numbers, for the engines whose numbers a `SELECT` gives. The names
/// are ours already. PostgreSQL needs version 10 (the lag columns).
pub(crate) fn replication_sql(kind: ConnectionKind) -> Option<&'static str> {
    Some(match kind {
        ConnectionKind::PostgreSql => {
            "SELECT 'replication_is_standby', CASE WHEN pg_catalog.pg_is_in_recovery() THEN '1' ELSE '0' END \
             UNION ALL SELECT 'replication_standbys_connected', count(*)::text FROM pg_catalog.pg_stat_replication \
             UNION ALL SELECT 'replication_lag_seconds', COALESCE(round(max(EXTRACT(EPOCH FROM COALESCE(replay_lag, flush_lag, write_lag)))::numeric, 3), 0)::text FROM pg_catalog.pg_stat_replication \
             UNION ALL SELECT 'replication_replay_delay_seconds', round((CASE WHEN pg_catalog.pg_last_wal_receive_lsn() = pg_catalog.pg_last_wal_replay_lsn() THEN 0 ELSE EXTRACT(EPOCH FROM now() - pg_catalog.pg_last_xact_replay_timestamp()) END)::numeric, 3)::text WHERE pg_catalog.pg_is_in_recovery() \
             UNION ALL SELECT 'replication_slots_retained_bytes', COALESCE(max(pg_catalog.pg_wal_lsn_diff(CASE WHEN pg_catalog.pg_is_in_recovery() THEN pg_catalog.pg_last_wal_replay_lsn() ELSE pg_catalog.pg_current_wal_lsn() END, restart_lsn)), 0)::bigint::text FROM pg_catalog.pg_replication_slots"
        }
        ConnectionKind::ClickHouse => {
            "SELECT 'replication_tables', toString(count()) FROM system.replicas \
             UNION ALL SELECT 'replication_lag_seconds', toString(max(absolute_delay)) FROM system.replicas \
             UNION ALL SELECT 'replication_readonly_tables', toString(countIf(is_readonly OR is_session_expired)) FROM system.replicas \
             UNION ALL SELECT 'replication_queue_size', toString(sum(queue_size)) FROM system.replicas"
        }
        ConnectionKind::Mssql => {
            "SELECT 'replication_databases', CAST(COUNT(*) AS varchar(20)) FROM sys.dm_hadr_database_replica_states \
             UNION ALL SELECT 'replication_databases_unhealthy', CAST(COUNT(*) AS varchar(20)) FROM sys.dm_hadr_database_replica_states WHERE synchronization_health_desc <> 'HEALTHY' \
             UNION ALL SELECT 'replication_send_queue_bytes', CAST(COALESCE(SUM(CAST(log_send_queue_size AS bigint)), 0) * 1024 AS varchar(40)) FROM sys.dm_hadr_database_replica_states \
             UNION ALL SELECT 'replication_redo_queue_bytes', CAST(COALESCE(SUM(CAST(redo_queue_size AS bigint)), 0) * 1024 AS varchar(40)) FROM sys.dm_hadr_database_replica_states"
        }
        // The two lags of a Data Guard standby (`+dd hh:mm:ss`), in seconds; a database that is not one has no rows.
        ConnectionKind::Oracle => {
            "SELECT 'replication_apply_lag_seconds', TO_CHAR(EXTRACT(DAY FROM TO_DSINTERVAL(value)) * 86400 + EXTRACT(HOUR FROM TO_DSINTERVAL(value)) * 3600 \
             + EXTRACT(MINUTE FROM TO_DSINTERVAL(value)) * 60 + EXTRACT(SECOND FROM TO_DSINTERVAL(value))) FROM v$dataguard_stats WHERE name = 'apply lag' AND value IS NOT NULL \
             UNION ALL SELECT 'replication_transport_lag_seconds', TO_CHAR(EXTRACT(DAY FROM TO_DSINTERVAL(value)) * 86400 + EXTRACT(HOUR FROM TO_DSINTERVAL(value)) * 3600 \
             + EXTRACT(MINUTE FROM TO_DSINTERVAL(value)) * 60 + EXTRACT(SECOND FROM TO_DSINTERVAL(value))) FROM v$dataguard_stats WHERE name = 'transport lag' AND value IS NOT NULL"
        }
        _ => return None,
    })
}

/// MySQL and MariaDB: the statement of the replica side (the one a server of today speaks, and the one of before the rename), and the
/// one that lists the replicas connected to a source.
pub(crate) fn replica_status_sql(kind: ConnectionKind) -> [&'static str; 2] {
    if kind == ConnectionKind::MariaDb { ["SHOW ALL REPLICAS STATUS", "SHOW ALL SLAVES STATUS"] } else { ["SHOW REPLICA STATUS", "SHOW SLAVE STATUS"] }
}

pub(crate) fn replica_hosts_sql(kind: ConnectionKind) -> [&'static str; 2] {
    if kind == ConnectionKind::MariaDb { ["SHOW SLAVE HOSTS", "SHOW SLAVE HOSTS"] } else { ["SHOW REPLICAS", "SHOW SLAVE HOSTS"] }
}

fn count_item(name: &str, value: usize) -> StatItem {
    item(name, value as f64)
}

/// The replication numbers of `SHOW REPLICA STATUS` (a row per channel, columns by name; the names of before the rename read too) and
/// of the list of connected replicas.
pub(crate) fn mysql_replication_items(status: &crate::result::QueryResult, hosts: Option<&crate::result::QueryResult>) -> Vec<StatItem> {
    let column = |names: &[&str]| names.iter().find_map(|wanted| status.columns.iter().position(|column| column.name.eq_ignore_ascii_case(wanted)));
    let (io, sql, behind) = (column(&["Replica_IO_Running", "Slave_IO_Running"]), column(&["Replica_SQL_Running", "Slave_SQL_Running"]), column(&["Seconds_Behind_Source", "Seconds_Behind_Master"]));
    let running = |row: &Vec<String>, at: Option<usize>| at.and_then(|at| row.get(at)).is_some_and(|value| value.eq_ignore_ascii_case("yes"));
    let stopped = status.rows.iter().filter(|row| !running(row, io) || !running(row, sql)).count();
    let lag = behind.and_then(|at| status.rows.iter().filter_map(|row| row.get(at)?.trim().parse::<f64>().ok()).filter(|value| value.is_finite()).reduce(f64::max));
    let mut items = vec![count_item("replication_channels", status.rows.len()), count_item("replication_threads_stopped", stopped)];
    items.extend(lag.map(|lag| item("replication_lag_seconds", lag)));
    if let Some(hosts) = hosts {
        items.push(count_item("replication_replicas_connected", hosts.rows.len()));
    }
    items
}

/// The replication numbers of a Redis `INFO` text, for one server: `role`, the replicas a master has (and the worst of their `lag`),
/// the link of a replica. A text with no role says nothing.
pub(crate) fn redis_replication_items(text: &str) -> Vec<StatItem> {
    let lines: Vec<(&str, &str)> = text.lines().filter_map(|line| line.trim_end().split_once(':')).collect();
    let get = |key: &str| lines.iter().find(|(name, _)| *name == key).map(|(_, value)| value.trim());
    let number = |key: &str| get(key).and_then(|value| value.parse::<f64>().ok()).filter(|value| value.is_finite());
    let Some(role) = get("role") else { return Vec::new() };
    let replica = role != "master";
    let mut items = vec![item("replication_is_replica", f64::from(u8::from(replica)))];
    if replica {
        items.push(item("replication_link_up", f64::from(u8::from(get("master_link_status") == Some("up")))));
        items.extend(number("master_last_io_seconds_ago").map(|ago| item("replication_last_io_seconds", ago)));
    }
    items.extend(number("connected_slaves").map(|count| item("replication_replicas_connected", count)));
    let lag = lines
        .iter()
        .filter(|(name, _)| name.strip_prefix("slave").or_else(|| name.strip_prefix("replica")).is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit())))
        .filter_map(|(_, value)| value.split(',').find_map(|part| part.trim().strip_prefix("lag=")?.parse::<f64>().ok()))
        .reduce(f64::max);
    items.extend(lag.map(|lag| item("replication_lag_seconds", lag)));
    items
}

/// Milliseconds of a date of Extended JSON (canonical `{"$date": {"$numberLong": "…"}}` or a plain number).
fn ejson_date_ms(value: &Value) -> Option<f64> {
    ejson_number(&value["$date"])
}

/// The replication numbers of a `replSetGetStatus` reply: the members, those that are down, whether there is a primary, and the worst lag of
/// a member behind the primary. A server that is no replica set (code 76) or refuses is the note.
pub(crate) fn mongo_replication_items(reply: &Value) -> Result<Vec<StatItem>, String> {
    if ejson_number(&reply["ok"]).is_none_or(|ok| ok == 0.0) {
        let code = ejson_number(&reply["code"]).unwrap_or(0.0) as i64;
        return Err(match code {
            76 => "not a replica set: this server runs on its own".to_owned(),
            13 => "needs the clusterMonitor role".to_owned(),
            _ => reply["errmsg"].as_str().unwrap_or("replSetGetStatus did not answer").to_owned(),
        });
    }
    let members: &[Value] = reply["members"].as_array().map_or(&[], Vec::as_slice);
    let primary = members.iter().find(|member| member["stateStr"].as_str() == Some("PRIMARY"));
    let applied = |member: &Value| ejson_date_ms(&member["lastAppliedWallTime"]).or_else(|| ejson_date_ms(&member["optimeDate"]));
    let lag = primary.and_then(applied).and_then(|primary| {
        members
            .iter()
            .filter(|member| !matches!(member["stateStr"].as_str(), Some("PRIMARY" | "ARBITER")))
            .filter_map(|member| Some(((primary - applied(member)?) / 1000.0).max(0.0)))
            .reduce(f64::max)
    });
    let mut items = vec![
        count_item("replication_members", members.len()),
        count_item("replication_members_down", members.iter().filter(|member| ejson_number(&member["health"]) != Some(1.0)).count()),
        item("replication_has_primary", f64::from(u8::from(primary.is_some()))),
        item("replication_is_replica", f64::from(u8::from(ejson_number(&reply["myState"]) == Some(2.0)))),
    ];
    items.extend(lag.map(|lag| item("replication_lag_seconds", lag)));
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units_follow_the_names_and_every_server_engine_has_a_statement() {
        assert_eq!(unit_of("commits_total"), "counter");
        assert_eq!(unit_of("memory_bytes"), "bytes");
        assert_eq!(unit_of("uptime_seconds"), "seconds");
        assert_eq!(unit_of("cache_hit_percent"), "percent");
        assert_eq!(unit_of("sessions_active"), "count");
        for kind in ConnectionKind::ALL {
            let has = sql(kind).is_some();
            let other = matches!(kind, ConnectionKind::MongoDb | ConnectionKind::Redis) || not_available(kind).is_some();
            assert!(has ^ other, "{kind:?}");
        }
    }

    #[test]
    fn rows_are_mapped_and_unknown_names_dropped() {
        let (_, map) = sql(ConnectionKind::MySql).unwrap();
        let rows = vec![
            vec!["Threads_connected".to_owned(), "12".to_owned()],
            vec!["Questions".to_owned(), "9000".to_owned()],
            vec!["Surprise".to_owned(), "1".to_owned()],
            vec!["Uptime".to_owned(), "not a number".to_owned()],
        ];
        let items = from_rows(ConnectionKind::MySql, map, &rows);
        assert_eq!(items, vec![item("sessions_connected", 12.0), item("queries_total", 9000.0)]);
        let (_, map) = sql(ConnectionKind::Mssql).unwrap();
        let rows = vec![vec!["Total Server Memory (KB)".to_owned(), "2048".to_owned()]];
        assert_eq!(from_rows(ConnectionKind::Mssql, map, &rows), vec![item("server_memory_bytes", 2_097_152.0)]);
        let rows = vec![vec!["sessions_active".to_owned(), "3".to_owned()]];
        assert_eq!(from_rows(ConnectionKind::PostgreSql, &[], &rows), vec![item("sessions_active", 3.0)]);
    }

    #[test]
    fn redis_info_and_mongo_server_status_become_numbers() {
        let info = "# Clients\r\nconnected_clients:4\r\nused_memory:1048576\r\ntotal_commands_processed:77\r\nrole:master\r\n# Keyspace\r\ndb0:keys=3,expires=0,avg_ttl=0\r\ndb1:keys=2,expires=1,avg_ttl=0\r\n";
        let items = redis_items(info);
        let get = |name: &str| items.iter().find(|i| i.name == name).map(|i| i.value);
        assert_eq!((get("clients_connected"), get("memory_bytes"), get("commands_total"), get("keys")), (Some(4.0), Some(1_048_576.0), Some(77.0), Some(5.0)));
        let reply = serde_json::json!({"ok": {"$numberDouble": "1.0"}, "uptime": {"$numberDouble": "100.0"},
            "connections": {"current": {"$numberInt": "7"}, "available": 800}, "mem": {"resident": 512}, "opcounters": {"insert": {"$numberLong": "10"}}});
        let items = mongo_items(&reply).unwrap();
        let get = |name: &str| items.iter().find(|i| i.name == name).map(|i| (i.value, i.unit.clone()));
        assert_eq!(get("connections_current"), Some((7.0, "count".into())));
        assert_eq!(get("resident_memory_bytes"), Some((512.0 * 1_048_576.0, "bytes".into())));
        assert_eq!(get("inserts_total"), Some((10.0, "counter".into())));
        assert_eq!(get("deletes_total"), None);
        let denied = serde_json::json!({"ok": 0, "errmsg": "not authorized"});
        assert!(mongo_items(&denied).unwrap_err().to_string().contains("not authorized"));
    }

    fn named_result(names: &[&str], rows: &[&[&str]]) -> crate::result::QueryResult {
        crate::result::QueryResult {
            columns: names.iter().map(|name| crate::result::ResultColumn { name: (*name).into(), data_type: "text".into() }).collect(),
            rows: rows.iter().map(|row| row.iter().map(|cell| (*cell).to_owned()).collect()).collect(),
            row_count: rows.len(),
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

    fn named(items: &[StatItem], name: &str) -> Option<f64> {
        items.iter().find(|item| item.name == name).map(|item| item.value)
    }

    #[test]
    fn replication_numbers_of_mysql_and_mariadb_read_by_column_name() {
        let status = named_result(&["Replica_IO_Running", "Replica_SQL_Running", "Seconds_Behind_Source"], &[&["Yes", "Yes", "4"], &["No", "Yes", ""], &["Yes", "Connecting", "9"]]);
        let hosts = named_result(&["Server_Id", "Host"], &[&["2", "r1"]]);
        let items = mysql_replication_items(&status, Some(&hosts));
        assert_eq!((named(&items, "replication_channels"), named(&items, "replication_threads_stopped"), named(&items, "replication_lag_seconds"), named(&items, "replication_replicas_connected")), (Some(3.0), Some(2.0), Some(9.0), Some(1.0)));
        assert_eq!(items.iter().find(|item| item.name == "replication_lag_seconds").unwrap().unit, "seconds");
        // MariaDB's names, a source with no channel and no replica.
        let old = named_result(&["Slave_IO_Running", "Slave_SQL_Running", "Seconds_Behind_Master"], &[&["Yes", "Yes", "0"]]);
        assert_eq!(named(&mysql_replication_items(&old, None), "replication_threads_stopped"), Some(0.0));
        let none = mysql_replication_items(&named_result(&["Replica_IO_Running"], &[]), Some(&named_result(&["Server_Id"], &[])));
        assert_eq!((named(&none, "replication_channels"), named(&none, "replication_lag_seconds"), named(&none, "replication_replicas_connected")), (Some(0.0), None, Some(0.0)));
        assert_eq!(replica_status_sql(ConnectionKind::MariaDb)[0], "SHOW ALL REPLICAS STATUS");
        assert_eq!(replica_hosts_sql(ConnectionKind::MySql), ["SHOW REPLICAS", "SHOW SLAVE HOSTS"]);
    }

    #[test]
    fn replication_numbers_of_redis_and_mongodb() {
        let master = redis_replication_items("role:master\r\nconnected_slaves:2\r\nslave0:ip=a,port=1,state=online,offset=5,lag=1\r\nslave1:ip=b,port=1,state=online,offset=5,lag=7,type=replica\r\n");
        assert_eq!((named(&master, "replication_is_replica"), named(&master, "replication_replicas_connected"), named(&master, "replication_lag_seconds")), (Some(0.0), Some(2.0), Some(7.0)));
        let replica = redis_replication_items("role:slave\r\nmaster_link_status:down\r\nmaster_last_io_seconds_ago:31\r\nconnected_slaves:0\r\n");
        assert_eq!((named(&replica, "replication_is_replica"), named(&replica, "replication_link_up"), named(&replica, "replication_last_io_seconds")), (Some(1.0), Some(0.0), Some(31.0)));
        assert!(redis_replication_items("connected_clients:4\r\n").is_empty());
        let date = |ms: i64| serde_json::json!({"$date": {"$numberLong": ms.to_string()}});
        let member = |state: &str, health: i32, ms: i64| serde_json::json!({"stateStr": state, "health": {"$numberInt": health.to_string()}, "lastAppliedWallTime": date(ms), "optimeDate": date(ms / 1000 * 1000)});
        let reply = serde_json::json!({"ok": {"$numberDouble": "1.0"}, "myState": {"$numberInt": "1"}, "members": [member("PRIMARY", 1, 100_000), member("SECONDARY", 1, 99_000), member("(not reachable/healthy)", 0, 40_000), member("ARBITER", 1, 0)]});
        let items = mongo_replication_items(&reply).unwrap();
        assert_eq!((named(&items, "replication_members"), named(&items, "replication_members_down"), named(&items, "replication_has_primary"), named(&items, "replication_lag_seconds")), (Some(4.0), Some(1.0), Some(1.0), Some(60.0)));
        let standalone = serde_json::json!({"ok": 0, "errmsg": "not running with --replSet", "code": 76});
        assert!(mongo_replication_items(&standalone).unwrap_err().contains("not a replica set"));
        assert!(mongo_replication_items(&serde_json::json!({"ok": 0, "code": 13})).unwrap_err().contains("clusterMonitor"));
    }

    #[test]
    fn the_replication_statements_only_read_and_name_their_numbers() {
        for kind in [ConnectionKind::PostgreSql, ConnectionKind::ClickHouse, ConnectionKind::Mssql, ConnectionKind::Oracle] {
            let sql = replication_sql(kind).unwrap();
            assert!(sql.starts_with("SELECT") && sql.contains("replication_"), "{kind:?}");
            assert!(!sql.to_ascii_uppercase().contains("INSERT") && !sql.to_ascii_uppercase().contains("ALTER"));
        }
        assert!(replication_sql(ConnectionKind::MySql).is_none() && replication_sql(ConnectionKind::Db2).is_none());
        assert_eq!(unit_of("replication_lag_seconds"), "seconds");
        assert_eq!(unit_of("replication_slots_retained_bytes"), "bytes");
        assert_eq!(unit_of("replication_members_down"), "count");
    }
}
