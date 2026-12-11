//! The Replication section of the Server Dashboard: what a server says of its replication, read with every sample, read-only.
//!
//! * MongoDB: `replSetGetStatus` (each member: state, health, uptime, optime, lag behind the primary, sync source, heartbeat) and the
//!   oplog (`find` on `local.oplog.rs` for its first and last entry, `collStats` for its size), read every [`OPLOG_EVERY`] seconds;
//!   a standalone server is "not a replica set", a mongos says replication is per shard;
//! * PostgreSQL: `pg_stat_replication` and `pg_replication_slots` (a primary), `pg_stat_wal_receiver` and the replay delay (a standby);
//! * MySQL and MariaDB: `SHOW REPLICA STATUS` / `SHOW SLAVE STATUS` (`SHOW ALL REPLICAS STATUS` on MariaDB: every connection), `SHOW
//!   REPLICAS` / `SHOW SLAVE HOSTS` (a source), and `performance_schema.replication_group_members` (Group Replication);
//! * Redis and Valkey: the Replication part of the `INFO` the dashboard reads anyway;
//! * SQL Server: Always On (`sys.dm_hadr_database_replica_states`); Oracle: Data Guard (`v$dataguard_stats`); ClickHouse:
//!   `system.replicas`.
//!
//! Not here: Db2 (HADR), Firebird (replication of 4.0 and later) and openGauss (its own views and columns) have no section: tablex
//! reads none of them, and an empty card would only say so. SQLite and DuckDB have no dashboard at all (no server).
//!
//! **Nothing here changes a server**: every statement is a `SHOW` or a `SELECT`, every MongoDB command one of the read-only list of the
//! driver. A failed read (no privilege, an older server, a feature that is not there) is a note in the section, never a failed sample.
//! The worst lag of the server is a series of the sample (`repl_lag`): the dashboard keeps its history like a chart's and draws it.

use std::borrow::Cow;

use serde_json::{json, Value};

use super::super::*;
use super::engine::{ejson_number, Family};
use super::series::{eval_chart, format_value, ChartDef, ChartHistory, Expr, Raw, SeriesDef, Unit};
use super::session::DashSession;
use crate::sql_account::catalog::{ReadError, TextRows};

/// The key of the worst lag (seconds) in a sample's readings, and the chart that keeps its history.
pub(in crate::app) const LAG_KEY: &str = "repl_lag";
pub(super) const LAG_CHART: ChartDef = ChartDef { id: LAG_KEY, unit: Unit::Seconds, series: &[SeriesDef { label: "", expr: Expr::Gauge(LAG_KEY) }] };

/// The line of an added-up `INFO` of a cluster (see `engine::add_up_redis_info`): how many masters it adds up.
pub(super) const CLUSTER_MASTERS: &str = "tablex_cluster_masters";

/// A lag from here on is a warning, and from here on critical (seconds).
pub(in crate::app) const LAG_WARN: f64 = 10.0;
pub(in crate::app) const LAG_CRIT: f64 = 60.0;
/// WAL a replication slot holds back from here on is a warning, and from here on critical (bytes).
pub(in crate::app) const SLOT_WARN_BYTES: f64 = 1024.0 * 1024.0 * 1024.0;
pub(in crate::app) const SLOT_CRIT_BYTES: f64 = 10.0 * 1024.0 * 1024.0 * 1024.0;
/// The oplog's window is read at most this often (seconds): two `find`s and a `collStats`, and it moves slowly.
const OPLOG_EVERY: f64 = 10.0;
/// The most rows a table of the section shows.
const MAX_ROWS: usize = 50;

// ---- the model ---------------------------------------------------------------------------------------------------------------

/// How worrying a value is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub(in crate::app) enum Level {
    #[default]
    Normal,
    Warn,
    Crit,
}

pub(in crate::app) fn lag_level(seconds: f64) -> Level {
    if seconds >= LAG_CRIT {
        Level::Crit
    } else if seconds >= LAG_WARN {
        Level::Warn
    } else {
        Level::Normal
    }
}

pub(in crate::app) fn retained_level(bytes: f64) -> Level {
    if bytes >= SLOT_CRIT_BYTES {
        Level::Crit
    } else if bytes >= SLOT_WARN_BYTES {
        Level::Warn
    } else {
        Level::Normal
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(in crate::app) struct Cell {
    pub(in crate::app) text: String,
    pub(in crate::app) level: Level,
}

impl Cell {
    fn plain(text: impl Into<String>) -> Self {
        Self { text: text.into(), level: Level::Normal }
    }

    fn at(text: impl Into<String>, level: Level) -> Self {
        Self { text: text.into(), level }
    }

    /// A value the server did not give.
    fn none() -> Self {
        Self::plain("\u{2014}")
    }

    fn opt(text: Option<&str>) -> Self {
        text.map_or_else(Self::none, Self::plain)
    }

    fn lag(seconds: Option<f64>) -> Self {
        seconds.map_or_else(Self::none, |seconds| Self::at(lag_text(seconds), lag_level(seconds)))
    }

    fn bytes(bytes: Option<f64>) -> Self {
        bytes.map_or_else(Self::none, |bytes| Self::plain(format_value(Unit::Bytes, bytes)))
    }
}

/// A lag as text: a few milliseconds are not "0 s".
pub(in crate::app) fn lag_text(seconds: f64) -> String {
    if seconds < 1.0 { format_value(Unit::Millis, seconds * 1000.0) } else { format_value(Unit::Seconds, seconds) }
}

#[derive(Debug, Clone, PartialEq)]
pub(in crate::app) struct Table {
    pub(in crate::app) title: String,
    pub(in crate::app) head: Vec<String>,
    pub(in crate::app) rows: Vec<Vec<Cell>>,
}

impl Table {
    fn new(title: Cow<'static, str>, head: &[Cow<'static, str>]) -> Self {
        Self { title: title.into_owned(), head: head.iter().map(|text| text.to_string()).collect(), rows: Vec::new() }
    }

    fn row(&mut self, cells: Vec<Cell>) {
        if self.rows.len() < MAX_ROWS {
            self.rows.push(cells);
        }
    }
}

/// What a server with replication says.
#[derive(Debug, Clone, PartialEq, Default)]
pub(in crate::app) struct Status {
    /// One line: the role and where it replicates from or to.
    pub(in crate::app) summary: String,
    /// The worst lag behind the source, in seconds, when the server tells one.
    pub(in crate::app) lag: Option<f64>,
    /// The worst level of the lag and of every cell.
    pub(in crate::app) level: Level,
    pub(in crate::app) notes: Vec<String>,
    pub(in crate::app) tables: Vec<Table>,
}

impl Status {
    fn finish(mut self) -> Self {
        let lag = self.lag.map_or(Level::Normal, lag_level);
        let cells = self.tables.iter().flat_map(|table| table.rows.iter().flatten()).map(|cell| cell.level).max().unwrap_or_default();
        self.level = self.level.max(lag).max(cells);
        self
    }
}

/// The Replication section of one reading.
#[derive(Debug, Clone, PartialEq, Default)]
pub(in crate::app) enum Replication {
    /// No section: the server has no replication tablex reads (see the module's notes).
    #[default]
    Hidden,
    /// The section is a line: the server does not replicate, or the read failed and says why.
    Note(String),
    Status(Status),
}

impl Replication {
    /// The worst lag of the reading, in seconds.
    pub(in crate::app) fn lag(&self) -> Option<f64> {
        match self {
            Self::Status(status) => status.lag,
            _ => None,
        }
    }

    fn note(text: Cow<'_, str>) -> Self {
        Self::Note(text.into_owned())
    }
}

/// What the section has learned about its server, kept with the session (a new session learns it again).
#[derive(Debug, Default)]
pub(in crate::app) struct ReplProbe {
    /// MySQL / MariaDB: which one it is, and which statements it speaks.
    mysql: Option<MyFlavor>,
    mongo: MongoKind,
    /// MongoDB: when the session began (the clock of `oplog`).
    started: Option<std::time::Instant>,
    /// MongoDB: when the oplog was read (seconds since `started`), and what it said.
    oplog: Option<(f64, Option<Oplog>)>,
    /// SQL Server: whether `sys.dm_hadr_database_replica_states` has `secondary_lag_seconds` (SQL Server 2016 and later).
    mssql_lag_column: Option<bool>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum MongoKind {
    #[default]
    Unknown,
    ReplicaSet,
    Standalone,
    Mongos,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MyFlavor {
    mariadb: bool,
    /// Speaks `SHOW REPLICA STATUS` (MySQL 8.0.22, MariaDB 10.5.1) and not only `SHOW SLAVE STATUS`.
    new_names: bool,
}

// ---- reading -----------------------------------------------------------------------------------------------------------------

/// Reads the replication of the server a sample was just read from.
pub(super) fn read(family: Family, session: &mut dyn DashSession, probe: &mut ReplProbe, redis_info: Option<&str>) -> Replication {
    match family {
        Family::Postgres => postgres(session),
        Family::Mysql => mysql(session, probe),
        Family::Clickhouse => clickhouse(session),
        Family::Redis => redis_info.map_or(Replication::Hidden, redis),
        Family::Mongo => {
            // The oplog is kept for ten seconds of real time (the dashboard's clock is its samples': asking it would move it).
            let now = probe.started.get_or_insert_with(std::time::Instant::now).elapsed().as_secs_f64();
            mongo(session, probe, now)
        }
        Family::SqlServer => sql_server(session, probe),
        Family::Oracle => oracle(session),
        Family::OpenGauss | Family::Db2 | Family::Firebird => Replication::Hidden,
    }
}

/// A failed read as the section's line: the account is the reason (`denied`, told in its own words) or the server's words.
fn failed(error: &ReadError, denied: Cow<'static, str>) -> Replication {
    match error {
        ReadError::Denied(_) => Replication::note(denied),
        other => Replication::note(t!("replication.read_failed", error = other.to_string().lines().next().unwrap_or_default())),
    }
}

/// A cell of a row as text: `None` for NULL and for an empty text.
fn text(row: &[Option<String>], at: usize) -> Option<&str> {
    row.get(at)?.as_deref().map(str::trim).filter(|text| !text.is_empty())
}

fn num(row: &[Option<String>], at: usize) -> Option<f64> {
    text(row, at)?.parse::<f64>().ok().filter(|value| value.is_finite())
}

/// The cell of `wanted` (the first name the row has, whatever its case) of a row whose columns are `names`.
fn field<'a>(names: &[String], row: &'a [Option<String>], wanted: &[&str]) -> Option<&'a str> {
    let at = wanted.iter().find_map(|wanted| names.iter().position(|name| name.eq_ignore_ascii_case(wanted)))?;
    text(row, at)
}

fn max_opt(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

fn host_port(host: Option<&str>, port: Option<&str>) -> Option<String> {
    match (host, port) {
        (Some(host), Some(port)) => Some(format!("{host}:{port}")),
        (Some(host), None) => Some(host.to_owned()),
        _ => None,
    }
}

fn shorten(text: &str, most: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= most { flat } else { format!("{}\u{2026}", flat.chars().take(most).collect::<String>()) }
}

// ---- PostgreSQL --------------------------------------------------------------------------------------------------------------

const PG_STATE_SQL: &str = "/* tablex dashboard */ SELECT current_setting('server_version_num'), pg_is_in_recovery()::text";

/// A standby: what it has received and replayed, how long ago the last replayed transaction was (0 when it has replayed everything it
/// received: a quiet primary would otherwise make a standby look late), and its WAL receiver.
const PG_STANDBY_SQL: &str = "/* tablex dashboard */ SELECT COALESCE(pg_last_wal_receive_lsn()::text, ''), COALESCE(pg_last_wal_replay_lsn()::text, ''), \
COALESCE((CASE WHEN pg_last_wal_receive_lsn() = pg_last_wal_replay_lsn() THEN 0 ELSE EXTRACT(EPOCH FROM now() - pg_last_xact_replay_timestamp()) END)::text, ''), \
COALESCE(pg_wal_lsn_diff(pg_last_wal_receive_lsn(), pg_last_wal_replay_lsn())::text, ''), \
COALESCE(r.status, ''), COALESCE(r.sender_host, ''), COALESCE(r.sender_port::text, ''), COALESCE(r.slot_name, ''), \
COALESCE(EXTRACT(EPOCH FROM now() - r.last_msg_receipt_time)::text, '') \
FROM (SELECT 1) one LEFT JOIN pg_stat_wal_receiver r ON true";

/// The standbys that are connected (a primary's, and a standby's own cascading ones). The lag columns exist since PostgreSQL 10; the
/// bytes behind are against what the server has written (a primary) or replayed (a standby).
const PG_SENDERS_SQL: &str = "/* tablex dashboard */ SELECT COALESCE(client_addr::text, ''), COALESCE(application_name, ''), COALESCE(state, ''), COALESCE(sync_state, ''), \
COALESCE(sent_lsn::text, ''), COALESCE(write_lsn::text, ''), COALESCE(flush_lsn::text, ''), COALESCE(replay_lsn::text, ''), \
COALESCE(EXTRACT(EPOCH FROM write_lag)::text, ''), COALESCE(EXTRACT(EPOCH FROM flush_lag)::text, ''), COALESCE(EXTRACT(EPOCH FROM replay_lag)::text, ''), \
COALESCE(pg_wal_lsn_diff(CASE WHEN pg_is_in_recovery() THEN pg_last_wal_replay_lsn() ELSE pg_current_wal_lsn() END, replay_lsn)::text, '') \
FROM pg_stat_replication ORDER BY application_name, pid";

/// The slots and the WAL each holds back. `wal_status` exists since PostgreSQL 13.
fn pg_slots_sql(version: u32) -> String {
    let status = if version >= 130_000 { "COALESCE(wal_status, '')" } else { "''" };
    format!(
        "/* tablex dashboard */ SELECT slot_name::text, slot_type, COALESCE(database::text, ''), active::text, {status}, \
COALESCE(pg_wal_lsn_diff(CASE WHEN pg_is_in_recovery() THEN pg_last_wal_replay_lsn() ELSE pg_current_wal_lsn() END, restart_lsn)::text, '') \
FROM pg_replication_slots ORDER BY slot_name"
    )
}

fn postgres(session: &mut dyn DashSession) -> Replication {
    let state = match session.rows(PG_STATE_SQL) {
        Ok(rows) => rows,
        Err(error) => return failed(&error, t!("replication.pg_denied")),
    };
    let Some(row) = state.first() else { return Replication::Hidden };
    let version = num(row, 0).unwrap_or(0.0) as u32;
    if version < 100_000 {
        return Replication::note(t!("replication.pg_too_old"));
    }
    let standby = text(row, 1) == Some("true");
    let mut notes = Vec::new();
    let mut read = |sql: &str, what: &str| match session.rows(sql) {
        Ok(rows) => rows,
        Err(error) => {
            notes.push(t!("replication.pg_view_failed", what = what, error = error.to_string().lines().next().unwrap_or_default()).into_owned());
            Vec::new()
        }
    };
    let receiver = if standby { read(PG_STANDBY_SQL, "pg_stat_wal_receiver") } else { Vec::new() };
    let senders = read(PG_SENDERS_SQL, "pg_stat_replication");
    let slots = read(&pg_slots_sql(version), "pg_replication_slots");
    parse_postgres(standby, &receiver, &senders, &slots, notes)
}

/// The rows of the PostgreSQL statements as the section. A server that is neither a standby nor has standbys or slots does not replicate.
fn parse_postgres(standby: bool, receiver: &TextRows, senders: &TextRows, slots: &TextRows, mut notes: Vec<String>) -> Replication {
    let mut status = Status::default();
    let mut lags: Vec<f64> = Vec::new();
    if standby {
        let row = receiver.first().map(Vec::as_slice).unwrap_or_default();
        let source = host_port(text(row, 5), text(row, 6));
        let delay = num(row, 2);
        status.summary = match &source {
            Some(source) => t!("replication.pg_standby_of", source = source, state = text(row, 4).unwrap_or("?")).into_owned(),
            None => t!("replication.pg_standby").into_owned(),
        };
        if text(row, 4).is_none() && text(row, 0).is_some() {
            // The WAL receiver is not running (a standby that restores from an archive) or this account may not see it.
            notes.push(t!("replication.pg_no_receiver").into_owned());
        }
        lags.extend(delay);
        let mut table = Table::new(
            t!("replication.receiver"),
            &[t!("replication.col_source"), t!("replication.col_state"), t!("replication.col_slot"), t!("replication.col_last_message"), t!("replication.col_received"), t!("replication.col_replayed"), t!("replication.col_backlog"), t!("replication.col_replay_delay")],
        );
        table.row(vec![
            Cell::opt(source.as_deref()),
            Cell::at(text(row, 4).unwrap_or("\u{2014}"), if text(row, 4).is_some_and(|state| state != "streaming") { Level::Warn } else { Level::Normal }),
            Cell::opt(text(row, 7)),
            num(row, 8).map_or_else(Cell::none, |ago| Cell::plain(format_value(Unit::Seconds, ago))),
            Cell::opt(text(row, 0)),
            Cell::opt(text(row, 1)),
            Cell::bytes(num(row, 3)),
            Cell::lag(delay),
        ]);
        status.tables.push(table);
    } else {
        status.summary = t!("replication.pg_primary", count = senders.len()).into_owned();
    }
    if !senders.is_empty() {
        let mut table = Table::new(
            t!("replication.standbys"),
            &[
                t!("replication.col_client"),
                t!("replication.col_application"),
                t!("replication.col_state"),
                t!("replication.col_sync"),
                t!("replication.col_sent"),
                t!("replication.col_write"),
                t!("replication.col_flush"),
                t!("replication.col_replay"),
                t!("replication.col_write_lag"),
                t!("replication.col_flush_lag"),
                t!("replication.col_replay_lag"),
                t!("replication.col_behind"),
            ],
        );
        let mut limited = false;
        for row in senders {
            // An account without `pg_monitor` sees the rows, with nothing in them.
            limited |= text(row, 2).is_none();
            let state = text(row, 2);
            let [write, flush, replay] = [8, 9, 10].map(|at| num(row, at));
            lags.extend(replay.or(flush).or(write));
            table.row(vec![
                Cell::opt(text(row, 0)),
                Cell::opt(text(row, 1)),
                Cell::at(state.unwrap_or("\u{2014}"), if state.is_some_and(|state| state != "streaming") { Level::Warn } else { Level::Normal }),
                Cell::opt(text(row, 3)),
                Cell::opt(text(row, 4)),
                Cell::opt(text(row, 5)),
                Cell::opt(text(row, 6)),
                Cell::opt(text(row, 7)),
                Cell::lag(write),
                Cell::lag(flush),
                Cell::lag(replay),
                Cell::bytes(num(row, 11)),
            ]);
        }
        if limited {
            notes.push(t!("replication.pg_limited").into_owned());
        }
        status.tables.push(table);
    }
    if !slots.is_empty() {
        let mut table = Table::new(
            t!("replication.slots"),
            &[t!("replication.col_slot"), t!("replication.col_type"), t!("replication.col_database"), t!("replication.col_active"), t!("replication.col_wal_status"), t!("replication.col_retained")],
        );
        for row in slots {
            let retained = num(row, 5);
            let active = text(row, 3) == Some("true");
            let wal_status = text(row, 4);
            let level = retained.map_or(Level::Normal, retained_level).max(match wal_status {
                Some("lost") => Level::Crit,
                Some("unreserved") => Level::Warn,
                _ => Level::Normal,
            });
            table.row(vec![
                Cell::opt(text(row, 0)),
                Cell::opt(text(row, 1)),
                Cell::opt(text(row, 2)),
                Cell::at(if active { t!("replication.answer_yes") } else { t!("replication.answer_no") }, if active { Level::Normal } else { Level::Warn }),
                Cell::at(wal_status.unwrap_or("\u{2014}"), level),
                Cell::at(retained.map_or_else(|| "\u{2014}".to_owned(), |bytes| format_value(Unit::Bytes, bytes)), level),
            ]);
        }
        status.tables.push(table);
    }
    if !standby && senders.is_empty() && slots.is_empty() {
        return if notes.is_empty() { Replication::note(t!("replication.pg_none")) } else { Replication::Note(notes.join(" ")) };
    }
    status.lag = lags.into_iter().reduce(f64::max);
    status.notes = notes;
    Replication::Status(status.finish())
}

// ---- MySQL, MariaDB ----------------------------------------------------------------------------------------------------------

/// The server's version text, to tell MariaDB from MySQL and to pick the statements' words.
const MYSQL_VERSION_SQL: &str = "SELECT VERSION()";
const MYSQL_GROUP_SQL: &str = "SELECT MEMBER_HOST, MEMBER_PORT, MEMBER_STATE, MEMBER_ROLE, MEMBER_VERSION FROM performance_schema.replication_group_members ORDER BY MEMBER_HOST, MEMBER_PORT";

/// MySQL `8.4.13`, MariaDB `11.4.14-MariaDB-ubu2404-log`.
fn mysql_flavor(version: &str) -> MyFlavor {
    let mariadb = version.to_ascii_lowercase().contains("mariadb");
    let mut parts = version.split(|c: char| !c.is_ascii_digit()).filter(|part| !part.is_empty()).map(|part| part.parse::<u32>().unwrap_or(0));
    let (major, minor, patch) = (parts.next().unwrap_or(0), parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    let new_names = if mariadb { (major, minor, patch) >= (10, 5, 1) } else { (major, minor, patch) >= (8, 0, 22) };
    MyFlavor { mariadb, new_names }
}

fn mysql(session: &mut dyn DashSession, probe: &mut ReplProbe) -> Replication {
    let flavor = match probe.mysql {
        Some(flavor) => flavor,
        None => {
            let rows = match session.rows(MYSQL_VERSION_SQL) {
                Ok(rows) => rows,
                Err(error) => return failed(&error, t!("replication.mysql_denied")),
            };
            let flavor = mysql_flavor(rows.first().and_then(|row| text(row, 0)).unwrap_or_default());
            probe.mysql = Some(flavor);
            flavor
        }
    };
    let (replica_sql, hosts_sql, gtid_sql) = match (flavor.mariadb, flavor.new_names) {
        (true, true) => ("SHOW ALL REPLICAS STATUS", "SHOW SLAVE HOSTS", Some("SELECT @@global.gtid_current_pos")),
        (true, false) => ("SHOW ALL SLAVES STATUS", "SHOW SLAVE HOSTS", Some("SELECT @@global.gtid_current_pos")),
        (false, true) => ("SHOW REPLICA STATUS", "SHOW REPLICAS", Some("SELECT @@global.gtid_executed")),
        (false, false) => ("SHOW SLAVE STATUS", "SHOW SLAVE HOSTS", None),
    };
    let channels = match session.named_rows(replica_sql) {
        Ok(rows) => rows,
        Err(error) => return failed(&error, t!("replication.mysql_denied")),
    };
    let hosts = session.named_rows(hosts_sql).unwrap_or_default();
    let gtid = gtid_sql.and_then(|sql| session.rows(sql).ok()).and_then(|rows| rows.first().and_then(|row| text(row, 0).map(str::to_owned)));
    let group = if flavor.mariadb { Vec::new() } else { session.rows(MYSQL_GROUP_SQL).unwrap_or_default() };
    parse_mysql(flavor.mariadb, &channels, &hosts, gtid.as_deref(), &group)
}

fn parse_mysql(mariadb: bool, channels: &(Vec<String>, TextRows), hosts: &(Vec<String>, TextRows), gtid: Option<&str>, group: &TextRows) -> Replication {
    let mut status = Status::default();
    let mut lags: Vec<f64> = Vec::new();
    let mut summary = Vec::new();
    if !channels.1.is_empty() {
        let (names, rows) = channels;
        let mut table = Table::new(
            t!("replication.channels"),
            &[t!("replication.col_channel"), t!("replication.col_source"), t!("replication.col_io"), t!("replication.col_sql"), t!("replication.col_behind_seconds"), t!("replication.col_state"), t!("replication.col_gtid"), t!("replication.col_error")],
        );
        for row in rows {
            let get = |wanted: &[&str]| field(names, row, wanted);
            let running = |wanted: &[&str]| match get(wanted) {
                Some(value) if value.eq_ignore_ascii_case("yes") => Cell::at(t!("replication.answer_yes"), Level::Normal),
                Some(value) if value.eq_ignore_ascii_case("connecting") => Cell::at(value, Level::Warn),
                Some(value) => Cell::at(value, Level::Crit),
                None => Cell::none(),
            };
            let behind = get(&["Seconds_Behind_Source", "Seconds_Behind_Master"]).and_then(|value| value.parse::<f64>().ok());
            lags.extend(behind);
            let error = get(&["Last_IO_Error"]).or_else(|| get(&["Last_SQL_Error"])).or_else(|| get(&["Last_Error"]));
            let code = get(&["Last_IO_Errno"]).filter(|code| *code != "0").or_else(|| get(&["Last_SQL_Errno"]).filter(|code| *code != "0"));
            let positions = if mariadb { get(&["Gtid_IO_Pos"]) } else { get(&["Executed_Gtid_Set"]) };
            table.row(vec![
                Cell::opt(get(&["Connection_name", "Channel_Name"])),
                Cell::opt(host_port(get(&["Source_Host", "Master_Host"]), get(&["Source_Port", "Master_Port"])).as_deref()),
                running(&["Replica_IO_Running", "Slave_IO_Running"]),
                running(&["Replica_SQL_Running", "Slave_SQL_Running"]),
                Cell::lag(behind),
                Cell::opt(get(&["Replica_SQL_Running_State", "Slave_SQL_Running_State"]).map(|state| shorten(state, 60)).as_deref()),
                Cell::opt(positions.map(|positions| shorten(positions, 60)).as_deref()),
                match error {
                    Some(error) => Cell::at(format!("{}{}", code.map(|code| format!("{code}: ")).unwrap_or_default(), shorten(error, 120)), Level::Crit),
                    None => Cell::none(),
                },
            ]);
        }
        summary.push(t!("replication.mysql_replica", count = rows.len()).into_owned());
        status.tables.push(table);
    }
    if !hosts.1.is_empty() {
        let (names, rows) = hosts;
        let mut table = Table::new(
            t!("replication.replicas"),
            &[t!("replication.col_server_id"), t!("replication.col_host"), t!("replication.col_port"), t!("replication.col_uuid")],
        );
        for row in rows {
            let get = |wanted: &[&str]| field(names, row, wanted);
            table.row(vec![Cell::opt(get(&["Server_Id"])), Cell::opt(get(&["Host"])), Cell::opt(get(&["Port"])), Cell::opt(get(&["Replica_UUID", "Slave_UUID"]))]);
        }
        summary.push(t!("replication.mysql_source", count = rows.len()).into_owned());
        status.tables.push(table);
    }
    if !group.is_empty() {
        let mut table = Table::new(t!("replication.group"), &[t!("replication.col_host"), t!("replication.col_port"), t!("replication.col_state"), t!("replication.col_role"), t!("replication.col_version")]);
        for row in group {
            let state = text(row, 2);
            let level = match state {
                Some("ONLINE") => Level::Normal,
                Some("RECOVERING") => Level::Warn,
                _ => Level::Crit,
            };
            table.row(vec![Cell::opt(text(row, 0)), Cell::opt(text(row, 1)), Cell::at(state.unwrap_or("\u{2014}"), level), Cell::opt(text(row, 3)), Cell::opt(text(row, 4))]);
        }
        summary.push(t!("replication.mysql_group", count = group.len()).into_owned());
        status.tables.push(table);
    }
    if status.tables.is_empty() {
        return Replication::note(t!("replication.mysql_none"));
    }
    status.summary = summary.join("; ");
    if let Some(gtid) = gtid {
        status.notes.push(t!("replication.gtid_position", gtid = shorten(gtid, 160)).into_owned());
    }
    status.lag = lags.into_iter().reduce(f64::max);
    Replication::Status(status.finish())
}

// ---- Redis, Valkey -----------------------------------------------------------------------------------------------------------

/// The `INFO` text as `(name, value)` lines.
fn info_lines(info: &str) -> Vec<(&str, &str)> {
    info.lines().filter_map(|line| line.trim_end().split_once(':')).collect()
}

fn redis(info: &str) -> Replication {
    let lines = info_lines(info);
    let get = |key: &str| lines.iter().find(|(name, _)| *name == key).map(|(_, value)| value.trim());
    let number = |key: &str| get(key).and_then(|value| value.parse::<f64>().ok());
    if let Some(masters) = number(CLUSTER_MASTERS) {
        return Replication::note(t!("replication.redis_cluster", count = masters as u64));
    }
    let Some(role) = get("role") else { return Replication::Hidden };
    let mut status = Status::default();
    if role == "master" {
        let master_offset = number("master_repl_offset");
        let mut table = Table::new(
            t!("replication.replicas"),
            &[t!("replication.col_address"), t!("replication.col_state"), t!("replication.col_offset"), t!("replication.col_behind"), t!("replication.col_lag")],
        );
        let mut lags = Vec::new();
        for (name, value) in &lines {
            let is_replica = name.strip_prefix("slave").or_else(|| name.strip_prefix("replica")).is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit()));
            if !is_replica {
                continue;
            }
            let field = |key: &str| value.split(',').find_map(|part| part.trim().strip_prefix(key)?.strip_prefix('='));
            let (state, offset, lag) = (field("state"), field("offset").and_then(|offset| offset.parse::<f64>().ok()), field("lag").and_then(|lag| lag.parse::<f64>().ok()));
            lags.extend(lag);
            table.row(vec![
                Cell::opt(host_port(field("ip"), field("port")).as_deref()),
                Cell::at(state.unwrap_or("\u{2014}"), if state == Some("online") { Level::Normal } else { Level::Warn }),
                offset.map_or_else(Cell::none, |offset| Cell::plain(format!("{offset:.0}"))),
                Cell::bytes(master_offset.zip(offset).map(|(master, offset)| (master - offset).max(0.0))),
                Cell::lag(lag),
            ]);
        }
        if table.rows.is_empty() {
            return Replication::note(t!("replication.redis_no_replicas"));
        }
        status.summary = t!("replication.redis_master", count = table.rows.len()).into_owned();
        status.lag = lags.into_iter().reduce(f64::max);
        status.tables.push(table);
    } else {
        let source = host_port(get("master_host"), get("master_port"));
        let link = get("master_link_status");
        let last_io = number("master_last_io_seconds_ago");
        let mut table = Table::new(
            t!("replication.master"),
            &[t!("replication.col_source"), t!("replication.col_link"), t!("replication.col_last_io"), t!("replication.col_offset"), t!("replication.col_down_for")],
        );
        let up = link == Some("up");
        let down_for = number("master_link_down_since_seconds");
        table.row(vec![
            Cell::opt(source.as_deref()),
            Cell::at(if up { t!("replication.link_up") } else { link.map_or_else(|| "\u{2014}".into(), |link| link.to_owned().into()) }, if up { Level::Normal } else { Level::Crit }),
            // A master pings its replicas every ten seconds: a quiet link is not a late one until it is much quieter.
            last_io.map_or_else(Cell::none, |ago| Cell::at(format_value(Unit::Seconds, ago), if ago >= LAG_CRIT { Level::Crit } else if ago >= 30.0 { Level::Warn } else { Level::Normal })),
            number("slave_repl_offset").or_else(|| number("replica_repl_offset")).map_or_else(Cell::none, |offset| Cell::plain(format!("{offset:.0}"))),
            down_for.map_or_else(Cell::none, |seconds| Cell::at(format_value(Unit::Seconds, seconds), Level::Crit)),
        ]);
        status.summary = t!("replication.redis_replica", source = source.as_deref().unwrap_or("?")).into_owned();
        if !up {
            status.level = Level::Crit;
        }
        if get("master_sync_in_progress") == Some("1") {
            status.notes.push(t!("replication.redis_syncing").into_owned());
        }
        status.tables.push(table);
    }
    Replication::Status(status.finish())
}

// ---- MongoDB -----------------------------------------------------------------------------------------------------------------

/// The oplog of the member that answers: the seconds it holds, its size and what it may grow to.
#[derive(Debug, Clone, PartialEq)]
struct Oplog {
    first: f64,
    last: f64,
    size: Option<f64>,
    max_size: Option<f64>,
}

/// Milliseconds of a date of canonical (`{"$date": {"$numberLong": "…"}}`) or relaxed (`{"$date": "2026-…"}`) Extended JSON.
fn ejson_date_ms(value: &Value) -> Option<f64> {
    match &value["$date"] {
        Value::String(text) => chrono::DateTime::parse_from_rfc3339(text).ok().map(|date| date.timestamp_millis() as f64),
        inner => ejson_number(inner),
    }
}

/// Seconds of a BSON timestamp (`{"$timestamp": {"t": …, "i": …}}`).
fn ejson_timestamp_secs(value: &Value) -> Option<f64> {
    ejson_number(&value["$timestamp"]["t"])
}

/// The first document of a `find`'s reply.
fn first_document(reply: &Value) -> Option<&Value> {
    reply["cursor"]["firstBatch"].get(0)
}

fn mongo(session: &mut dyn DashSession, probe: &mut ReplProbe, now: f64) -> Replication {
    match probe.mongo {
        MongoKind::Standalone => return Replication::note(t!("replication.mongo_standalone")),
        MongoKind::Mongos => return Replication::note(t!("replication.mongo_mongos")),
        MongoKind::Unknown | MongoKind::ReplicaSet => {}
    }
    let reply = match session.mongo_command("admin", json!({ "replSetGetStatus": 1 })) {
        Ok(reply) => reply,
        Err(error) => return failed(&error, t!("replication.mongo_denied")),
    };
    if ejson_number(&reply["ok"]).is_none_or(|ok| ok == 0.0) {
        let message = reply["errmsg"].as_str().unwrap_or_default();
        let code = ejson_number(&reply["code"]).unwrap_or(0.0) as i64;
        if code == 13 {
            return Replication::note(t!("replication.mongo_denied"));
        }
        // 76: "not running with --replSet"; the commands of a mongos are not these ("no such command").
        if code == 76 || message.contains("--replSet") || message.contains("replication") && message.contains("not enabled") {
            probe.mongo = MongoKind::Standalone;
            return Replication::note(t!("replication.mongo_standalone"));
        }
        if code == 59 || message.contains("no such command") || message.contains("not supported") {
            let is_mongos = session.mongo_command("admin", json!({ "hello": 1 })).is_ok_and(|hello| hello["msg"].as_str() == Some("isdbgrid"));
            if is_mongos {
                probe.mongo = MongoKind::Mongos;
                return Replication::note(t!("replication.mongo_mongos"));
            }
        }
        return Replication::note(t!("replication.read_failed", error = message.lines().next().unwrap_or("replSetGetStatus")));
    }
    probe.mongo = MongoKind::ReplicaSet;
    let oplog = match &probe.oplog {
        Some((at, oplog)) if now - at < OPLOG_EVERY => oplog.clone(),
        _ => {
            let oplog = read_oplog(session);
            probe.oplog = Some((now, oplog.clone()));
            oplog
        }
    };
    parse_mongo(&reply, oplog.as_ref())
}

/// The oplog's first and last entry, and its size. Whatever goes wrong (an arbiter has no oplog, no privilege on `local`) leaves it out.
fn read_oplog(session: &mut dyn DashSession) -> Option<Oplog> {
    let end = |session: &mut dyn DashSession, order: i32| {
        let reply = session.mongo_command("local", json!({ "find": "oplog.rs", "sort": { "$natural": order }, "limit": 1, "projection": { "ts": 1 } })).ok()?;
        ejson_timestamp_secs(&first_document(&reply)?["ts"])
    };
    let (first, last) = (end(session, 1)?, end(session, -1)?);
    let stats = session.mongo_command("local", json!({ "collStats": "oplog.rs" })).ok();
    Some(Oplog { first, last, size: stats.as_ref().and_then(|stats| ejson_number(&stats["size"])), max_size: stats.as_ref().and_then(|stats| ejson_number(&stats["maxSize"])) })
}

fn mongo_state_level(state: &str, health: Option<f64>) -> Level {
    if health == Some(0.0) {
        return Level::Crit;
    }
    match state {
        "PRIMARY" | "SECONDARY" | "ARBITER" => Level::Normal,
        "STARTUP" | "STARTUP2" | "RECOVERING" | "ROLLBACK" => Level::Warn,
        _ => Level::Crit,
    }
}

/// The time of a member's last applied write, in milliseconds: the wall clock of the write when the server gives it, else its optime.
fn member_time(member: &Value) -> Option<f64> {
    ejson_date_ms(&member["lastAppliedWallTime"]).or_else(|| ejson_date_ms(&member["optimeDate"]))
}

/// A `replSetGetStatus` reply (and the oplog of the member that answered) as the section.
fn parse_mongo(reply: &Value, oplog: Option<&Oplog>) -> Replication {
    let members: &[Value] = reply["members"].as_array().map_or(&[], Vec::as_slice);
    let primary = members.iter().find(|member| member["stateStr"].as_str() == Some("PRIMARY"));
    let primary_time = primary.and_then(member_time);
    let now = ejson_date_ms(&reply["date"]);
    let mut status = Status::default();
    let mut table = Table::new(
        t!("replication.members"),
        &[
            t!("replication.col_member"),
            t!("replication.col_state"),
            t!("replication.col_health"),
            t!("replication.col_uptime"),
            t!("replication.col_optime"),
            t!("replication.col_lag"),
            t!("replication.col_sync_source"),
            t!("replication.col_heartbeat"),
            t!("replication.col_message"),
        ],
    );
    let mut lags = Vec::new();
    for member in members {
        let state = member["stateStr"].as_str().unwrap_or("?");
        let health = ejson_number(&member["health"]);
        let level = mongo_state_level(state, health);
        let is_secondary = state != "PRIMARY" && state != "ARBITER";
        // Lag is behind the primary's last write; a member that is down is as late as its last write says.
        let lag = if is_secondary { primary_time.zip(member_time(member)).map(|(primary, own)| ((primary - own) / 1000.0).max(0.0)) } else { None };
        lags.extend(lag);
        let optime = ejson_date_ms(&member["optimeDate"]).and_then(|ms| chrono::DateTime::from_timestamp_millis(ms as i64)).map(|date| date.with_timezone(&chrono::Local).format("%H:%M:%S").to_string());
        let heartbeat = now.zip(ejson_date_ms(&member["lastHeartbeatRecv"])).map(|(now, at)| ((now - at) / 1000.0).max(0.0));
        let message = [member["lastHeartbeatMessage"].as_str(), member["infoMessage"].as_str()].into_iter().flatten().map(str::trim).find(|text| !text.is_empty());
        table.row(vec![
            Cell::at(format!("{}{}", member["name"].as_str().unwrap_or("?"), if member["self"].as_bool() == Some(true) { " *" } else { "" }), Level::Normal),
            Cell::at(state, level),
            Cell::at(if health == Some(1.0) { t!("replication.health_up") } else { t!("replication.health_down") }, if health == Some(1.0) { Level::Normal } else { Level::Crit }),
            ejson_number(&member["uptime"]).map_or_else(Cell::none, |uptime| Cell::plain(format_value(Unit::Seconds, uptime))),
            Cell::opt(optime.as_deref()),
            Cell::lag(lag),
            Cell::opt(member["syncSourceHost"].as_str().map(str::trim).filter(|host| !host.is_empty())),
            heartbeat.map_or_else(Cell::none, |ago| Cell::plain(format_value(Unit::Seconds, ago))),
            Cell::opt(message.map(|message| shorten(message, 120)).as_deref()),
        ]);
    }
    let set = reply["set"].as_str().unwrap_or("?");
    status.summary = match primary {
        Some(primary) => t!("replication.mongo_set", set = set, count = members.len(), primary = primary["name"].as_str().unwrap_or("?")).into_owned(),
        None => {
            status.level = Level::Crit;
            t!("replication.mongo_set_no_primary", set = set, count = members.len()).into_owned()
        }
    };
    status.lag = lags.into_iter().reduce(f64::max);
    status.tables.push(table);
    if let Some(oplog) = oplog {
        let mut table = Table::new(
            t!("replication.oplog"),
            &[t!("replication.col_window"), t!("replication.col_first_entry"), t!("replication.col_last_entry"), t!("replication.col_size"), t!("replication.col_max_size")],
        );
        let local = |seconds: f64| chrono::DateTime::from_timestamp(seconds as i64, 0).map(|date| date.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S").to_string());
        table.row(vec![
            Cell::plain(format_value(Unit::Seconds, (oplog.last - oplog.first).max(0.0))),
            Cell::opt(local(oplog.first).as_deref()),
            Cell::opt(local(oplog.last).as_deref()),
            Cell::bytes(oplog.size),
            Cell::bytes(oplog.max_size),
        ]);
        status.tables.push(table);
    }
    Replication::Status(status.finish())
}

// ---- SQL Server --------------------------------------------------------------------------------------------------------------

/// `1` when the instance has Always On availability groups enabled.
const MSSQL_HADR_SQL: &str = "/* tablex dashboard */ SELECT CAST(SERVERPROPERTY('IsHadrEnabled') AS varchar(10))";

fn mssql_replicas_sql(lag_column: bool) -> String {
    let lag = if lag_column { "CAST(drs.secondary_lag_seconds AS varchar(40))" } else { "CAST(NULL AS varchar(40))" };
    format!(
        "/* tablex dashboard */ SELECT ag.name, ar.replica_server_name, DB_NAME(drs.database_id), ars.role_desc, drs.synchronization_state_desc, drs.synchronization_health_desc, \
CAST(drs.log_send_queue_size AS varchar(40)), CAST(drs.redo_queue_size AS varchar(40)), {lag} \
FROM sys.dm_hadr_database_replica_states drs \
JOIN sys.availability_replicas ar ON ar.replica_id = drs.replica_id \
JOIN sys.availability_groups ag ON ag.group_id = drs.group_id \
LEFT JOIN sys.dm_hadr_availability_replica_states ars ON ars.replica_id = drs.replica_id \
ORDER BY ag.name, ar.replica_server_name, 3"
    )
}

fn sql_server(session: &mut dyn DashSession, probe: &mut ReplProbe) -> Replication {
    let denied = || t!("replication.mssql_denied");
    let is_denied = |error: &ReadError| matches!(error, ReadError::Denied(_)) || error.to_string().contains("VIEW SERVER");
    let hadr = match session.rows(MSSQL_HADR_SQL) {
        Ok(rows) => rows,
        Err(error) if is_denied(&error) => return Replication::note(denied()),
        Err(error) => return failed(&error, denied()),
    };
    if hadr.first().and_then(|row| text(row, 0)) != Some("1") {
        return Replication::note(t!("replication.mssql_not_configured"));
    }
    let with_lag = probe.mssql_lag_column.unwrap_or(true);
    let rows = match session.rows(&mssql_replicas_sql(with_lag)) {
        Ok(rows) => rows,
        // Before SQL Server 2016 the view has no `secondary_lag_seconds`: ask again without it, and remember.
        Err(error) if with_lag && error.to_string().contains("secondary_lag_seconds") => {
            probe.mssql_lag_column = Some(false);
            match session.rows(&mssql_replicas_sql(false)) {
                Ok(rows) => rows,
                Err(error) if is_denied(&error) => return Replication::note(denied()),
                Err(error) => return failed(&error, denied()),
            }
        }
        Err(error) if is_denied(&error) => return Replication::note(denied()),
        Err(error) => return failed(&error, denied()),
    };
    parse_mssql(&rows)
}

fn parse_mssql(rows: &TextRows) -> Replication {
    if rows.is_empty() {
        return Replication::note(t!("replication.mssql_no_databases"));
    }
    let mut table = Table::new(
        t!("replication.databases"),
        &[
            t!("replication.col_group"),
            t!("replication.col_replica"),
            t!("replication.col_database"),
            t!("replication.col_role"),
            t!("replication.col_state"),
            t!("replication.col_health"),
            t!("replication.col_send_queue"),
            t!("replication.col_redo_queue"),
            t!("replication.col_lag"),
        ],
    );
    let mut lags = Vec::new();
    let mut groups = Vec::new();
    for row in rows {
        let health = text(row, 5);
        let lag = num(row, 8);
        lags.extend(lag);
        if let Some(group) = text(row, 0) {
            if !groups.contains(&group) {
                groups.push(group);
            }
        }
        // The queues are in kilobytes.
        let queue = |at: usize| num(row, at).map_or_else(Cell::none, |kb| Cell::plain(format_value(Unit::Bytes, kb * 1024.0)));
        table.row(vec![
            Cell::opt(text(row, 0)),
            Cell::opt(text(row, 1)),
            Cell::opt(text(row, 2)),
            Cell::opt(text(row, 3)),
            Cell::opt(text(row, 4)),
            Cell::at(health.unwrap_or("\u{2014}"), match health {
                Some("HEALTHY") => Level::Normal,
                Some("PARTIALLY_HEALTHY") => Level::Warn,
                Some(_) => Level::Crit,
                None => Level::Normal,
            }),
            queue(6),
            queue(7),
            Cell::lag(lag),
        ]);
    }
    let status = Status { summary: t!("replication.mssql_groups", count = groups.len()).into_owned(), lag: lags.into_iter().reduce(f64::max), tables: vec![table], ..Status::default() };
    Replication::Status(status.finish())
}

// ---- Oracle ------------------------------------------------------------------------------------------------------------------

const ORACLE_SQL: &str = "SELECT name, value, TO_CHAR(datum_time) FROM v$dataguard_stats ORDER BY name";

/// An Oracle interval as seconds: `+00 00:00:03`, `+01 02:03:04.5`.
fn oracle_interval(text: &str) -> Option<f64> {
    let text = text.trim();
    let (sign, rest) = match text.strip_prefix('-') {
        Some(rest) => (-1.0, rest),
        None => (1.0, text.strip_prefix('+').unwrap_or(text)),
    };
    let (days, clock) = rest.split_once(' ')?;
    let mut parts = clock.split(':');
    let (hours, minutes, seconds) = (parts.next()?.parse::<f64>().ok()?, parts.next()?.parse::<f64>().ok()?, parts.next()?.parse::<f64>().ok()?);
    Some(sign * (days.parse::<f64>().ok()? * 86_400.0 + hours * 3600.0 + minutes * 60.0 + seconds))
}

fn oracle(session: &mut dyn DashSession) -> Replication {
    match session.rows(ORACLE_SQL) {
        Ok(rows) => parse_oracle(&rows),
        Err(error) if error.to_string().contains("ORA-00942") || error.to_string().contains("ORA-01031") => Replication::note(t!("replication.oracle_denied")),
        Err(error) => failed(&error, t!("replication.oracle_denied")),
    }
}

fn parse_oracle(rows: &TextRows) -> Replication {
    if rows.is_empty() {
        return Replication::note(t!("replication.oracle_none"));
    }
    let mut table = Table::new(t!("replication.data_guard"), &[t!("replication.col_name"), t!("replication.col_value"), t!("replication.col_as_of")]);
    let mut lag = None;
    for row in rows {
        let name = text(row, 0);
        let value = text(row, 1);
        let seconds = value.and_then(oracle_interval);
        let is_lag = name.is_some_and(|name| name == "transport lag" || name == "apply lag");
        if is_lag {
            lag = max_opt(lag, seconds);
        }
        table.row(vec![
            Cell::opt(name),
            match (seconds, is_lag) {
                (Some(seconds), true) => Cell::at(lag_text(seconds), lag_level(seconds)),
                _ => Cell::opt(value),
            },
            Cell::opt(text(row, 2)),
        ]);
    }
    Replication::Status(Status { summary: t!("replication.oracle_summary").into_owned(), lag, tables: vec![table], ..Status::default() }.finish())
}

// ---- ClickHouse --------------------------------------------------------------------------------------------------------------

const CLICKHOUSE_SQL: &str = "SELECT database, `table`, toString(is_readonly), toString(is_session_expired), toString(absolute_delay), toString(queue_size), \
toString(inserts_in_queue), toString(merges_in_queue), toString(active_replicas), toString(total_replicas) FROM system.replicas ORDER BY absolute_delay DESC, database, `table` LIMIT 200";

fn clickhouse(session: &mut dyn DashSession) -> Replication {
    match session.rows(CLICKHOUSE_SQL) {
        Ok(rows) => parse_clickhouse_replicas(&rows),
        Err(error) => failed(&error, t!("replication.clickhouse_denied")),
    }
}

fn parse_clickhouse_replicas(rows: &TextRows) -> Replication {
    if rows.is_empty() {
        return Replication::note(t!("replication.clickhouse_none"));
    }
    let mut table = Table::new(
        t!("replication.tables"),
        &[
            t!("replication.col_database"),
            t!("replication.col_table"),
            t!("replication.col_readonly"),
            t!("replication.col_delay"),
            t!("replication.col_queue"),
            t!("replication.col_inserts"),
            t!("replication.col_merges"),
            t!("replication.col_replicas"),
        ],
    );
    let mut lag: Option<f64> = None;
    let flag = |row: &[Option<String>], at: usize| text(row, at) == Some("1");
    for row in rows {
        let (readonly, expired) = (flag(row, 2), flag(row, 3));
        let delay = num(row, 4);
        lag = max_opt(lag, delay);
        let (active, total) = (num(row, 8), num(row, 9));
        let state = if expired { Cell::at(t!("replication.session_expired"), Level::Crit) } else if readonly { Cell::at(t!("replication.readonly"), Level::Crit) } else { Cell::at(t!("replication.answer_no"), Level::Normal) };
        table.row(vec![
            Cell::opt(text(row, 0)),
            Cell::opt(text(row, 1)),
            state,
            Cell::lag(delay),
            Cell::opt(text(row, 5)),
            Cell::opt(text(row, 6)),
            Cell::opt(text(row, 7)),
            match (active, total) {
                (Some(active), Some(total)) => Cell::at(format!("{active:.0}/{total:.0}"), if active < total { Level::Warn } else { Level::Normal }),
                _ => Cell::none(),
            },
        ]);
    }
    Replication::Status(Status { summary: t!("replication.clickhouse_summary", count = rows.len()).into_owned(), lag, tables: vec![table], ..Status::default() }.finish())
}

// ---- the section's history ---------------------------------------------------------------------------------------------------

/// The lag's history: a chart of its own (one series), kept and drawn like the others.
pub(super) fn lag_history() -> ChartHistory {
    ChartHistory::new(1)
}

/// The lag of `raw` for [`lag_history`].
pub(super) fn lag_point(raw: &Raw) -> Vec<Option<f64>> {
    eval_chart(&LAG_CHART, raw, None)
}

// ---- drawing -----------------------------------------------------------------------------------------------------------------

fn color(level: Level) -> gpui::Rgba {
    match level {
        Level::Normal => theme::text(),
        Level::Warn => theme::warning(),
        Level::Crit => theme::danger(),
    }
}

/// The section, or `None` when there is none to show. `lag_card` is the lag's history as a card (drawn by the tab, which owns its chart).
pub(super) fn section(replication: &Replication, lag_card: Option<gpui::Div>) -> Option<gpui::Div> {
    let frame = || {
        div()
            .debug_selector(|| "dashboard-replication".into())
            .w_full()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .px(px(12.0))
            .py(px(8.0))
            .rounded(px(6.0))
            .border_1()
            .border_color(theme::border())
            .bg(theme::surface())
    };
    let title = || div().text_size(px(12.0)).child(t!("replication.title"));
    match replication {
        Replication::Hidden => None,
        Replication::Note(note) => Some(
            frame().child(div().flex().items_baseline().gap(px(8.0)).child(title()).child(
                div().debug_selector(|| "dashboard-replication-note".into()).flex_1().min_w_0().text_size(px(11.5)).text_color(theme::text_muted()).child(note.clone()),
            )),
        ),
        Replication::Status(status) => {
            let header = div()
                .flex()
                .items_baseline()
                .gap(px(8.0))
                .child(title())
                .child(div().debug_selector(|| "dashboard-replication-summary".into()).flex_1().min_w_0().truncate().text_size(px(11.5)).text_color(color(status.level)).child(status.summary.clone()))
                .children(status.lag.map(|lag| {
                    div()
                        .debug_selector(|| "dashboard-replication-lag".into())
                        .flex()
                        .items_baseline()
                        .gap(px(6.0))
                        .child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(t!("replication.lag")))
                        .child(div().text_size(px(18.0)).text_color(color(lag_level(lag))).child(lag_text(lag)))
                }));
            let notes = status.notes.iter().enumerate().map(|(at, note)| {
                div().debug_selector(move || format!("dashboard-replication-note-{at}")).text_size(px(11.0)).text_color(theme::text_muted()).child(note.clone())
            });
            let tables = status.tables.iter().enumerate().map(|(at, table)| {
                let columns = table.head.len().max(1);
                let cell = |text: String, level: Level, header: bool| {
                    div().flex_1().min_w_0().truncate().text_size(px(11.5)).text_color(if header { theme::text_muted() } else { color(level) }).child(text)
                };
                div()
                    .debug_selector(move || format!("dashboard-replication-table-{at}"))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(div().text_size(px(11.5)).text_color(theme::text_muted()).child(table.title.clone()))
                    .child(div().flex().gap(px(10.0)).children(table.head.iter().map(|head| cell(head.clone(), Level::Normal, true))))
                    .children(table.rows.iter().enumerate().map(move |(row_at, row)| {
                        div()
                            .debug_selector(move || format!("dashboard-replication-row-{at}-{row_at}"))
                            .flex()
                            .gap(px(10.0))
                            .children((0..columns).map(|column| match row.get(column) {
                                Some(value) => cell(value.text.clone(), value.level, false),
                                None => cell(String::new(), Level::Normal, false),
                            }))
                    }))
            });
            Some(frame().child(header).children(lag_card.map(|card| div().flex().child(card.flex_grow(0.0)))).children(notes).children(tables))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(rows: &[&[&str]]) -> TextRows {
        rows.iter().map(|row| row.iter().map(|cell| Some((*cell).to_owned())).collect()).collect()
    }

    fn named(names: &[&str], rows: &[&[Option<&str>]]) -> (Vec<String>, TextRows) {
        (names.iter().map(|name| (*name).to_owned()).collect(), rows.iter().map(|row| row.iter().map(|cell| cell.map(str::to_owned)).collect()).collect())
    }

    fn as_status(replication: &Replication) -> &Status {
        let Replication::Status(status) = replication else { panic!("a status, not {replication:?}") };
        status
    }

    fn as_note(replication: &Replication) -> &str {
        let Replication::Note(note) = replication else { panic!("a note, not {replication:?}") };
        note
    }

    fn table<'a>(status: &'a Status, title: &str) -> &'a Table {
        status.tables.iter().find(|table| table.title == title).unwrap_or_else(|| panic!("a table {title} in {:?}", status.tables.iter().map(|table| &table.title).collect::<Vec<_>>()))
    }

    fn column(table: &Table, head: &str) -> usize {
        table.head.iter().position(|name| name == head).unwrap_or_else(|| panic!("a column {head} in {:?}", table.head))
    }

    type Named = (Vec<String>, TextRows);

    /// What a session answers a statement with, by a word of the statement.
    #[derive(Default)]
    struct Fake {
        answers: Vec<(&'static str, Result<TextRows, ReadError>)>,
        names: Vec<(&'static str, Result<Named, ReadError>)>,
        mongo: Vec<(&'static str, Result<Value, ReadError>)>,
        asked: Vec<String>,
    }

    impl DashSession for Fake {
        fn rows(&mut self, sql: &str) -> Result<TextRows, ReadError> {
            self.asked.push(sql.to_owned());
            self.answers.iter().find(|(needle, _)| sql.contains(needle)).map_or_else(|| Err(ReadError::Failed(format!("no answer for {sql}"))), |(_, answer)| answer.clone())
        }

        fn named_rows(&mut self, sql: &str) -> Result<(Vec<String>, TextRows), ReadError> {
            self.asked.push(sql.to_owned());
            self.names.iter().find(|(needle, _)| sql.contains(needle)).map_or_else(|| Err(ReadError::Failed(format!("no answer for {sql}"))), |(_, answer)| answer.clone())
        }

        fn mongo_command(&mut self, database: &str, command: Value) -> Result<Value, ReadError> {
            self.asked.push(format!("{database} {command}"));
            let name = command.as_object().and_then(|object| object.keys().next().cloned()).unwrap_or_default();
            self.mongo.iter().find(|(needle, _)| *needle == name).map_or_else(|| Err(ReadError::Failed(format!("no answer for {name}"))), |(_, answer)| answer.clone())
        }

        fn redis_info(&mut self) -> Result<String, ReadError> {
            Ok(String::new())
        }

        fn server_status(&mut self) -> Result<Value, ReadError> {
            Ok(Value::Null)
        }
    }

    // ---- thresholds ----

    #[test]
    fn a_lag_is_a_warning_from_ten_seconds_and_critical_from_a_minute() {
        assert_eq!([0.0, 9.9, 10.0, 59.9, 60.0, 3600.0].map(lag_level), [Level::Normal, Level::Normal, Level::Warn, Level::Warn, Level::Crit, Level::Crit]);
        assert_eq!([0.0, 1e9, SLOT_WARN_BYTES, 9.0e9, SLOT_CRIT_BYTES].map(retained_level), [Level::Normal, Level::Normal, Level::Warn, Level::Warn, Level::Crit]);
        assert_eq!(lag_text(0.004), "4 ms");
        assert_eq!(lag_text(1.5), "1.5 s");
        assert_eq!(lag_text(185.0), "3.1 min");
        // The worst level of a section is the worst of its lag and of its cells.
        let mut table = Table { title: String::new(), head: vec![], rows: vec![] };
        table.row(vec![Cell::plain("a"), Cell::at("b", Level::Warn)]);
        assert_eq!(Status { lag: Some(1.0), tables: vec![table.clone()], ..Status::default() }.finish().level, Level::Warn);
        assert_eq!(Status { lag: Some(120.0), tables: vec![table], ..Status::default() }.finish().level, Level::Crit);
        assert_eq!(Status::default().finish().level, Level::Normal);
    }

    #[test]
    fn a_table_keeps_at_most_fifty_rows() {
        let mut table = Table::new(t!("replication.members"), &[]);
        for _ in 0..80 {
            table.row(vec![Cell::none()]);
        }
        assert_eq!(table.rows.len(), MAX_ROWS);
    }

    // ---- MongoDB: a 3-member replica set (mongo:8) as `replSetGetStatus` gave it ----

    const T0: i64 = 1_797_007_091_000;

    fn date(ms: i64) -> Value {
        json!({ "$date": { "$numberLong": ms.to_string() } })
    }

    fn member(id: i32, name: &str, state: i32, state_str: &str, health: i32, applied_ms: i64) -> Value {
        json!({
            "_id": { "$numberInt": id.to_string() }, "name": name, "health": { "$numberInt": health.to_string() },
            "state": { "$numberInt": state.to_string() }, "stateStr": state_str, "uptime": { "$numberInt": "62" },
            "optime": { "ts": { "$timestamp": { "t": applied_ms / 1000, "i": 11 } }, "t": { "$numberLong": "1" } },
            "optimeDate": date(applied_ms / 1000 * 1000), "lastAppliedWallTime": date(applied_ms),
            "lastHeartbeat": date(T0 + 17_000), "lastHeartbeatRecv": date(T0 + 16_000), "pingMs": { "$numberLong": "0" },
            "lastHeartbeatMessage": "", "syncSourceHost": if state == 2 { "tablex-repl-mongo1:27017" } else { "" }, "infoMessage": "",
        })
    }

    fn replica_set(members: Vec<Value>) -> Value {
        json!({ "set": "rs0", "date": date(T0 + 18_000), "myState": { "$numberInt": "1" }, "members": members, "ok": { "$numberDouble": "1.0" } })
    }

    #[test]
    fn a_replica_set_lists_its_members_with_their_lag_behind_the_primary() {
        let reply = replica_set(vec![
            member(0, "tablex-repl-mongo1:27017", 1, "PRIMARY", 1, T0 + 340),
            member(1, "tablex-repl-mongo2:27017", 2, "SECONDARY", 1, T0 + 340),
            member(2, "tablex-repl-mongo3:27017", 8, "(not reachable/healthy)", 0, T0 - 45_000),
        ]);
        let oplog = Oplog { first: 1_797_007_079.0, last: 1_797_007_091.0, size: Some(5197.0), max_size: Some(1_191_597_312.0) };
        let replication = parse_mongo(&reply, Some(&oplog));
        let status = as_status(&replication);
        assert!(status.summary.contains("rs0") && status.summary.contains("3") && status.summary.contains("tablex-repl-mongo1:27017"), "{}", status.summary);
        let members = table(status, "Members");
        let (state, lag, health, source) = (column(members, "State"), column(members, "Lag"), column(members, "Health"), column(members, "Sync source"));
        assert_eq!(members.rows.len(), 3);
        // The primary has no lag; a caught-up secondary has 0; the member that is down is 45 s behind and critical.
        assert_eq!((members.rows[0][state].text.as_str(), members.rows[0][lag].text.as_str()), ("PRIMARY", "\u{2014}"));
        assert_eq!((members.rows[1][state].text.as_str(), members.rows[1][lag].text.as_str(), members.rows[1][lag].level), ("SECONDARY", "0 ms", Level::Normal));
        assert_eq!(members.rows[1][source].text, "tablex-repl-mongo1:27017");
        assert_eq!((members.rows[2][lag].text.as_str(), members.rows[2][lag].level, members.rows[2][health].level, members.rows[2][state].level), ("45.3 s", Level::Warn, Level::Crit, Level::Crit));
        assert_eq!(status.lag, Some(45.34));
        assert_eq!(status.level, Level::Crit, "a member that is down makes the section critical");
        // The oplog's window: its first and last entry, the size used and its maximum.
        let oplog = table(status, "Oplog");
        assert_eq!(oplog.rows[0][0].text, "12 s");
        assert_eq!((oplog.rows[0][column(oplog, "Used")].text.as_str(), oplog.rows[0][column(oplog, "Maximum")].text.as_str()), ("5.1 KB", "1.1 GB"));
    }

    #[test]
    fn a_replica_set_without_a_primary_is_critical_and_says_so() {
        let reply = replica_set(vec![member(1, "a:27017", 2, "SECONDARY", 1, T0), member(2, "b:27017", 2, "SECONDARY", 1, T0)]);
        let replication = parse_mongo(&reply, None);
        let status = as_status(&replication);
        assert!(status.summary.contains("no primary"), "{}", status.summary);
        assert_eq!((status.level, status.lag, status.tables.len()), (Level::Crit, None, 1));
    }

    #[test]
    fn mongo_dates_and_timestamps_read_in_canonical_and_relaxed_extended_json() {
        assert_eq!(ejson_date_ms(&date(1_797_007_091_340)), Some(1_797_007_091_340.0));
        assert_eq!(ejson_date_ms(&json!({ "$date": "2026-12-10T08:00:00Z" })), Some(1_796_889_600_000.0));
        assert_eq!(ejson_date_ms(&json!({ "$date": 5 })), Some(5.0));
        assert_eq!(ejson_date_ms(&json!("nope")), None);
        assert_eq!(ejson_timestamp_secs(&json!({ "$timestamp": { "t": 1797007079, "i": 1 } })), Some(1_797_007_079.0));
    }

    fn set_session() -> Fake {
        let reply = replica_set(vec![member(0, "a:27017", 1, "PRIMARY", 1, T0), member(1, "b:27017", 2, "SECONDARY", 1, T0 - 3000)]);
        let oplog = |t: i64| json!({ "cursor": { "firstBatch": [{ "ts": { "$timestamp": { "t": t, "i": 1 } } }], "id": { "$numberLong": "0" }, "ns": "local.oplog.rs" }, "ok": 1 });
        Fake {
            mongo: vec![("replSetGetStatus", Ok(reply)), ("find", Ok(oplog(1_797_007_079))), ("collStats", Ok(json!({ "size": { "$numberInt": "5197" }, "maxSize": { "$numberInt": "1191597312" }, "ok": 1 })))],
            ..Fake::default()
        }
    }

    #[test]
    fn the_oplog_is_read_every_ten_seconds_and_the_status_every_time() {
        let (mut session, mut probe) = (set_session(), ReplProbe::default());
        let first = mongo(&mut session, &mut probe, 100.0);
        assert_eq!(as_status(&first).lag, Some(3.0));
        let commands = |session: &Fake| session.asked.iter().filter(|asked| asked.starts_with("local ")).count();
        assert_eq!(commands(&session), 3, "two finds and collStats");
        assert!(session.asked.iter().filter(|asked| asked.starts_with("local ")).all(|asked| asked.contains("oplog.rs")));
        mongo(&mut session, &mut probe, 105.0);
        assert_eq!((commands(&session), session.asked.iter().filter(|asked| asked.contains("replSetGetStatus")).count()), (3, 2), "the window is kept for ten seconds");
        mongo(&mut session, &mut probe, 111.0);
        assert_eq!(commands(&session), 6);
        // The oplog is an extra: a member with none (an arbiter, no privilege on local) still shows its status.
        session.mongo.retain(|(name, _)| *name == "replSetGetStatus");
        let mut probe = ReplProbe::default();
        let without = mongo(&mut session, &mut probe, 200.0);
        assert!(as_status(&without).tables.iter().all(|table| table.title != "Oplog"));
    }

    #[test]
    fn a_standalone_mongod_is_not_a_replica_set_and_is_asked_once() {
        let refusal = json!({ "ok": { "$numberDouble": "0.0" }, "errmsg": "not running with --replSet", "code": { "$numberInt": "76" }, "codeName": "NoReplicationEnabled" });
        let mut session = Fake { mongo: vec![("replSetGetStatus", Ok(refusal))], ..Fake::default() };
        let mut probe = ReplProbe::default();
        assert!(as_note(&mongo(&mut session, &mut probe, 1.0)).starts_with("Not a replica set"));
        assert!(as_note(&mongo(&mut session, &mut probe, 2.0)).starts_with("Not a replica set"));
        assert_eq!(session.asked.len(), 1, "a standalone does not become a replica set under a session");
    }

    #[test]
    fn a_mongos_says_replication_is_per_shard() {
        let refusal = json!({ "ok": 0, "errmsg": "no such command: 'replSetGetStatus'", "code": 59, "codeName": "CommandNotFound" });
        let mut session = Fake { mongo: vec![("replSetGetStatus", Ok(refusal)), ("hello", Ok(json!({ "msg": "isdbgrid", "ok": 1 })))], ..Fake::default() };
        let mut probe = ReplProbe::default();
        assert!(as_note(&mongo(&mut session, &mut probe, 1.0)).contains("per shard"));
        mongo(&mut session, &mut probe, 2.0);
        assert_eq!(session.asked.len(), 2, "replSetGetStatus and hello, once");
        // A server that does not know the command and is no mongos (a compatible server) is a note with its words, asked again next time.
        let mut session = Fake { mongo: vec![("replSetGetStatus", Ok(json!({ "ok": 0, "errmsg": "no such command: 'replSetGetStatus'", "code": 59 }))), ("hello", Ok(json!({ "ok": 1 })))], ..Fake::default() };
        let mut probe = ReplProbe::default();
        assert!(as_note(&mongo(&mut session, &mut probe, 1.0)).contains("no such command"));
        assert_eq!(probe.mongo, MongoKind::Unknown);
    }

    #[test]
    fn an_account_without_cluster_monitor_gets_a_note_with_the_role() {
        let refusal = json!({ "ok": 0, "errmsg": "not authorized on admin to execute command", "code": 13, "codeName": "Unauthorized" });
        let mut session = Fake { mongo: vec![("replSetGetStatus", Ok(refusal))], ..Fake::default() };
        assert!(as_note(&mongo(&mut session, &mut ReplProbe::default(), 1.0)).contains("clusterMonitor"));
        // The driver refusing the command (an older driver without it in its read-only list) is a note too, not an error.
        let mut session = Fake { mongo: vec![("replSetGetStatus", Err(ReadError::Denied("command denied".into())))], ..Fake::default() };
        assert!(as_note(&mongo(&mut session, &mut ReplProbe::default(), 1.0)).contains("clusterMonitor"));
        let mut session = Fake { mongo: vec![("replSetGetStatus", Err(ReadError::Failed("connection reset\nmore".into())))], ..Fake::default() };
        assert_eq!(as_note(&mongo(&mut session, &mut ReplProbe::default(), 1.0)), "Replication could not be read: connection reset");
    }

    // ---- PostgreSQL 16: a primary with a standby and a slot, and the standby, as the statements answered ----

    #[test]
    fn a_primary_shows_its_standbys_and_its_slots() {
        let senders = rows(&[&["172.18.0.14", "walreceiver", "streaming", "async", "0/5000148", "0/5000148", "0/5000148", "0/5000148", "0.000412", "0.001", "0.0021", "0"]]);
        let slots = rows(&[&["standby1", "physical", "", "true", "reserved", "184"], &["idle_slot", "logical", "shop", "false", "extended", "12884901888"]]);
        let replication = parse_postgres(false, &Vec::new(), &senders, &slots, Vec::new());
        let status = as_status(&replication);
        assert!(status.summary.contains("Primary") && status.summary.contains('1'), "{}", status.summary);
        let standbys = table(status, "Connected standbys");
        let (replay_lag, behind) = (column(standbys, "Replay lag"), column(standbys, "Behind"));
        assert_eq!(standbys.rows[0][0].text, "172.18.0.14");
        assert_eq!((standbys.rows[0][replay_lag].text.as_str(), standbys.rows[0][behind].text.as_str()), ("2.1 ms", "0 B"));
        assert_eq!(status.lag, Some(0.0021));
        let slots = table(status, "Replication slots");
        let (active, retained) = (column(slots, "Active"), column(slots, "WAL retained"));
        assert_eq!((slots.rows[0][retained].text.as_str(), slots.rows[0][retained].level), ("184 B", Level::Normal));
        // A slot that nobody reads holds 12 GB of WAL back: critical, and its "not active" is a warning.
        assert_eq!((slots.rows[1][retained].text.as_str(), slots.rows[1][retained].level, slots.rows[1][active].level), ("12 GB", Level::Crit, Level::Warn));
        assert_eq!(status.level, Level::Crit);
    }

    #[test]
    fn a_standby_shows_its_receiver_and_its_replay_delay() {
        let receiver = rows(&[&["0/5000148", "0/5000100", "42.5", "72", "streaming", "tablex-repl-pg1", "5432", "standby1", "0.4"]]);
        let replication = parse_postgres(true, &receiver, &Vec::new(), &Vec::new(), Vec::new());
        let status = as_status(&replication);
        assert!(status.summary.contains("tablex-repl-pg1:5432") && status.summary.contains("streaming"), "{}", status.summary);
        let receiver = table(status, "WAL receiver");
        assert_eq!(receiver.rows[0][column(receiver, "Replay delay")].text, "42.5 s");
        assert_eq!(receiver.rows[0][column(receiver, "Not yet replayed")].text, "72 B");
        assert_eq!((status.lag, status.level), (Some(42.5), Level::Warn));
        // A standby that is not streaming is a warning.
        let catching_up = rows(&[&["0/5000148", "0/5000100", "0", "72", "catchup", "h", "5432", "", ""]]);
        let Replication::Status(status) = parse_postgres(true, &catching_up, &Vec::new(), &Vec::new(), Vec::new()) else { panic!() };
        assert_eq!(status.tables[0].rows[0][1].level, Level::Warn);
    }

    #[test]
    fn an_account_without_pg_monitor_sees_the_standbys_without_their_details() {
        let senders = rows(&[&["", "", "", "", "", "", "", "", "", "", "", ""]]);
        let Replication::Status(status) = parse_postgres(false, &Vec::new(), &senders, &Vec::new(), Vec::new()) else { panic!() };
        assert!(status.notes.iter().any(|note| note.contains("pg_monitor")), "{:?}", status.notes);
        assert_eq!(status.lag, None);
    }

    #[test]
    fn a_primary_with_nothing_connected_does_not_replicate() {
        assert!(as_note(&parse_postgres(false, &Vec::new(), &Vec::new(), &Vec::new(), Vec::new())).contains("no standby"));
        // What went wrong reading the views is the note, not a claim that nothing replicates.
        let broken = parse_postgres(false, &Vec::new(), &Vec::new(), &Vec::new(), vec!["pg_stat_replication could not be read".into()]);
        assert_eq!(as_note(&broken), "pg_stat_replication could not be read");
    }

    #[test]
    fn postgres_reads_by_version_and_a_failing_view_is_a_note() {
        let version = |num: &str, standby: &str| Ok(rows(&[&[num, standby]]));
        let mut old = Fake { answers: vec![("server_version_num", version("90624", "false"))], ..Fake::default() };
        assert!(as_note(&postgres(&mut old)).contains("PostgreSQL 10"));
        assert_eq!(old.asked.len(), 1, "nothing else is asked of a 9.6");
        // 12 has no wal_status; 13 has.
        assert!(pg_slots_sql(120_000).contains("''") && !pg_slots_sql(120_000).contains("wal_status"));
        assert!(pg_slots_sql(130_000).contains("wal_status"));
        // A primary of 16 whose views the account may not read.
        let mut denied = Fake {
            answers: vec![("server_version_num", version("160004", "false")), ("pg_stat_replication", Err(ReadError::Denied("permission denied".into()))), ("pg_replication_slots", Ok(rows(&[&["s", "physical", "", "true", "reserved", "0"]])))],
            ..Fake::default()
        };
        let replication = postgres(&mut denied);
        let status = as_status(&replication);
        assert!(status.notes.iter().any(|note| note.contains("pg_stat_replication could not be read")), "{:?}", status.notes);
        assert_eq!(table(status, "Replication slots").rows.len(), 1);
        // The state itself refused: one line that names the role.
        let mut refused = Fake { answers: vec![("server_version_num", Err(ReadError::Denied("permission denied".into())))], ..Fake::default() };
        assert!(as_note(&postgres(&mut refused)).contains("pg_monitor"));
    }

    #[test]
    fn the_postgres_statements_only_read() {
        for sql in [PG_STATE_SQL, PG_STANDBY_SQL, PG_SENDERS_SQL, &pg_slots_sql(160_000)] {
            assert!(sql.starts_with("/* tablex dashboard */ SELECT"), "{sql}");
            assert!(!sql.contains("pg_replication_slot_advance") && !sql.contains("pg_drop") && !sql.contains("pg_create"), "{sql}");
        }
    }

    // ---- MySQL 8.4 and MariaDB 11.4: SHOW REPLICA STATUS / SHOW ALL REPLICAS STATUS as the servers answered ----

    #[test]
    fn the_flavor_and_the_words_of_the_statements_follow_the_version() {
        let flavor = |version: &str| mysql_flavor(version);
        assert_eq!(flavor("8.4.13"), MyFlavor { mariadb: false, new_names: true });
        assert_eq!(flavor("8.0.22"), MyFlavor { mariadb: false, new_names: true });
        assert_eq!(flavor("8.0.21"), MyFlavor { mariadb: false, new_names: false });
        assert_eq!(flavor("5.7.44-log"), MyFlavor { mariadb: false, new_names: false });
        assert_eq!(flavor("11.4.14-MariaDB-ubu2404-log"), MyFlavor { mariadb: true, new_names: true });
        assert_eq!(flavor("10.5.1-MariaDB"), MyFlavor { mariadb: true, new_names: true });
        assert_eq!(flavor("10.4.32-MariaDB"), MyFlavor { mariadb: true, new_names: false });
        assert_eq!(flavor("5.5.5-10.4.32-MariaDB"), MyFlavor { mariadb: true, new_names: false }, "the protocol's fake 5.5.5 prefix");
    }

    const MYSQL_NAMES: [&str; 12] = [
        "Replica_IO_State", "Source_Host", "Source_Port", "Replica_IO_Running", "Replica_SQL_Running", "Last_IO_Errno", "Last_IO_Error", "Last_SQL_Error", "Seconds_Behind_Source", "Replica_SQL_Running_State",
        "Executed_Gtid_Set", "Channel_Name",
    ];

    #[test]
    fn a_mysql_replica_shows_its_threads_lag_and_gtid() {
        let channel = named(
            &MYSQL_NAMES,
            &[&[
                Some("Waiting for source to send event"), Some("tablex-repl-mysql1"), Some("3306"), Some("Yes"), Some("Yes"), Some("0"), Some(""), Some(""), Some("0"),
                Some("Replica has read all relay log; waiting for more updates"), Some("23db238a-f581-11f1-a5d3-36c94d6d32b7:1-10,\n2409e33e-f581-11f1-b48f-06081e32f546:1-5"), Some(""),
            ]],
        );
        let hosts = named(&["Server_Id", "Host", "Port", "Source_Id", "Replica_UUID"], &[&[Some("2"), Some("tablex-repl-mysql2"), Some("3306"), Some("1"), Some("2409e33e")]]);
        let replication = parse_mysql(false, &channel, &hosts, Some("23db238a:1-10"), &Vec::new());
        let status = as_status(&replication);
        assert!(status.summary.contains("Replica") && status.summary.contains("Source of 1"), "{}", status.summary);
        let channels = table(status, "Replication connections");
        let row = &channels.rows[0];
        assert_eq!(row[column(channels, "Source")].text, "tablex-repl-mysql1:3306");
        assert_eq!((row[column(channels, "I/O thread")].text.as_str(), row[column(channels, "SQL thread")].text.as_str()), ("Yes", "Yes"));
        assert_eq!(row[column(channels, "Seconds behind")].text, "0 ms");
        assert!(row[column(channels, "GTID")].text.starts_with("23db238a-f581-11f1-a5d3-36c94d6d32b7:1-10, 2409e33e"), "{}", row[column(channels, "GTID")].text);
        assert_eq!(row[column(channels, "Last error")].text, "\u{2014}");
        assert_eq!((status.lag, status.level), (Some(0.0), Level::Normal));
        assert_eq!(table(status, "Connected replicas").rows[0][1].text, "tablex-repl-mysql2");
        assert!(status.notes[0].contains("GTID position: 23db238a:1-10"));
    }

    #[test]
    fn a_stopped_thread_and_an_error_are_critical_and_a_lag_is_a_number() {
        let mut row: Vec<Option<&str>> = vec![Some(""), Some("src"), Some("3306"), Some("No"), Some("Yes"), Some("2003"), Some("error connecting to source 'repl@src:3306'"), Some(""), None, Some(""), Some(""), Some("")];
        let channel = named(&MYSQL_NAMES, &[&row]);
        let Replication::Status(status) = parse_mysql(false, &channel, &(Vec::new(), Vec::new()), None, &Vec::new()) else { panic!() };
        let channels = &status.tables[0];
        let row0 = &channels.rows[0];
        assert_eq!(row0[column(channels, "I/O thread")].level, Level::Crit);
        assert_eq!(row0[column(channels, "Seconds behind")].text, "\u{2014}", "NULL while a thread is stopped");
        assert!(row0[column(channels, "Last error")].text.starts_with("2003: error connecting"), "{}", row0[column(channels, "Last error")].text);
        assert_eq!((status.lag, status.level), (None, Level::Crit));
        row[3] = Some("Yes");
        row[8] = Some("75");
        let channel = named(&MYSQL_NAMES, &[&row]);
        let Replication::Status(status) = parse_mysql(false, &channel, &(Vec::new(), Vec::new()), None, &Vec::new()) else { panic!() };
        assert_eq!((status.lag, status.tables[0].rows[0][4].level), (Some(75.0), Level::Crit));
        // The names of the older servers (and of MariaDB) read the same.
        let old = named(&["Master_Host", "Master_Port", "Slave_IO_Running", "Slave_SQL_Running", "Seconds_Behind_Master", "Connection_name", "Gtid_IO_Pos"], &[&[Some("m"), Some("3306"), Some("Yes"), Some("Yes"), Some("3"), Some(""), Some("0-1-5")]]);
        let Replication::Status(status) = parse_mysql(true, &old, &(Vec::new(), Vec::new()), None, &Vec::new()) else { panic!() };
        let channels = &status.tables[0];
        assert_eq!((status.lag, channels.rows[0][column(channels, "Source")].text.as_str(), channels.rows[0][column(channels, "GTID")].text.as_str()), (Some(3.0), "m:3306", "0-1-5"));
    }

    #[test]
    fn a_source_with_no_replica_and_no_channel_does_not_replicate_and_group_replication_lists_its_members() {
        assert!(as_note(&parse_mysql(false, &(Vec::new(), Vec::new()), &(Vec::new(), Vec::new()), None, &Vec::new())).contains("Not replicating"));
        let group = rows(&[&["n1", "3306", "ONLINE", "PRIMARY", "8.4.13"], &["n2", "3306", "RECOVERING", "SECONDARY", "8.4.13"], &["n3", "3306", "UNREACHABLE", "SECONDARY", "8.4.13"]]);
        let Replication::Status(status) = parse_mysql(false, &(Vec::new(), Vec::new()), &(Vec::new(), Vec::new()), None, &group) else { panic!() };
        let members = table(&status, "Group Replication members");
        assert_eq!(members.rows.iter().map(|row| row[2].level).collect::<Vec<_>>(), [Level::Normal, Level::Warn, Level::Crit]);
        assert!(status.summary.contains("Group Replication, 3"));
    }

    #[test]
    fn mysql_asks_the_statements_of_its_version_and_a_server_without_privilege_gets_a_note() {
        let mut modern = Fake {
            answers: vec![("VERSION()", Ok(rows(&[&["8.4.13"]]))), ("gtid_executed", Ok(rows(&[&["uuid:1-3"]]))), ("replication_group_members", Err(ReadError::Failed("no table".into())))],
            names: vec![("SHOW REPLICA STATUS", Ok(named(&MYSQL_NAMES, &[]))), ("SHOW REPLICAS", Ok(named(&["Server_Id", "Host", "Port"], &[&[Some("2"), Some("h"), Some("3306")]])))],
            ..Fake::default()
        };
        let mut probe = ReplProbe::default();
        let replication = mysql(&mut modern, &mut probe);
        assert!(as_status(&replication).summary.contains("Source of 1"));
        mysql(&mut modern, &mut probe);
        assert_eq!(modern.asked.iter().filter(|sql| sql.as_str() == "SELECT VERSION()").count(), 1, "the flavor is learned once per session");
        let mut maria = Fake {
            answers: vec![("VERSION()", Ok(rows(&[&["11.4.14-MariaDB"]]))), ("gtid_current_pos", Ok(rows(&[&["0-1-5"]])))],
            names: vec![("SHOW ALL REPLICAS STATUS", Ok(named(&MYSQL_NAMES, &[]))), ("SHOW SLAVE HOSTS", Ok(named(&["Server_id", "Host", "Port", "Master_id"], &[&[Some("2"), Some("m2"), Some("3306"), Some("1")]])))],
            ..Fake::default()
        };
        let replication = mysql(&mut maria, &mut ReplProbe::default());
        assert!(as_status(&replication).notes[0].contains("0-1-5"));
        assert!(maria.asked.iter().all(|sql| !sql.contains("replication_group_members")), "MariaDB has no Group Replication");
        let mut legacy = Fake {
            answers: vec![("VERSION()", Ok(rows(&[&["8.0.19"]])))],
            names: vec![("SHOW SLAVE STATUS", Ok(named(&MYSQL_NAMES, &[]))), ("SHOW SLAVE HOSTS", Ok(named(&["Server_id"], &[])))],
            ..Fake::default()
        };
        let _ = mysql(&mut legacy, &mut ReplProbe::default());
        assert!(legacy.asked.iter().any(|sql| sql == "SHOW SLAVE STATUS") && legacy.asked.iter().all(|sql| !sql.contains("REPLICA")), "{:?}", legacy.asked);
        // No REPLICATION CLIENT: the note names the privilege.
        let mut denied = Fake {
            answers: vec![("VERSION()", Ok(rows(&[&["8.4.13"]])))],
            names: vec![("SHOW REPLICA STATUS", Err(ReadError::from_server("Access denied; you need (at least one of) the SUPER, REPLICATION CLIENT privilege(s) for this operation".into())))],
            ..Fake::default()
        };
        assert!(as_note(&mysql(&mut denied, &mut ReplProbe::default())).contains("REPLICATION CLIENT"));
        // A server that does not know the statement (SingleStore, a proxy) is a note with its words.
        let mut unknown = Fake { answers: vec![("VERSION()", Ok(rows(&[&["8.0.30"]])))], names: vec![("SHOW REPLICA STATUS", Err(ReadError::Failed("syntax error near 'REPLICA'".into())))], ..Fake::default() };
        assert!(as_note(&mysql(&mut unknown, &mut ReplProbe::default())).contains("syntax error"));
    }

    // ---- Redis 7 and Valkey 8: INFO replication as the servers answered ----

    const REDIS_MASTER: &str = "# Replication\r\nrole:master\r\nconnected_slaves:1\r\nslave0:ip=172.18.0.13,port=6379,state=online,offset=42,lag=0,type=replica\r\nmaster_failover_state:no-failover\r\nmaster_repl_offset:100\r\n";
    const REDIS_REPLICA: &str = "# Replication\r\nrole:slave\r\nmaster_host:tablex-repl-valkey-m\r\nmaster_port:6379\r\nmaster_link_status:up\r\nmaster_last_io_seconds_ago:2\r\nmaster_sync_in_progress:0\r\nslave_read_repl_offset:70\r\nslave_repl_offset:70\r\n";

    #[test]
    fn a_redis_master_lists_its_replicas_with_their_offset_and_lag() {
        let replication = redis(REDIS_MASTER);
        let status = as_status(&replication);
        assert!(status.summary.contains("Master, 1"), "{}", status.summary);
        let replicas = table(status, "Connected replicas");
        let row = &replicas.rows[0];
        assert_eq!((row[0].text.as_str(), row[1].text.as_str(), row[2].text.as_str()), ("172.18.0.13:6379", "online", "42"));
        assert_eq!((row[column(replicas, "Behind")].text.as_str(), row[column(replicas, "Lag")].text.as_str()), ("58 B", "0 ms"));
        assert_eq!(status.lag, Some(0.0));
        // A replica that is not online, or has not answered for a minute.
        let slow = "role:master\r\nslave0:ip=h,port=1,state=wait_bgsave,offset=0,lag=75\r\nmaster_repl_offset:5\r\n";
        let replication = redis(slow);
        let status = as_status(&replication);
        assert_eq!((status.lag, status.level, status.tables[0].rows[0][1].level), (Some(75.0), Level::Crit, Level::Warn));
        assert!(as_note(&redis("role:master\r\nconnected_slaves:0\r\n")).contains("no replica"));
    }

    #[test]
    fn a_redis_replica_shows_its_link() {
        let replication = redis(REDIS_REPLICA);
        let status = as_status(&replication);
        assert!(status.summary.contains("tablex-repl-valkey-m:6379"), "{}", status.summary);
        let master = table(status, "Master");
        assert_eq!((master.rows[0][1].text.as_str(), master.rows[0][1].level, master.rows[0][3].text.as_str()), ("Up", Level::Normal, "70"));
        assert_eq!((status.lag, status.level), (None, Level::Normal));
        let down = REDIS_REPLICA.replace("master_link_status:up", "master_link_status:down\r\nmaster_link_down_since_seconds:31");
        let replication = redis(&down);
        let status = as_status(&replication);
        assert_eq!((status.level, status.tables[0].rows[0][1].text.as_str(), status.tables[0].rows[0][4].text.as_str()), (Level::Crit, "down", "31 s"));
        // Valkey 9 calls them replicas.
        assert_eq!(as_status(&redis("role:master\r\nreplica0:ip=a,port=2,state=online,offset=1,lag=1\r\nmaster_repl_offset:1\r\n")).tables[0].rows.len(), 1);
    }

    #[test]
    fn the_info_of_a_cluster_says_replication_is_per_node() {
        let added = super::super::engine::add_up_redis_info([REDIS_MASTER, REDIS_REPLICA]);
        assert!(as_note(&redis(&added)).contains("per node") && as_note(&redis(&added)).contains('2'));
        assert_eq!(redis("# Server\r\nredis_version:7.4.0\r\n"), Replication::Hidden, "an answer with no role says nothing of replication");
    }

    // ---- SQL Server, Oracle, ClickHouse ----

    #[test]
    fn sql_server_without_always_on_says_so_and_with_it_lists_the_databases() {
        let mut off = Fake { answers: vec![("IsHadrEnabled", Ok(rows(&[&["0"]])))], ..Fake::default() };
        assert!(as_note(&sql_server(&mut off, &mut ReplProbe::default())).contains("not configured"));
        let mut null = Fake { answers: vec![("IsHadrEnabled", Ok(vec![vec![None]]))], ..Fake::default() };
        assert!(as_note(&sql_server(&mut null, &mut ReplProbe::default())).contains("not configured"));
        let replicas = rows(&[
            &["ag1", "SQL01", "sales", "PRIMARY", "SYNCHRONIZED", "HEALTHY", "0", "0", ""],
            &["ag1", "SQL02", "sales", "SECONDARY", "SYNCHRONIZING", "PARTIALLY_HEALTHY", "2048", "512", "75"],
        ]);
        let mut on = Fake { answers: vec![("IsHadrEnabled", Ok(rows(&[&["1"]]))), ("dm_hadr_database_replica_states", Ok(replicas))], ..Fake::default() };
        let replication = sql_server(&mut on, &mut ReplProbe::default());
        let status = as_status(&replication);
        assert!(status.summary.contains("1 availability group"), "{}", status.summary);
        let databases = table(status, "Availability group databases");
        assert_eq!((databases.rows[1][column(databases, "Send queue")].text.as_str(), databases.rows[1][column(databases, "Lag")].level, databases.rows[1][column(databases, "Health")].level), ("2 MB", Level::Crit, Level::Warn));
        assert_eq!((status.lag, status.level), (Some(75.0), Level::Crit));
        // Enabled, with no database in a group.
        let mut empty = Fake { answers: vec![("IsHadrEnabled", Ok(rows(&[&["1"]]))), ("dm_hadr_database_replica_states", Ok(Vec::new()))], ..Fake::default() };
        assert!(as_note(&sql_server(&mut empty, &mut ReplProbe::default())).contains("no database belongs"));
        // No VIEW SERVER STATE.
        let mut denied = Fake { answers: vec![("IsHadrEnabled", Err(ReadError::from_server("The user does not have permission to perform this action: VIEW SERVER STATE".into())))], ..Fake::default() };
        assert!(as_note(&sql_server(&mut denied, &mut ReplProbe::default())).contains("VIEW SERVER STATE"));
    }

    #[test]
    fn sql_server_before_2016_has_no_lag_column_and_is_asked_without_it_from_then_on() {
        let mut old = Fake {
            answers: vec![
                ("IsHadrEnabled", Ok(rows(&[&["1"]]))),
                ("secondary_lag_seconds", Err(ReadError::Failed("Invalid column name 'secondary_lag_seconds'.".into()))),
                ("dm_hadr_database_replica_states", Ok(rows(&[&["ag1", "SQL01", "sales", "PRIMARY", "SYNCHRONIZED", "HEALTHY", "0", "0", ""]]))),
            ],
            ..Fake::default()
        };
        let mut probe = ReplProbe::default();
        assert!(matches!(sql_server(&mut old, &mut probe), Replication::Status(_)));
        assert_eq!(probe.mssql_lag_column, Some(false));
        let asked = old.asked.len();
        sql_server(&mut old, &mut probe);
        assert_eq!(old.asked.len() - asked, 2, "the hadr check and one statement, without the column");
    }

    #[test]
    fn oracle_data_guard_lags_are_intervals_and_a_primary_has_none() {
        assert_eq!([oracle_interval("+00 00:00:03"), oracle_interval("+01 02:03:04.5"), oracle_interval("-00 00:00:10"), oracle_interval("nope")], [Some(3.0), Some(93_784.5), Some(-10.0), None]);
        let data = rows(&[&["apply finish time", "+00 00:00:00.123", "12/10/2026 08:00:01"], &["apply lag", "+00 00:01:30", "12/10/2026 08:00:01"], &["transport lag", "+00 00:00:02", "12/10/2026 08:00:01"]]);
        let Replication::Status(status) = parse_oracle(&data) else { panic!() };
        assert_eq!((status.lag, status.level), (Some(90.0), Level::Crit), "the lags, not the finish time");
        assert_eq!(status.tables[0].rows[1][1].text, "90 s");
        assert!(as_note(&parse_oracle(&Vec::new())).contains("not configured"));
        let mut denied = Fake { answers: vec![("v$dataguard_stats", Err(ReadError::Failed("ORA-00942: table or view does not exist".into())))], ..Fake::default() };
        assert!(as_note(&oracle(&mut denied)).contains("SELECT_CATALOG_ROLE"));
    }

    #[test]
    fn clickhouse_lists_the_replicated_tables_with_their_delay_and_queue() {
        let data = rows(&[&["shop", "orders", "0", "0", "125", "7", "5", "2", "2", "2"], &["shop", "events", "1", "0", "0", "0", "0", "0", "1", "2"], &["shop", "gone", "0", "1", "0", "0", "0", "0", "2", "2"]]);
        let Replication::Status(status) = parse_clickhouse_replicas(&data) else { panic!() };
        let tables = &status.tables[0];
        let (readonly, delay, replicas) = (column(tables, "Read-only"), column(tables, "Delay"), column(tables, "Replicas"));
        assert_eq!((status.lag, status.level), (Some(125.0), Level::Crit));
        assert_eq!((tables.rows[0][delay].text.as_str(), tables.rows[0][delay].level, tables.rows[0][column(tables, "Queue")].text.as_str()), ("2.1 min", Level::Crit, "7"));
        assert_eq!((tables.rows[1][readonly].text.as_str(), tables.rows[1][readonly].level, tables.rows[1][replicas].text.as_str(), tables.rows[1][replicas].level), ("Read-only", Level::Crit, "1/2", Level::Warn));
        assert_eq!(tables.rows[2][readonly].text, "Session expired");
        assert!(as_note(&parse_clickhouse_replicas(&Vec::new())).contains("No replicated table"));
        assert!(CLICKHOUSE_SQL.contains("system.replicas") && CLICKHOUSE_SQL.contains("LIMIT 200"));
    }

    // ---- the section as a whole ----

    #[test]
    fn engines_without_replication_tablex_reads_have_no_section() {
        for family in [Family::Db2, Family::Firebird, Family::OpenGauss] {
            let mut session = Fake::default();
            assert_eq!(read(family, &mut session, &mut ReplProbe::default(), None), Replication::Hidden, "{family:?}");
            assert!(session.asked.is_empty(), "{family:?} asks nothing");
        }
    }

    #[test]
    fn a_failing_replication_read_never_fails_the_sample() {
        use super::super::engine::{Clock, Probe};
        struct Server;
        impl DashSession for Server {
            fn rows(&mut self, sql: &str) -> Result<TextRows, ReadError> {
                if sql.contains("SELECT a.active") {
                    return Ok(rows(&[&["1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "11", "12", "13", "14", "15"]]));
                }
                Err(ReadError::Failed("boom".into()))
            }
            fn redis_info(&mut self) -> Result<String, ReadError> {
                Ok(String::new())
            }
            fn server_status(&mut self) -> Result<Value, ReadError> {
                Ok(Value::Null)
            }
        }
        let clock: Clock = std::sync::Arc::new(|| 1.0);
        let sample = Family::Postgres.sample(&mut Server, &mut Probe::default(), &clock).expect("the counters were read");
        assert!(as_note(&sample.repl).contains("boom"), "{:?}", sample.repl);
        assert!(sample.raw.values.iter().all(|(key, _)| *key != LAG_KEY));
    }

    #[test]
    fn the_worst_lag_is_a_reading_of_the_sample_and_a_point_of_its_history() {
        let raw = Raw { at: 10.0, values: vec![(LAG_KEY, 3.5)] };
        assert_eq!(lag_point(&raw), vec![Some(3.5)]);
        assert_eq!(lag_point(&Raw { at: 11.0, values: Vec::new() }), vec![None], "a server with no lag is a gap");
        assert_eq!(Replication::Status(Status { lag: Some(2.0), ..Status::default() }).lag(), Some(2.0));
        assert_eq!(Replication::Note("x".into()).lag(), None);
    }
}
