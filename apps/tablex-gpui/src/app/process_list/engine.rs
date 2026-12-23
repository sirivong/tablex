//! What each kind of server offers for its running sessions, as data (no window): the query that lists them, the columns of the list,
//! how a row of that query becomes a [`ProcessRow`], and the statements that cancel a query or end a session.
//!
//! A kind is one [`ProcessEngine`]; a server without one has no Process List. MongoDB (`$currentOp` / `killOp`) and Redis
//! (`CLIENT LIST` / `CLIENT KILL`) are one more entry each: a list command, a parser and the actions. Their `list` and the statements
//! of their actions are commands (a JSON document, a Redis command line) that the tab's session of that kind sends; what the
//! session answers is one row per operation or client, whose first cell is the document or the line the parser reads.
//!
//! Not here: SQLite and DuckDB (they run inside this app: there is no other session to list or end).
//!
//! **Nothing typed or read from the server is spliced into SQL as text.** A session id is parsed as an unsigned integer and printed
//! as one; the only text a statement carries (ClickHouse's `query_id`) goes through the dialect's string-literal quoting.

use std::collections::HashMap;

use gpui::SharedString;

use crate::connections::{ConnectionKind, SavedConnection};
use engine_connect::preset::Quirk;
use crate::sql_account::catalog::TextRows;
use crate::sql_ddl::{dialect_for, literal};

/// What a statement acts on, as the server named it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) enum Target {
    /// A numeric session id (a PostgreSQL pid, a MySQL / MariaDB connection id).
    Number(u64),
    /// A textual id (a ClickHouse `query_id`).
    Text(String),
}

impl Target {
    /// What identifies the row between two reads of the list.
    pub(in crate::app) fn key(&self) -> String {
        match self {
            Self::Number(number) => number.to_string(),
            Self::Text(text) => text.clone(),
        }
    }
}

/// One column of the list.
pub(in crate::app) struct Column {
    pub(in crate::app) title: &'static str,
    pub(in crate::app) width: f32,
    pub(in crate::app) right: bool,
}

/// The default width of the Query column: the statement is what the user reads the list for.
const QUERY_WIDTH: f32 = 640.0;

/// The Blocked by column: the ids a session waits on, and "blocks N" for one that others wait on.
const BLOCKED_BY_WIDTH: f32 = 130.0;

const fn column(title: &'static str, width: f32) -> Column {
    Column { title, width, right: false }
}

const fn number(title: &'static str, width: f32) -> Column {
    Column { title, width, right: true }
}

/// What the two buttons do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum ActionKind {
    /// Stops the statement a session is running; the session stays.
    Cancel,
    /// Ends the session (its connection).
    Kill,
}

/// One action a server has.
pub(in crate::app) struct Action {
    /// The button and the dialog's title.
    pub(in crate::app) label: &'static str,
    /// The dialog's question.
    pub(in crate::app) question: &'static str,
    /// The statement for `target`; `None` when the target is not the kind of id the statement takes.
    statement: fn(&Target) -> Option<String>,
}

impl Action {
    pub(in crate::app) fn statement(&self, target: &Target) -> Option<String> {
        (self.statement)(target)
    }
}

/// One row of the list.
pub(in crate::app) struct ProcessRow {
    pub(in crate::app) target: Target,
    /// One text per column of the engine, in order.
    pub(in crate::app) cells: Vec<SharedString>,
    /// "PID 42 · app" or the like: how the dialog names the row.
    pub(in crate::app) summary: String,
    /// The statement the session runs, on one line.
    pub(in crate::app) query: SharedString,
    /// Waiting for a request: hidden by Hide idle.
    pub(in crate::app) idle: bool,
    /// Running no statement (idle, idle in a transaction, sleeping): a cancel has nothing to stop, only ending it frees its locks.
    pub(in crate::app) resting: bool,
    /// The sessions this one waits on, as the server named them (never itself, never twice).
    pub(in crate::app) blocked_by: Vec<u64>,
    /// How many sessions wait on this one.
    pub(in crate::app) blocks: usize,
    /// Some of what it waits on is a metadata lock.
    metadata_wait: bool,
    /// What the server says instead of a session when the wait is on something that is not one (SQL Server's orphaned transaction).
    wait_note: Option<String>,
    /// The session this list is read through: cancelling or ending it would end the list.
    pub(in crate::app) own: bool,
    /// How long it has been at it (the order of the list).
    seconds: f64,
    /// User, database and query, lower-cased, for the filter.
    haystack: String,
}

impl ProcessRow {
    pub(in crate::app) fn key(&self) -> String {
        self.target.key()
    }

    /// The numeric session id; `None` for a row that is a query (ClickHouse).
    pub(in crate::app) fn id(&self) -> Option<u64> {
        match self.target {
            Target::Number(id) => Some(id),
            Target::Text(_) => None,
        }
    }

    /// It waits on another session.
    pub(in crate::app) fn waiting(&self) -> bool {
        !self.blocked_by.is_empty()
    }

    /// Part of a blocking chain: it waits, or something waits on it.
    pub(in crate::app) fn involved(&self) -> bool {
        self.waiting() || self.blocks > 0
    }

    /// The filter's `needle` (lower-cased) is in the user, the database or the query.
    pub(in crate::app) fn matches(&self, needle: &str) -> bool {
        needle.is_empty() || self.haystack.contains(needle)
    }
}

/// The longest query kept for the list and the filter (a statement can be megabytes).
const QUERY_LIMIT: usize = 600;

/// Everything a parser knows about a row, before it is checked and shaped.
struct Parts<'a> {
    target: Target,
    cells: Vec<String>,
    summary: String,
    user: &'a str,
    database: &'a str,
    query: &'a str,
    idle: bool,
    resting: bool,
    blocked_by: Vec<u64>,
    wait_note: Option<String>,
    own: bool,
    seconds: f64,
}

impl Parts<'_> {
    fn build(self, id_column: usize, query_column: usize) -> ProcessRow {
        let query = crate::script_run::one_line(self.query, QUERY_LIMIT);
        let mut cells = self.cells;
        if self.own {
            cells[id_column].push_str(tstatic!("process_list.this_app"));
        }
        cells[query_column] = query.clone();
        let haystack = format!("{}\u{1}{}\u{1}{}", self.user, self.database, query).to_lowercase();
        let mut blocked_by = Vec::new();
        for blocker in self.blocked_by {
            if self.target != Target::Number(blocker) && !blocked_by.contains(&blocker) {
                blocked_by.push(blocker);
            }
        }
        ProcessRow {
            target: self.target,
            cells: cells.into_iter().map(SharedString::from).collect(),
            summary: self.summary,
            query: query.into(),
            idle: self.idle,
            resting: self.resting,
            blocked_by,
            blocks: 0,
            metadata_wait: false,
            wait_note: self.wait_note,
            own: self.own,
            seconds: self.seconds,
            haystack,
        }
    }
}

/// A row of the server's answer, by position.
struct Fields<'a>(&'a [Option<String>]);

impl<'a> Fields<'a> {
    fn text(&self, at: usize) -> Result<&'a str, String> {
        self.0.get(at).map(|cell| cell.as_deref().unwrap_or("")).ok_or_else(|| t!("process_list.the_server_s_answer_has_no_column", p1 = at + 1).into_owned())
    }

    fn id(&self, at: usize) -> Result<u64, String> {
        let text = self.text(at)?;
        text.trim().parse().map_err(|_| t!("process_list.is_not_a_session_id", text = text).into_owned())
    }

    /// A comma separated list of session ids (empty: none).
    fn ids(&self, at: usize) -> Result<Vec<u64>, String> {
        let text = self.text(at)?;
        text.split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(|part| part.parse().map_err(|_| t!("process_list.is_not_a_session_id", text = text).into_owned()))
            .collect()
    }

    fn flag(&self, at: usize) -> Result<bool, String> {
        Ok(matches!(self.text(at)?.trim(), "true" | "1" | "t"))
    }

    fn seconds(&self, at: usize) -> Result<f64, String> {
        let text = self.text(at)?.trim();
        if text.is_empty() {
            return Ok(0.0);
        }
        text.parse::<f64>().map(|seconds| if seconds.is_finite() { seconds.max(0.0) } else { 0.0 }).map_err(|_| t!("process_list.is_not_a_duration", text = text).into_owned())
    }
}

fn duration_text(seconds: f64) -> String {
    // A finite but huge number from the server (`from_secs_f64` panics past `u64::MAX` seconds) is the longest there is.
    crate::script_run::format_duration(std::time::Duration::try_from_secs_f64(seconds).unwrap_or(std::time::Duration::MAX))
}

/// What a server gives to read the locks of one session.
pub(in crate::app) struct Locks {
    /// Asked once per tab; its answer, as a number (see [`parse_version`]), is what `statement` is given.
    pub(in crate::app) version: Option<&'static str>,
    statement: fn(&Target, u32) -> Option<String>,
    /// Only the locks that are part of a wait are listed (the pane says so).
    partial: fn(u32) -> bool,
}

impl Locks {
    pub(in crate::app) fn statement(&self, target: &Target, version: u32) -> Option<String> {
        (self.statement)(target, version)
    }

    pub(in crate::app) fn partial(&self, version: u32) -> bool {
        (self.partial)(version)
    }
}

/// The columns of every lock statement, in this order: what it is, on what, in which mode, granted or waiting, the detail (a
/// transaction, a database, the key), and since when it waits. The titles are English here, like the engine columns', and go through `pl`.
pub(in crate::app) const LOCK_COLUMNS: [(&str, f32); 6] =
    [("Lock type", 120.0), ("Object", 280.0), ("Mode", 150.0), ("Granted", 90.0), ("Details", 200.0), ("Waiting since", 150.0)];

/// The most locks of one session the pane reads (a session can hold a lock on every row it touched).
const LOCKS_LIMIT: usize = 200;

/// A server version as one number, `major * 10000 + minor * 100 + patch` ("8.0.35" is 80035; "11.4.2-MariaDB" is 110402). A plain
/// number is PostgreSQL's `server_version_num` (170002), already in that form. Unreadable text is 0.
pub(in crate::app) fn parse_version(text: &str) -> u32 {
    let text = text.trim();
    if !text.contains('.') {
        return text.parse().unwrap_or(0);
    }
    let mut parts = text.split('.').map(|part| part.chars().take_while(char::is_ascii_digit).collect::<String>().parse::<u32>().unwrap_or(0));
    let (major, minor, patch) = (parts.next().unwrap_or(0), parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    major.saturating_mul(10_000).saturating_add(minor.min(99) * 100).saturating_add(patch.min(99))
}

/// A kind of server that has a Process List.
pub(in crate::app) struct ProcessEngine {
    pub(in crate::app) label: &'static str,
    /// Sent as it is on the tab's own session.
    pub(in crate::app) list: &'static str,
    pub(in crate::app) columns: &'static [Column],
    parse: fn(&Fields) -> Result<ProcessRow, String>,
    pub(in crate::app) cancel: Option<Action>,
    pub(in crate::app) kill: Option<Action>,
    /// The cell of the Blocked by column; `None`: the server has no blockers to show (the blocking tree is not offered).
    pub(in crate::app) blocked_column: Option<usize>,
    /// For a server whose list does not say who blocks whom: the statements that do, tried in order after the list. The first that
    /// answers wins and is kept for the tab (a server has the views of one of them).
    pub(in crate::app) waits: &'static [&'static str],
    pub(in crate::app) locks: Option<Locks>,
}

impl ProcessEngine {
    pub(in crate::app) fn of(kind: ConnectionKind) -> Option<&'static Self> {
        match kind {
            ConnectionKind::Postgres => Some(&POSTGRES),
            ConnectionKind::Mysql => Some(&MYSQL),
            ConnectionKind::Mariadb => Some(&MARIADB),
            ConnectionKind::Clickhouse => Some(&CLICKHOUSE),
            ConnectionKind::Mssql => Some(&MSSQL),
            ConnectionKind::Oracle => Some(&ORACLE),
            ConnectionKind::Mongodb => Some(&MONGO),
            ConnectionKind::Redis => Some(&REDIS),
            ConnectionKind::Db2 => Some(&DB2),
            ConnectionKind::Firebird => Some(&FIREBIRD),
            ConnectionKind::Trino => Some(&TRINO),
            // N/A: no list of running statements that CQL reads on every version (`system_views.clients` is Cassandra 4 and later and lists
            // connections, not statements), and no statement that stops one.
            // N/A: Elasticsearch and OpenSearch list their running tasks as nested JSON (`GET _tasks`), not as rows of sessions, and a task
            // is stopped by a request of its own (`POST _tasks/<id>/_cancel`).
            // N/A: DynamoDB is a service with no sessions of clients.
            ConnectionKind::Sqlite | ConnectionKind::Duckdb | ConnectionKind::Cassandra | ConnectionKind::Elasticsearch | ConnectionKind::Kafka | ConnectionKind::Nats | ConnectionKind::Dynamodb => None,
        }
    }

    /// The engine of a saved connection: the one of its kind, or of the database on top of the kind (a preset) when that one has its own
    /// catalog. A preset that has no session list at all turns the Process List off.
    pub(in crate::app) fn for_connection(saved: &SavedConnection) -> Option<&'static Self> {
        if saved.has_quirk(Quirk::NoProcessList) {
            return None;
        }
        match saved.preset.map(|preset| preset.id) {
            Some("tidb") => Some(&TIDB),
            Some("opengauss") => Some(&OPEN_GAUSS),
            // FerretDB has no `$currentOp`.
            Some("ferretdb") => None,
            // A cluster's clients are told apart by their node: a column of its own.
            _ if saved.kind == ConnectionKind::Redis && crate::connections::redis_mode_of_uri(&saved.uri) == Some("cluster") => Some(&REDIS_CLUSTER),
            _ => Self::of(saved.kind),
        }
    }

    pub(in crate::app) fn action(&self, kind: ActionKind) -> Option<&Action> {
        match kind {
            ActionKind::Cancel => self.cancel.as_ref(),
            ActionKind::Kill => self.kill.as_ref(),
        }
    }

    /// The server says who blocks whom (the Blocked by column, the blocking tree and Kill Blocker are offered).
    pub(in crate::app) fn blocking(&self) -> bool {
        self.blocked_column.is_some()
    }

    /// The rows of the server's answer: the sessions running something first, the longest at it first.
    pub(in crate::app) fn rows(&self, answer: &TextRows) -> Result<Vec<ProcessRow>, String> {
        let mut rows = answer.iter().map(|row| (self.parse)(&Fields(row))).collect::<Result<Vec<_>, _>>()?;
        rows.sort_by(|a, b| a.idle.cmp(&b.idle).then(b.seconds.total_cmp(&a.seconds)).then_with(|| a.key().cmp(&b.key())));
        self.link(&mut rows);
        Ok(rows)
    }

    /// The answer of a `waits` statement: seven columns (waiting session, blocking session, seconds, object, index, lock type, and
    /// `row` or `metadata`). A session that waits on itself (a metadata lock the server lists both ways) is not its own blocker.
    pub(in crate::app) fn apply_waits(&self, rows: &mut [ProcessRow], answer: &TextRows) -> Result<(), String> {
        let index: HashMap<u64, usize> = rows.iter().enumerate().filter_map(|(at, row)| row.id().map(|id| (id, at))).collect();
        for waiting in answer {
            let fields = Fields(waiting);
            let (waiter, blocker, metadata) = (fields.id(0)?, fields.id(1)?, fields.text(6)?.trim() == "metadata");
            if let (true, Some(at)) = (waiter != blocker, index.get(&waiter)) {
                let row = &mut rows[*at];
                if !row.blocked_by.contains(&blocker) {
                    row.blocked_by.push(blocker);
                }
                row.metadata_wait |= metadata;
            }
        }
        self.link(rows);
        Ok(())
    }

    /// Counts how many sessions wait on each and writes the Blocked by cell: the sessions it waits on, and "blocks N". It starts from
    /// the rows' `blocked_by` every time, so it can run again once the waits are known.
    fn link(&self, rows: &mut [ProcessRow]) {
        let Some(column) = self.blocked_column else { return };
        let mut waiters: HashMap<u64, usize> = HashMap::new();
        for blocker in rows.iter().flat_map(|row| row.blocked_by.iter()) {
            *waiters.entry(*blocker).or_default() += 1;
        }
        for row in rows {
            row.blocks = row.id().and_then(|id| waiters.get(&id).copied()).unwrap_or(0);
            let mut text = String::new();
            if row.waiting() {
                text = row.blocked_by.iter().map(u64::to_string).collect::<Vec<_>>().join(", ");
                if row.metadata_wait {
                    text.push_str(&format!(" ({})", t!("process_list.metadata_lock")));
                }
            } else if let Some(note) = &row.wait_note {
                text.clone_from(note);
            }
            if row.blocks > 0 {
                if !text.is_empty() {
                    text.push_str(" \u{00B7} ");
                }
                text.push_str(&t!("process_list.blocks_n", count = row.blocks));
            }
            row.cells[column] = text.into();
        }
    }
}

/// A blocker always stays (often it is idle in a transaction, and the reason the others wait); the others pass Hide idle and the filter.
fn passes(row: &ProcessRow, hide_idle: bool, needle: &str) -> bool {
    row.blocks > 0 || (!(hide_idle && row.idle) && row.matches(needle))
}

/// The rows to show: the idle ones only when `hide_idle` is off, and those that match the filter text; a blocker always.
pub(in crate::app) fn shown(rows: &[ProcessRow], hide_idle: bool, filter: &str) -> Vec<usize> {
    let needle = filter.trim().to_lowercase();
    rows.iter().enumerate().filter(|(_, row)| passes(row, hide_idle, &needle)).map(|(at, _)| at).collect()
}

/// The rows of the blocking tree, in the order they are drawn.
#[derive(Debug, Default, PartialEq, Eq)]
pub(in crate::app) struct Tree {
    /// Positions in the list: a session that blocks, then those waiting on it, under it.
    pub(in crate::app) order: Vec<usize>,
    /// How deep each of `order` is (a head blocker is 0).
    pub(in crate::app) depths: Vec<u16>,
    /// Some sessions wait on each other: a deadlock in progress.
    pub(in crate::app) cycle: bool,
}

/// Only the sessions that are part of a blocking chain, depth first: the head blockers are the roots and the sessions waiting on a
/// session are under it. A session that waits on two is under the first it is reached from. The sessions left when the roots are
/// done wait on each other (a cycle), so they are walked from the first of them. A waiting row hidden by Hide idle or the filter
/// leaves the tree (its own waiters stay under their blocker's depth); a blocker does not.
pub(in crate::app) fn blocking_tree(rows: &[ProcessRow], hide_idle: bool, filter: &str) -> Tree {
    let needle = filter.trim().to_lowercase();
    let index: HashMap<u64, usize> = rows.iter().enumerate().filter_map(|(at, row)| row.id().map(|id| (id, at))).collect();
    let mut under: Vec<Vec<usize>> = vec![Vec::new(); rows.len()];
    let mut roots = Vec::new();
    for (at, row) in rows.iter().enumerate().filter(|(_, row)| row.involved()) {
        let mut blockers = row.blocked_by.iter().filter_map(|id| index.get(id).copied()).peekable();
        if blockers.peek().is_none() {
            roots.push(at);
        }
        for blocker in blockers {
            under[blocker].push(at);
        }
    }
    let mut tree = Tree::default();
    let mut seen = vec![false; rows.len()];
    let walk = |start: usize, seen: &mut [bool], tree: &mut Tree| {
        let mut stack = vec![(start, 0u16)];
        while let Some((at, depth)) = stack.pop() {
            if std::mem::replace(&mut seen[at], true) {
                continue;
            }
            if passes(&rows[at], hide_idle, &needle) {
                tree.order.push(at);
                tree.depths.push(depth);
            }
            stack.extend(under[at].iter().rev().filter(|child| !seen[**child]).map(|child| (*child, depth.saturating_add(1))));
        }
    };
    for root in roots {
        walk(root, &mut seen, &mut tree);
    }
    for at in (0..rows.len()).filter(|at| rows[*at].involved()) {
        if !seen[at] {
            tree.cycle = true;
            walk(at, &mut seen, &mut tree);
        }
    }
    tree
}

/// Where a waiting session's wait ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum Head {
    /// The session waits on nobody.
    None,
    /// The session at this position blocks and waits on nobody: the one to end.
    Row(usize),
    /// The chain comes back to a session in it: they wait on each other, and the server ends one of them.
    Cycle,
    /// The chain ends at a session the list does not have (no privilege to see it, or not a client session).
    Unlisted,
}

/// The head blocker of the session at `at`: follows the first listed blocker until a session waits on nobody.
pub(in crate::app) fn head_blocker(rows: &[ProcessRow], at: usize) -> Head {
    let Some(row) = rows.get(at).filter(|row| row.waiting()) else { return Head::None };
    let (mut current, mut walked) = (row, vec![at]);
    loop {
        let next = current.blocked_by.iter().find_map(|id| rows.iter().position(|row| row.id() == Some(*id)));
        match next {
            None => return Head::Unlisted,
            Some(next) if walked.contains(&next) => return Head::Cycle,
            Some(next) => {
                walked.push(next);
                current = &rows[next];
                if !current.waiting() {
                    return Head::Row(next);
                }
            }
        }
    }
}

// ---- PostgreSQL ---------------------------------------------------------------------------------------------------------------------------

/// `pg_stat_activity` of the client backends (the server's own workers are not sessions to kill). Every column is text, so what is
/// shown is what the server says; the duration is seconds since the statement began, computed by the server.
const POSTGRES_LIST: &str = "SELECT pid::text, COALESCE(usename::text, ''), COALESCE(datname::text, ''), COALESCE(application_name, ''), \
     COALESCE(client_addr::text, ''), COALESCE(state, ''), COALESCE(wait_event_type, ''), COALESCE(wait_event, ''), \
     COALESCE(to_char(backend_start, 'YYYY-MM-DD HH24:MI:SS'), ''), COALESCE(to_char(xact_start, 'YYYY-MM-DD HH24:MI:SS'), ''), \
     COALESCE(to_char(query_start, 'YYYY-MM-DD HH24:MI:SS'), ''), \
     COALESCE(round(EXTRACT(EPOCH FROM (clock_timestamp() - query_start))::numeric, 3)::text, ''), \
     (pid = pg_backend_pid())::text, COALESCE(query, ''), \
     CASE WHEN wait_event_type = 'Lock' THEN array_to_string(pg_blocking_pids(pid), ',') ELSE '' END \
     FROM pg_catalog.pg_stat_activity WHERE backend_type = 'client backend' ORDER BY pid";

/// The ones that say most come first (a narrow window shows PID to Query); the rest follow.
static POSTGRES_COLUMNS: [Column; 13] = [
    number("PID", 150.0),
    column("User", 110.0),
    column("Database", 120.0),
    column("State", 100.0),
    number("Duration", 90.0),
    column("Blocked by", BLOCKED_BY_WIDTH),
    column("Query", QUERY_WIDTH),
    column("Application", 130.0),
    column("Client", 110.0),
    column("Wait", 160.0),
    column("Backend start", 150.0),
    column("Transaction start", 150.0),
    column("Query start", 150.0),
];

fn postgres_row(row: &Fields) -> Result<ProcessRow, String> {
    let pid = row.id(0)?;
    let (user, database, state) = (row.text(1)?, row.text(2)?, row.text(5)?);
    let (wait_type, wait_event) = (row.text(6)?, row.text(7)?);
    let seconds = row.seconds(11)?;
    let wait = match (wait_type, wait_event) {
        ("", "") => String::new(),
        (kind, "") => kind.to_owned(),
        (kind, event) => format!("{kind}: {event}"),
    };
    let cells = vec![
        pid.to_string(),
        user.to_owned(),
        database.to_owned(),
        state.to_owned(),
        if row.text(10)?.is_empty() { String::new() } else { duration_text(seconds) },
        String::new(),
        String::new(),
        row.text(3)?.to_owned(),
        row.text(4)?.to_owned(),
        wait,
        row.text(8)?.to_owned(),
        row.text(9)?.to_owned(),
        row.text(10)?.to_owned(),
    ];
    Ok(Parts {
        target: Target::Number(pid),
        cells,
        summary: t!("process_list.pid", p1 = if user.is_empty() { t!("process_list.no_user").into_owned() } else { user.to_owned() }, pid = pid).into_owned(),
        user,
        database,
        query: row.text(13)?,
        idle: state == "idle",
        resting: state.starts_with("idle"),
        blocked_by: row.ids(14)?,
        wait_note: None,
        own: row.flag(12)?,
        seconds,
    }
    .build(0, 6))
}

/// The locks of one backend. `pg_locks` is the lock manager's table: a lock not granted is the one the session waits on. A relation
/// in another database prints its OID (the cast gives the name only in the current one). `waitstart` is new in 14.
fn postgres_locks(target: &Target, version: u32) -> Option<String> {
    let Target::Number(pid) = target else { return None };
    let waitstart = if version >= 140_000 { "COALESCE(to_char(l.waitstart, 'YYYY-MM-DD HH24:MI:SS'), '')" } else { "''" };
    Some(format!(
        "SELECT l.locktype, COALESCE(CASE WHEN l.relation IS NOT NULL THEN l.relation::regclass::text END, ''), l.mode, l.granted::text, \
         COALESCE(l.transactionid::text, l.virtualxid, ''), {waitstart} FROM pg_catalog.pg_locks l WHERE l.pid = {pid} \
         ORDER BY l.granted, l.locktype LIMIT {LOCKS_LIMIT}"
    ))
}

fn postgres_cancel(target: &Target) -> Option<String> {
    match target {
        Target::Number(pid) => Some(format!("SELECT pg_cancel_backend({pid})")),
        Target::Text(_) => None,
    }
}

fn postgres_kill(target: &Target) -> Option<String> {
    match target {
        Target::Number(pid) => Some(format!("SELECT pg_terminate_backend({pid})")),
        Target::Text(_) => None,
    }
}

static POSTGRES: ProcessEngine = ProcessEngine {
    label: "PostgreSQL",
    list: POSTGRES_LIST,
    columns: &POSTGRES_COLUMNS,
    parse: postgres_row,
    cancel: Some(Action { label: "Cancel Query", question: "Cancel this query?", statement: postgres_cancel }),
    kill: Some(Action { label: "Kill Session", question: "Kill this session?", statement: postgres_kill }),
    blocked_column: Some(5),
    waits: &[],
    locks: Some(Locks { version: Some("SHOW server_version_num"), statement: postgres_locks, partial: |_| false }),
};

/// [`POSTGRES_LIST`] for openGauss, in the same fifteen columns. Its `pg_stat_activity` has no `backend_type` (its own threads are the rows
/// with no client port; a client over a Unix socket has -1), no wait event (a session `waiting` for a lock says `Lock`) and there is no
/// `pg_blocking_pids`: the blockers of a waiting session are the other sessions that hold a granted lock on what it waits for.
const OPEN_GAUSS_LIST: &str = "SELECT a.pid::text, COALESCE(a.usename::text, ''), COALESCE(a.datname::text, ''), COALESCE(a.application_name, ''), \
     COALESCE(a.client_addr::text, ''), COALESCE(a.state, ''), CASE WHEN a.waiting THEN 'Lock' ELSE '' END, '', \
     COALESCE(to_char(a.backend_start, 'YYYY-MM-DD HH24:MI:SS'), ''), COALESCE(to_char(a.xact_start, 'YYYY-MM-DD HH24:MI:SS'), ''), \
     COALESCE(to_char(a.query_start, 'YYYY-MM-DD HH24:MI:SS'), ''), \
     COALESCE(round(EXTRACT(EPOCH FROM (clock_timestamp() - a.query_start))::numeric, 3)::text, ''), \
     (a.pid = pg_backend_pid())::text, COALESCE(a.query, ''), \
     CASE WHEN a.waiting THEN COALESCE((SELECT array_to_string(array_agg(DISTINCT h.pid), ',') \
     FROM pg_catalog.pg_locks w JOIN pg_catalog.pg_locks h ON h.locktype = w.locktype AND h.pid <> w.pid AND h.granted \
     AND h.database IS NOT DISTINCT FROM w.database AND h.relation IS NOT DISTINCT FROM w.relation AND h.page IS NOT DISTINCT FROM w.page \
     AND h.tuple IS NOT DISTINCT FROM w.tuple AND h.transactionid IS NOT DISTINCT FROM w.transactionid \
     AND h.classid IS NOT DISTINCT FROM w.classid AND h.objid IS NOT DISTINCT FROM w.objid AND h.objsubid IS NOT DISTINCT FROM w.objsubid \
     AND h.virtualxid IS NOT DISTINCT FROM w.virtualxid WHERE w.pid = a.pid AND NOT w.granted), '') ELSE '' END \
     FROM pg_catalog.pg_stat_activity a WHERE a.client_port IS NOT NULL ORDER BY a.pid";

static OPEN_GAUSS: ProcessEngine = ProcessEngine {
    label: "openGauss",
    list: OPEN_GAUSS_LIST,
    columns: &POSTGRES_COLUMNS,
    parse: postgres_row,
    cancel: Some(Action { label: "Cancel Query", question: "Cancel this query?", statement: postgres_cancel }),
    kill: Some(Action { label: "Kill Session", question: "Kill this session?", statement: postgres_kill }),
    blocked_column: Some(5),
    waits: &[],
    locks: Some(Locks { version: Some("SHOW server_version_num"), statement: postgres_locks, partial: |_| false }),
};

// ---- MySQL and MariaDB ----------------------------------------------------------------------------------------------------------------

/// `information_schema.PROCESSLIST`. An account without the PROCESS privilege sees only its own sessions.
const MYSQL_LIST: &str = "SELECT CAST(ID AS CHAR), COALESCE(USER, ''), COALESCE(HOST, ''), COALESCE(DB, ''), COALESCE(COMMAND, ''), \
     CAST(COALESCE(TIME, 0) AS CHAR), COALESCE(STATE, ''), COALESCE(INFO, ''), CAST(ID = CONNECTION_ID() AS CHAR) \
     FROM information_schema.PROCESSLIST ORDER BY ID";

static MYSQL_COLUMNS: [Column; 9] = [
    number("ID", 150.0),
    column("User", 110.0),
    column("Database", 120.0),
    column("Command", 90.0),
    column("State", 140.0),
    number("Time", 90.0),
    column("Blocked by", BLOCKED_BY_WIDTH),
    column("Query", QUERY_WIDTH),
    column("Host", 150.0),
];

/// Who waits on whom, as seven text columns (see [`ProcessEngine::apply_waits`]), from the `sys` schema, which has the same views on
/// 5.7 and 8.0: InnoDB row locks, and metadata locks (a DDL waiting on a transaction that read the table). Without `sys`, the lock
/// tables of the server: 8.0 has `performance_schema.data_lock_waits`, 5.7 `information_schema.INNODB_LOCK_WAITS`. All of them
/// need the PROCESS privilege.
const MYSQL_WAITS_SYS: &str = "SELECT CAST(waiting_pid AS CHAR), CAST(blocking_pid AS CHAR), CAST(wait_age_secs AS CHAR), locked_table, \
     COALESCE(locked_index, ''), locked_type, 'row' FROM sys.innodb_lock_waits \
     UNION ALL SELECT CAST(waiting_pid AS CHAR), CAST(blocking_pid AS CHAR), CAST(waiting_query_secs AS CHAR), \
     CONCAT(object_schema, '.', object_name), '', waiting_lock_type, 'metadata' FROM sys.schema_table_lock_waits";

const MYSQL_WAITS_PERFORMANCE_SCHEMA: &str = "SELECT CAST(r.trx_mysql_thread_id AS CHAR), CAST(b.trx_mysql_thread_id AS CHAR), \
     CAST(TIMESTAMPDIFF(SECOND, r.trx_wait_started, NOW()) AS CHAR), CONCAT(l.OBJECT_SCHEMA, '.', l.OBJECT_NAME), COALESCE(l.INDEX_NAME, ''), \
     l.LOCK_TYPE, 'row' FROM performance_schema.data_lock_waits w \
     JOIN information_schema.INNODB_TRX r ON r.trx_id = w.REQUESTING_ENGINE_TRANSACTION_ID \
     JOIN information_schema.INNODB_TRX b ON b.trx_id = w.BLOCKING_ENGINE_TRANSACTION_ID \
     JOIN performance_schema.data_locks l ON l.ENGINE_LOCK_ID = w.REQUESTING_ENGINE_LOCK_ID";

/// MariaDB and MySQL 5.7: the InnoDB tables of `information_schema` (row locks only).
const INNODB_WAITS: &str = "SELECT CAST(r.trx_mysql_thread_id AS CHAR), CAST(b.trx_mysql_thread_id AS CHAR), \
     CAST(TIMESTAMPDIFF(SECOND, r.trx_wait_started, NOW()) AS CHAR), l.lock_table, COALESCE(l.lock_index, ''), l.lock_type, 'row' \
     FROM information_schema.INNODB_LOCK_WAITS w JOIN information_schema.INNODB_TRX r ON r.trx_id = w.requesting_trx_id \
     JOIN information_schema.INNODB_TRX b ON b.trx_id = w.blocking_trx_id JOIN information_schema.INNODB_LOCKS l ON l.lock_id = w.requested_lock_id";

/// The locks of a session on MySQL 8: `data_locks` of the server's thread of that connection.
const MYSQL_LOCKS: &str = "SELECT l.LOCK_TYPE, CONCAT_WS('.', l.OBJECT_SCHEMA, l.OBJECT_NAME, l.INDEX_NAME), l.LOCK_MODE, l.LOCK_STATUS, \
     COALESCE(l.LOCK_DATA, ''), '' FROM performance_schema.data_locks l \
     JOIN performance_schema.threads t ON t.THREAD_ID = l.THREAD_ID WHERE t.PROCESSLIST_ID = ";

/// MariaDB and MySQL 5.7: `INNODB_LOCKS` has only the locks that are part of a wait (the one waited for and the one in the way).
const INNODB_LOCKS: &str = "SELECT l.lock_type, CONCAT(l.lock_table, COALESCE(CONCAT(' ', l.lock_index), '')), l.lock_mode, \
     CASE WHEN l.lock_id IN (SELECT requested_lock_id FROM information_schema.INNODB_LOCK_WAITS) THEN 'WAITING' ELSE 'GRANTED' END, \
     COALESCE(l.lock_data, ''), '' FROM information_schema.INNODB_LOCKS l \
     JOIN information_schema.INNODB_TRX x ON x.trx_id = l.lock_trx_id WHERE x.trx_mysql_thread_id = ";

fn mysql_locks(target: &Target, version: u32) -> Option<String> {
    let Target::Number(id) = target else { return None };
    let head = if version >= 80_000 { MYSQL_LOCKS } else { INNODB_LOCKS };
    Some(format!("{head}{id} LIMIT {LOCKS_LIMIT}"))
}

fn mariadb_locks(target: &Target, _: u32) -> Option<String> {
    let Target::Number(id) = target else { return None };
    Some(format!("{INNODB_LOCKS}{id} LIMIT {LOCKS_LIMIT}"))
}

fn mysql_row(row: &Fields) -> Result<ProcessRow, String> {
    let id = row.id(0)?;
    let (user, database, command) = (row.text(1)?, row.text(3)?, row.text(4)?);
    let seconds = row.seconds(5)?;
    let cells = vec![
        id.to_string(),
        user.to_owned(),
        database.to_owned(),
        command.to_owned(),
        row.text(6)?.to_owned(),
        duration_text(seconds),
        String::new(),
        String::new(),
        row.text(2)?.to_owned(),
    ];
    Ok(Parts {
        target: Target::Number(id),
        cells,
        summary: t!("process_list.connection", p1 = if user.is_empty() { t!("process_list.no_user").into_owned() } else { user.to_owned() }, id = id).into_owned(),
        user,
        database,
        query: row.text(7)?,
        idle: command == "Sleep",
        resting: command == "Sleep",
        blocked_by: Vec::new(),
        wait_note: None,
        own: row.flag(8)?,
        seconds,
    }
    .build(0, 7))
}

fn mysql_cancel(target: &Target) -> Option<String> {
    match target {
        Target::Number(id) => Some(format!("KILL QUERY {id}")),
        Target::Text(_) => None,
    }
}

fn mysql_kill(target: &Target) -> Option<String> {
    match target {
        Target::Number(id) => Some(format!("KILL {id}")),
        Target::Text(_) => None,
    }
}

static MYSQL: ProcessEngine = ProcessEngine {
    label: "MySQL",
    list: MYSQL_LIST,
    columns: &MYSQL_COLUMNS,
    parse: mysql_row,
    cancel: Some(Action { label: "Cancel Query", question: "Cancel this query?", statement: mysql_cancel }),
    kill: Some(Action { label: "Kill Session", question: "Kill this connection?", statement: mysql_kill }),
    blocked_column: Some(6),
    waits: &[MYSQL_WAITS_SYS, MYSQL_WAITS_PERFORMANCE_SCHEMA, INNODB_WAITS],
    locks: Some(Locks { version: Some("SELECT CAST(@@version AS CHAR)"), statement: mysql_locks, partial: |version| version < 80_000 }),
};

/// MariaDB has no `data_locks` (and its `performance_schema` is off by default): the InnoDB tables of `information_schema`, row locks
/// only.
static MARIADB: ProcessEngine = ProcessEngine {
    label: "MariaDB",
    list: MYSQL_LIST,
    columns: &MYSQL_COLUMNS,
    parse: mysql_row,
    cancel: Some(Action { label: "Cancel Query", question: "Cancel this query?", statement: mysql_cancel }),
    kill: Some(Action { label: "Kill Session", question: "Kill this connection?", statement: mysql_kill }),
    blocked_column: Some(6),
    waits: &[INNODB_WAITS],
    locks: Some(Locks { version: None, statement: mariadb_locks, partial: |_| true }),
};

/// TiDB speaks the MySQL protocol and has the `PROCESSLIST` table, but neither `sys` nor `performance_schema.data_locks`. Who waits on whom
/// comes from its lock-wait table joined to the transactions' sessions (a transaction id is not a connection id), and a session's locks
/// are not listed. A wait is a row lock; the object is the table the key belongs to.
const TIDB_WAITS: &str = "SELECT CAST(r.SESSION_ID AS CHAR), CAST(b.SESSION_ID AS CHAR), CAST(ROUND(COALESCE(r.WAITING_TIME, 0)) AS CHAR), \
     COALESCE(CONCAT_WS('.', JSON_UNQUOTE(JSON_EXTRACT(w.KEY_INFO, '$.db_name')), JSON_UNQUOTE(JSON_EXTRACT(w.KEY_INFO, '$.table_name'))), ''), \
     '', 'row', 'row' FROM information_schema.DATA_LOCK_WAITS w \
     JOIN information_schema.TIDB_TRX r ON r.ID = w.TRX_ID JOIN information_schema.TIDB_TRX b ON b.ID = w.CURRENT_HOLDING_TRX_ID";

static TIDB: ProcessEngine = ProcessEngine {
    label: "TiDB",
    list: MYSQL_LIST,
    columns: &MYSQL_COLUMNS,
    parse: mysql_row,
    cancel: Some(Action { label: "Cancel Query", question: "Cancel this query?", statement: mysql_cancel }),
    kill: Some(Action { label: "Kill Session", question: "Kill this connection?", statement: mysql_kill }),
    blocked_column: Some(6),
    waits: &[TIDB_WAITS],
    locks: None,
};

// ---- ClickHouse -----------------------------------------------------------------------------------------------------------------------------

/// `system.processes`: the queries running now (ClickHouse has no session to list). `queryID()` is the id of this very query.
const CLICKHOUSE_LIST: &str = "SELECT query_id, user, toString(address), toString(round(elapsed, 3)), toString(read_rows), toString(memory_usage), \
     query, toString(query_id = queryID()) FROM system.processes ORDER BY elapsed DESC";

static CLICKHOUSE_COLUMNS: [Column; 7] = [
    column("Query ID", 290.0),
    column("User", 110.0),
    number("Elapsed", 90.0),
    column("Query", QUERY_WIDTH),
    column("Address", 150.0),
    number("Read rows", 100.0),
    number("Memory", 90.0),
];

fn clickhouse_row(row: &Fields) -> Result<ProcessRow, String> {
    let id = row.text(0)?;
    if id.is_empty() {
        return Err(t!("process_list.a_query_has_no_id").into_owned());
    }
    let user = row.text(1)?;
    let seconds = row.seconds(3)?;
    let rows: u64 = row.text(4)?.trim().parse().unwrap_or(0);
    let memory: u64 = row.text(5)?.trim().parse().unwrap_or(0);
    let cells = vec![
        id.to_owned(),
        user.to_owned(),
        duration_text(seconds),
        String::new(),
        row.text(2)?.to_owned(),
        rows.to_string(),
        crate::binary_value::format_size(usize::try_from(memory).unwrap_or(usize::MAX)),
        String::new(),
    ];
    Ok(Parts {
        target: Target::Text(id.to_owned()),
        cells,
        summary: t!("process_list.query", p1 = if user.is_empty() { t!("process_list.no_user").into_owned() } else { user.to_owned() }, id = id).into_owned(),
        user,
        database: "",
        query: row.text(6)?,
        idle: false,
        resting: false,
        blocked_by: Vec::new(),
        wait_note: None,
        own: row.flag(7)?,
        seconds,
    }
    .build(0, 3))
}

/// `KILL QUERY WHERE query_id = '…'`: the id is a string literal of the dialect, never text in the statement.
fn clickhouse_cancel(target: &Target) -> Option<String> {
    match target {
        Target::Text(id) => Some(format!("KILL QUERY WHERE query_id = {}", literal(dialect_for(ConnectionKind::Clickhouse)?, id))),
        Target::Number(_) => None,
    }
}

static CLICKHOUSE: ProcessEngine = ProcessEngine {
    label: "ClickHouse",
    list: CLICKHOUSE_LIST,
    columns: &CLICKHOUSE_COLUMNS,
    parse: clickhouse_row,
    cancel: Some(Action { label: "Cancel Query", question: "Cancel this query?", statement: clickhouse_cancel }),
    kill: None,
    // No row locks, and `system.processes` says nothing of who waits on whom.
    blocked_column: None,
    waits: &[],
    locks: None,
};

// ---- Trino ----------------------------------------------------------------------------------------------------------------------------------

/// `system.runtime.queries`: the queries of the cluster that are not over (Trino has no session to list: the client keeps its own).
/// The comment in front of the text is what tells the row of this very query (it has no id of its own to compare with).
const TRINO_LIST: &str = "/*tablex:process-list*/ SELECT query_id, \"user\", state, CAST(round(greatest(date_diff('millisecond', created, now()), 0) / 1000.0, 3) AS varchar), \
     COALESCE(source, ''), query, CAST(query LIKE '/*tablex:process-list*/%' AS varchar) \
     FROM system.runtime.queries WHERE state NOT IN ('FINISHED', 'FAILED') ORDER BY created";

static TRINO_COLUMNS: [Column; 6] = [
    column("Query ID", 290.0),
    column("User", 110.0),
    column("State", 100.0),
    number("Elapsed", 90.0),
    column("Application", 130.0),
    column("Query", QUERY_WIDTH),
];

fn trino_row(row: &Fields) -> Result<ProcessRow, String> {
    let id = row.text(0)?;
    if id.is_empty() {
        return Err(t!("process_list.a_query_has_no_id").into_owned());
    }
    let user = row.text(1)?;
    let seconds = row.seconds(3)?;
    let cells = vec![id.to_owned(), user.to_owned(), row.text(2)?.to_owned(), duration_text(seconds), row.text(4)?.to_owned(), String::new()];
    Ok(Parts {
        target: Target::Text(id.to_owned()),
        cells,
        summary: t!("process_list.query", p1 = if user.is_empty() { t!("process_list.no_user").into_owned() } else { user.to_owned() }, id = id).into_owned(),
        user,
        database: "",
        query: row.text(5)?,
        idle: false,
        resting: false,
        blocked_by: Vec::new(),
        wait_note: None,
        own: row.flag(6)?,
        seconds,
    }
    .build(0, 5))
}

/// `CALL system.runtime.kill_query(query_id => '…', message => '…')`: the id is a string literal of the dialect, never text in the statement.
fn trino_cancel(target: &Target) -> Option<String> {
    match target {
        Target::Text(id) => Some(format!(
            "CALL system.runtime.kill_query(query_id => {}, message => 'stopped from the process list of tablex')",
            literal(dialect_for(ConnectionKind::Trino)?, id)
        )),
        Target::Number(_) => None,
    }
}

static TRINO: ProcessEngine = ProcessEngine {
    label: "Trino",
    list: TRINO_LIST,
    columns: &TRINO_COLUMNS,
    parse: trino_row,
    cancel: Some(Action { label: "Cancel Query", question: "Cancel this query?", statement: trino_cancel }),
    kill: None,
    // The queries of the cluster say nothing of who waits on whom, and there are no locks to read.
    blocked_column: None,
    waits: &[],
    locks: None,
};

// ---- SQL Server ---------------------------------------------------------------------------------------------------------------------------

/// `sys.dm_exec_sessions` of the user sessions with the request each is running (`sys.dm_exec_requests`) and its text. Without the
/// VIEW SERVER STATE permission the server shows a login its own sessions only. `total_elapsed_time` is milliseconds.
const MSSQL_LIST: &str = "SELECT CAST(s.session_id AS varchar(10)), ISNULL(s.login_name, ''), ISNULL(DB_NAME(s.database_id), ''), ISNULL(s.status, ''), \
     ISNULL(s.host_name, ''), ISNULL(s.program_name, ''), ISNULL(r.wait_type, ''), CAST(ISNULL(r.total_elapsed_time, 0) / 1000.0 AS varchar(40)), \
     ISNULL(CONVERT(varchar(19), s.login_time, 120), ''), CAST(CASE WHEN s.session_id = @@SPID THEN 1 ELSE 0 END AS varchar(1)), ISNULL(t.text, ''), \
     CAST(ISNULL(r.blocking_session_id, 0) AS varchar(10)) \
     FROM sys.dm_exec_sessions s LEFT JOIN sys.dm_exec_requests r ON r.session_id = s.session_id \
     OUTER APPLY sys.dm_exec_sql_text(r.sql_handle) t WHERE s.is_user_process = 1 ORDER BY s.session_id";

static MSSQL_COLUMNS: [Column; 10] = [
    number("Session", 100.0),
    column("Login", 110.0),
    column("Database", 120.0),
    column("Status", 90.0),
    number("Elapsed", 90.0),
    column("Blocked by", BLOCKED_BY_WIDTH),
    column("Query", QUERY_WIDTH),
    column("Host", 130.0),
    column("Program", 150.0),
    column("Wait", 130.0),
];

fn mssql_row(row: &Fields) -> Result<ProcessRow, String> {
    let id = row.id(0)?;
    let (user, database, status) = (row.text(1)?, row.text(2)?, row.text(3)?);
    let seconds = row.seconds(7)?;
    let cells = vec![
        id.to_string(),
        user.to_owned(),
        database.to_owned(),
        status.to_owned(),
        if row.text(10)?.is_empty() { String::new() } else { duration_text(seconds) },
        String::new(),
        String::new(),
        row.text(4)?.to_owned(),
        row.text(5)?.to_owned(),
        row.text(6)?.to_owned(),
    ];
    // `blocking_session_id`: a session; 0 (none); or a negative number for what is not one: -2 an orphaned distributed transaction,
    // -3 a transaction in deferred recovery, -4 a latch the server cannot name. They are told, not followed.
    let blocker: i64 = row.text(11)?.trim().parse().map_err(|_| t!("process_list.is_not_a_session_id", text = row.text(11).unwrap_or("")).into_owned())?;
    let wait_note = match blocker {
        -2 => Some(t!("process_list.blocker_orphaned_transaction").into_owned()),
        -3 => Some(t!("process_list.blocker_deferred_recovery").into_owned()),
        -4 => Some(t!("process_list.blocker_latch").into_owned()),
        _ => None,
    };
    Ok(Parts {
        target: Target::Number(id),
        cells,
        summary: t!("process_list.session", p1 = if user.is_empty() { t!("process_list.no_user").into_owned() } else { user.to_owned() }, id = id).into_owned(),
        user,
        database,
        query: row.text(10)?,
        idle: status == "sleeping",
        resting: status == "sleeping",
        blocked_by: u64::try_from(blocker).ok().filter(|blocker| *blocker > 0).into_iter().collect(),
        wait_note,
        own: row.flag(9)?,
        seconds,
    }
    .build(0, 6))
}

/// The locks of one session: `sys.dm_tran_locks`, with how long a waiting one has waited (`sys.dm_os_waiting_tasks`) as the time it
/// began. Needs VIEW SERVER STATE (VIEW SERVER PERFORMANCE STATE from 2022).
fn mssql_locks(target: &Target, _: u32) -> Option<String> {
    let Target::Number(id) = target else { return None };
    Some(format!(
        "SELECT TOP {LOCKS_LIMIT} l.resource_type, CASE WHEN l.resource_type = 'OBJECT' THEN \
         ISNULL(OBJECT_SCHEMA_NAME(l.resource_associated_entity_id, l.resource_database_id) + '.' + \
         OBJECT_NAME(l.resource_associated_entity_id, l.resource_database_id), '') ELSE ISNULL(RTRIM(l.resource_description), '') END, \
         l.request_mode, l.request_status, ISNULL(DB_NAME(l.resource_database_id), ''), \
         ISNULL(CONVERT(varchar(19), DATEADD(SECOND, -CAST(w.wait_duration_ms / 1000 AS int), GETDATE()), 120), '') \
         FROM sys.dm_tran_locks l LEFT JOIN sys.dm_os_waiting_tasks w ON w.resource_address = l.lock_owner_address \
         WHERE l.request_session_id = {id} ORDER BY l.request_status DESC"
    ))
}

/// SQL Server has no statement to stop a running query from another session: `KILL` ends the session (and rolls its transaction back).
fn mssql_kill(target: &Target) -> Option<String> {
    match target {
        Target::Number(id) => Some(format!("KILL {id}")),
        Target::Text(_) => None,
    }
}

static MSSQL: ProcessEngine = ProcessEngine {
    label: "SQL Server",
    list: MSSQL_LIST,
    columns: &MSSQL_COLUMNS,
    parse: mssql_row,
    cancel: None,
    kill: Some(Action { label: "Kill Session", question: "Kill this session? Its open transaction is rolled back.", statement: mssql_kill }),
    blocked_column: Some(5),
    waits: &[],
    locks: Some(Locks { version: None, statement: mssql_locks, partial: |_| false }),
};

// ---- Oracle ---------------------------------------------------------------------------------------------------------------------------------

/// `v$session` of the user sessions with the statement each is running (`v$sql`). The id is `sid,serial#`, what `ALTER SYSTEM KILL
/// SESSION` and `CANCEL SQL` take. Reading the views needs `SELECT_CATALOG_ROLE` (or `SELECT` on `V_$SESSION` and `V_$SQL`).
/// `last_call_et` is the seconds since the session's last call began (what it has been running, for an active one).
const ORACLE_LIST: &str = "SELECT s.sid || ',' || s.serial#, s.username, s.status, TO_CHAR(s.last_call_et), s.machine, s.program, s.event, \
     CASE WHEN s.sid = SYS_CONTEXT('USERENV', 'SID') THEN '1' ELSE '0' END, q.sql_text \
     FROM v$session s LEFT JOIN v$sql q ON q.sql_id = s.sql_id AND q.child_number = s.sql_child_number \
     WHERE s.type = 'USER' ORDER BY s.sid";

static ORACLE_COLUMNS: [Column; 8] = [
    column("Session", 120.0),
    column("User", 110.0),
    column("Status", 90.0),
    number("Elapsed", 90.0),
    column("Query", QUERY_WIDTH),
    column("Machine", 130.0),
    column("Program", 150.0),
    column("Wait", 160.0),
];

fn oracle_row(row: &Fields) -> Result<ProcessRow, String> {
    let id = row.text(0)?;
    if oracle_session_id(id).is_none() {
        return Err(t!("process_list.is_not_a_session_id", text = id).into_owned());
    }
    let (user, status) = (row.text(1)?, row.text(2)?);
    let seconds = row.seconds(3)?;
    let cells = vec![
        id.to_owned(),
        user.to_owned(),
        status.to_owned(),
        if status == "ACTIVE" { duration_text(seconds) } else { String::new() },
        String::new(),
        row.text(4)?.to_owned(),
        row.text(5)?.to_owned(),
        row.text(6)?.to_owned(),
    ];
    Ok(Parts {
        target: Target::Text(id.to_owned()),
        cells,
        summary: t!("process_list.session", p1 = if user.is_empty() { t!("process_list.no_user").into_owned() } else { user.to_owned() }, id = id).into_owned(),
        user,
        database: "",
        query: row.text(8)?,
        idle: status == "INACTIVE",
        resting: status == "INACTIVE",
        blocked_by: Vec::new(),
        wait_note: None,
        own: row.flag(7)?,
        seconds,
    }
    .build(0, 4))
}

/// `sid,serial#`: two numbers, nothing else (the id goes into a string literal of the statement).
fn oracle_session_id(id: &str) -> Option<&str> {
    let (sid, serial) = id.split_once(',')?;
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    (digits(sid) && digits(serial)).then_some(id)
}

fn oracle_cancel(target: &Target) -> Option<String> {
    match target {
        Target::Text(id) => oracle_session_id(id).map(|id| format!("ALTER SYSTEM CANCEL SQL '{id}'")),
        Target::Number(_) => None,
    }
}

fn oracle_kill(target: &Target) -> Option<String> {
    match target {
        Target::Text(id) => oracle_session_id(id).map(|id| format!("ALTER SYSTEM KILL SESSION '{id}' IMMEDIATE")),
        Target::Number(_) => None,
    }
}

static ORACLE: ProcessEngine = ProcessEngine {
    label: "Oracle",
    list: ORACLE_LIST,
    columns: &ORACLE_COLUMNS,
    parse: oracle_row,
    cancel: Some(Action { label: "Cancel Query", question: "Cancel the statement this session is running?", statement: oracle_cancel }),
    kill: Some(Action { label: "Kill Session", question: "Kill this session? Its open transaction is rolled back.", statement: oracle_kill }),
    blocked_column: None,
    waits: &[],
    locks: None,
};

// ---- MongoDB ---------------------------------------------------------------------------------------------------------------------------

/// `$currentOp` on `admin` for every user's operations and the idle connections, as a `aggregate` command (what the session sends, read
/// only). Only the stages and options that MongoDB 3.6 already has: the entries without an `opid` (idle sessions and cursors, which a
/// newer server adds by default) are dropped. Seeing the operations of other users needs the `inprog` privilege (`clusterMonitor`).
const MONGO_LIST: &str = r#"{"aggregate":1,"pipeline":[{"$currentOp":{"allUsers":true,"idleConnections":true}},{"$match":{"opid":{"$exists":true}}}],"cursor":{"batchSize":5000}}"#;

static MONGO_COLUMNS: [Column; 11] = [
    column("Operation ID", 160.0),
    column("User", 110.0),
    column("Database", 120.0),
    column("State", 80.0),
    number("Elapsed", 90.0),
    column("Type", 90.0),
    column("Query", QUERY_WIDTH),
    column("Namespace", 200.0),
    column("Client", 150.0),
    column("Application", 150.0),
    column("Wait", 130.0),
];

/// One operation of `$currentOp`, as the relaxed JSON the session hands over in the first cell.
fn mongo_row(row: &Fields) -> Result<ProcessRow, String> {
    let text = row.text(0)?;
    let op: serde_json::Value = serde_json::from_str(text).map_err(|_| t!("process_list.is_not_a_session_id", text = text).into_owned())?;
    let target = match &op["opid"] {
        serde_json::Value::Number(number) => number.as_u64().map(Target::Number),
        serde_json::Value::String(id) if !id.is_empty() => Some(Target::Text(id.clone())),
        _ => None,
    }
    .ok_or_else(|| t!("process_list.is_not_a_session_id", text = op["opid"].to_string()).into_owned())?;
    let word = |key: &str| op[key].as_str().unwrap_or("");
    let namespace = word("ns");
    let database = namespace.split('.').next().unwrap_or("");
    let user = op["effectiveUsers"].as_array().map(|users| users.iter().filter_map(|user| user["user"].as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_default();
    let application = if word("appName").is_empty() { op["clientMetadata"]["application"]["name"].as_str().unwrap_or("") } else { word("appName") };
    let active = op["active"].as_bool().unwrap_or(false);
    let seconds = op["microsecs_running"].as_f64().map(|micros| micros / 1e6).or_else(|| op["secs_running"].as_f64()).filter(|seconds| seconds.is_finite()).unwrap_or(0.0).max(0.0);
    let command = if op["command"].is_null() { String::new() } else { op["command"].to_string() };
    // The `$currentOp` this very session runs (or another tablex tab's): ending it would end the list.
    let own = op["command"]["pipeline"][0].get("$currentOp").is_some();
    let wait = if op["waitingForLock"].as_bool() == Some(true) { t!("process_list.waiting_for_lock").into_owned() } else { word("msg").to_owned() };
    let id = target.key();
    let cells = vec![
        id.clone(),
        user.clone(),
        database.to_owned(),
        if active { "active" } else { "idle" }.to_owned(),
        if active { duration_text(seconds) } else { String::new() },
        word("op").to_owned(),
        String::new(),
        namespace.to_owned(),
        word("client").to_owned(),
        application.to_owned(),
        wait,
    ];
    Ok(Parts {
        summary: t!("process_list.operation", p1 = if user.is_empty() { t!("process_list.no_user").into_owned() } else { user.clone() }, id = id).into_owned(),
        target,
        cells,
        user: &user,
        database,
        query: &command,
        idle: !active,
        resting: !active,
        blocked_by: Vec::new(),
        wait_note: None,
        own,
        seconds,
    }
    .build(0, 6))
}

/// `killOp`: the operation stops, the connection of its client stays. The id is a JSON number or string, never text in the command.
fn mongo_cancel(target: &Target) -> Option<String> {
    let op = match target {
        Target::Number(id) => serde_json::json!(id),
        Target::Text(id) => serde_json::json!(id),
    };
    Some(serde_json::json!({ "killOp": 1, "op": op }).to_string())
}

static MONGO: ProcessEngine = ProcessEngine {
    label: "MongoDB",
    list: MONGO_LIST,
    columns: &MONGO_COLUMNS,
    parse: mongo_row,
    cancel: Some(Action { label: "Cancel Query", question: "Cancel this operation?", statement: mongo_cancel }),
    kill: None,
    blocked_column: None,
    waits: &[],
    locks: None,
};

// ---- Redis and Valkey ------------------------------------------------------------------------------------------------------------------

/// `CLIENT LIST`: one line of `key=value` pairs per connected client. The session turns each line into a row of two cells: the line,
/// and whether it is the client the list is read through.
const REDIS_LIST: &str = "CLIENT LIST";

static REDIS_COLUMNS: [Column; 9] = [
    number("ID", 140.0),
    column("User", 100.0),
    column("Address", 160.0),
    column("Name", 120.0),
    number("Database", 90.0),
    number("Age", 90.0),
    number("Idle", 90.0),
    column("Command", 200.0),
    column("Flags", 80.0),
];

/// The value of `key` in a `CLIENT LIST` line (`id=7 addr=127.0.0.1:51514 ... cmd=client|list`).
pub(super) fn redis_field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.split_ascii_whitespace().find_map(|pair| pair.strip_prefix(key)?.strip_prefix('='))
}

fn redis_row(row: &Fields) -> Result<ProcessRow, String> {
    redis_row_of(row, false)
}

/// The same for a cluster, whose rows have a Node column after the ID.
fn redis_cluster_row(row: &Fields) -> Result<ProcessRow, String> {
    redis_row_of(row, true)
}

fn redis_row_of(row: &Fields, cluster: bool) -> Result<ProcessRow, String> {
    let line = row.text(0)?;
    let field = |key: &str| redis_field(line, key).unwrap_or("");
    let id: u64 = field("id").parse().map_err(|_| t!("process_list.is_not_a_session_id", text = field("id")).into_owned())?;
    let seconds = |key: &str| field(key).parse::<f64>().ok().filter(|seconds| seconds.is_finite()).unwrap_or(0.0).max(0.0);
    let (age, idle) = (seconds("age"), seconds("idle"));
    let (user, command) = (field("user"), field("cmd"));
    // A line of a cluster node says which (`node=host:port`).
    let node = field("node");
    let mut cells = vec![
        id.to_string(),
        user.to_owned(),
        field("addr").to_owned(),
        field("name").to_owned(),
        field("db").to_owned(),
        duration_text(age),
        duration_text(idle),
        String::new(),
        field("flags").to_owned(),
    ];
    if cluster {
        cells.insert(1, node.to_owned());
    }
    Ok(Parts {
        // An id is the node's own: in a cluster the kill names the node too.
        target: if node.is_empty() { Target::Number(id) } else { Target::Text(format!("{node} {id}")) },
        cells,
        summary: t!("process_list.connection", p1 = if user.is_empty() { t!("process_list.no_user").into_owned() } else { user.to_owned() }, id = id).into_owned(),
        user,
        database: field("db"),
        query: command,
        // A client is a connection, not a statement: all of them stay in the list, the longest connected first.
        idle: false,
        resting: false,
        blocked_by: Vec::new(),
        wait_note: None,
        own: row.flag(1)?,
        seconds: age,
    }
    .build(0, if cluster { 8 } else { 7 }))
}

/// `CLIENT KILL ID <id>`: the id is parsed as a number and printed as one.
fn redis_kill(target: &Target) -> Option<String> {
    match target {
        Target::Number(id) => Some(format!("CLIENT KILL ID {id}")),
        // `<node> <id>` of a cluster client, which the session runs on that node.
        Target::Text(text) => {
            let (node, id) = text.split_once(' ')?;
            id.parse::<u64>().ok().map(|id| format!("ON {node} CLIENT KILL ID {id}"))
        }
    }
}

/// Ten columns that fit the window of a 1360 px app beside the sidebar: a `host:port` (21 characters) gets 140 px, the ones with a
/// short value only what it takes, and the Command the rest.
static REDIS_CLUSTER_COLUMNS: [Column; 10] = [
    number("ID", 105.0),
    column("Node", 140.0),
    column("User", 80.0),
    column("Address", 140.0),
    column("Name", 105.0),
    number("Database", 70.0),
    number("Age", 100.0),
    number("Idle", 90.0),
    column("Command", 120.0),
    column("Flags", 60.0),
];

/// The clients of a cluster: every node lists its own, so an id means something with its node.
static REDIS_CLUSTER: ProcessEngine = ProcessEngine {
    label: "Redis",
    list: REDIS_LIST,
    columns: &REDIS_CLUSTER_COLUMNS,
    parse: redis_cluster_row,
    cancel: None,
    kill: Some(Action { label: "Kill Session", question: "Kill this connection?", statement: redis_kill }),
    blocked_column: None,
    waits: &[],
    locks: None,
};

static REDIS: ProcessEngine = ProcessEngine {
    label: "Redis",
    list: REDIS_LIST,
    columns: &REDIS_COLUMNS,
    parse: redis_row,
    cancel: None,
    kill: Some(Action { label: "Kill Session", question: "Kill this connection?", statement: redis_kill }),
    blocked_column: None,
    waits: &[],
    locks: None,
};

// ---- Db2 ------------------------------------------------------------------------------------------------------------------------------

/// The connections of the database (`MON_GET_CONNECTION`, all members) with the statement each is running: the longest of its
/// activities in `SYSIBMADM.MON_CURRENT_SQL`, whose elapsed time is in seconds. A session with no activity waits for its next request.
/// The app's own session is the one `MON_GET_APPLICATION_HANDLE()` names. Reading them needs EXECUTE on the monitoring functions and
/// one of DATAACCESS, DBADM, SQLADM or WLMADM; without them the server refuses with its own message.
const DB2_LIST: &str = "SELECT VARCHAR(c.APPLICATION_HANDLE), COALESCE(c.SESSION_AUTH_ID, ''), COALESCE(c.WORKLOAD_OCCURRENCE_STATE, ''), \
     COALESCE(c.CLIENT_HOSTNAME, ''), COALESCE(c.APPLICATION_NAME, ''), COALESCE(VARCHAR_FORMAT(c.CONNECTION_START_TIME, 'YYYY-MM-DD HH24:MI:SS'), ''), \
     VARCHAR(COALESCE(q.ELAPSED_TIME_SEC, 0)), CASE WHEN c.APPLICATION_HANDLE = SYSPROC.MON_GET_APPLICATION_HANDLE() THEN '1' ELSE '0' END, \
     COALESCE(q.ACTIVITY_STATE, ''), VARCHAR(COALESCE(q.STMT_TEXT, ''), 4000) \
     FROM TABLE(MON_GET_CONNECTION(CAST(NULL AS BIGINT), -2)) c \
     LEFT JOIN (SELECT APPLICATION_HANDLE, ELAPSED_TIME_SEC, ACTIVITY_STATE, STMT_TEXT, \
     ROW_NUMBER() OVER (PARTITION BY APPLICATION_HANDLE ORDER BY ELAPSED_TIME_SEC DESC) AS RN FROM SYSIBMADM.MON_CURRENT_SQL) q \
     ON q.APPLICATION_HANDLE = c.APPLICATION_HANDLE AND q.RN = 1 ORDER BY c.APPLICATION_HANDLE";

static DB2_COLUMNS: [Column; 9] = [
    number("Session", 100.0),
    column("User", 110.0),
    column("Status", 100.0),
    number("Elapsed", 90.0),
    column("Blocked by", BLOCKED_BY_WIDTH),
    column("Query", QUERY_WIDTH),
    column("Host", 150.0),
    column("Application", 130.0),
    column("Backend start", 150.0),
];

fn db2_row(row: &Fields) -> Result<ProcessRow, String> {
    let id = row.id(0)?;
    let (user, state, activity) = (row.text(1)?, row.text(2)?, row.text(8)?);
    let seconds = row.seconds(6)?;
    // No activity: the session waits for its next request, whatever its unit of work holds.
    let resting = activity.is_empty();
    let cells = vec![
        id.to_string(),
        user.to_owned(),
        state.to_owned(),
        if resting { String::new() } else { duration_text(seconds) },
        String::new(),
        String::new(),
        row.text(3)?.to_owned(),
        row.text(4)?.to_owned(),
        row.text(5)?.to_owned(),
    ];
    Ok(Parts {
        target: Target::Number(id),
        cells,
        summary: t!("process_list.session", p1 = if user.is_empty() { t!("process_list.no_user").into_owned() } else { user.to_owned() }, id = id).into_owned(),
        user,
        database: "",
        query: row.text(9)?,
        idle: resting,
        resting,
        blocked_by: Vec::new(),
        wait_note: None,
        own: row.flag(7)?,
        seconds,
    }
    .build(0, 5))
}

/// Who waits on whom, as seven text columns (see [`ProcessEngine::apply_waits`]): the lock waits of `SYSIBMADM.MON_LOCKWAITS`.
const DB2_WAITS: &str = "SELECT VARCHAR(REQ_APPLICATION_HANDLE), VARCHAR(HLD_APPLICATION_HANDLE), VARCHAR(COALESCE(LOCK_WAIT_ELAPSED_TIME, 0)), \
     COALESCE(RTRIM(TABSCHEMA) || '.' || TABNAME, ''), '', COALESCE(LOCK_OBJECT_TYPE, ''), 'row' FROM SYSIBMADM.MON_LOCKWAITS";

/// `FORCE APPLICATION (handle)` ends the session and rolls its unit of work back; the server does it a moment after it answers. Db2 has
/// no statement that stops the running statement of another session and keeps the session, so only Kill is offered.
fn db2_kill(target: &Target) -> Option<String> {
    match target {
        Target::Number(handle) => Some(format!("CALL SYSPROC.ADMIN_CMD('FORCE APPLICATION ({handle})')")),
        Target::Text(_) => None,
    }
}

static DB2: ProcessEngine = ProcessEngine {
    label: "Db2",
    list: DB2_LIST,
    columns: &DB2_COLUMNS,
    parse: db2_row,
    cancel: None,
    kill: Some(Action { label: "Kill Session", question: "Kill this session? Its open transaction is rolled back.", statement: db2_kill }),
    blocked_column: Some(4),
    waits: &[DB2_WAITS],
    locks: None,
};

// ---- Firebird ---------------------------------------------------------------------------------------------------------------------------

/// The attachments of the database (`MON$ATTACHMENTS`, the server's own system ones left out) with the statement each is running now
/// (the oldest active one of `MON$STATEMENTS`) and the start of its oldest open transaction (`MON$TRANSACTIONS`, an old one holds back
/// the garbage collection). The monitoring tables are a snapshot taken when a transaction first reads them: every statement of the
/// Process List's session runs in a transaction of its own (the driver commits after it), so each refresh reads the tables anew.
/// An account that is not SYSDBA or the owner of the database sees its own attachments only. The app's own session is
/// `CURRENT_CONNECTION`. Firebird 4 and 5 type those two times `TIMESTAMP WITH TIME ZONE`, whose text ends in the zone's name
/// (`2026-12-10 21:33:24.0000 America/Sao_Paulo` is 42 characters: a `VARCHAR(40)` overflows), so they are cast to a plain `TIMESTAMP`
/// (the session's zone) first.
const FIREBIRD_LIST: &str = "SELECT CAST(a.MON$ATTACHMENT_ID AS VARCHAR(20)), TRIM(COALESCE(a.MON$USER, '')), \
     CASE WHEN q.MON$ATTACHMENT_ID IS NULL THEN 'idle' ELSE 'active' END, \
     CAST(COALESCE(DATEDIFF(SECOND, q.MON$TIMESTAMP, CURRENT_TIMESTAMP), 0) AS VARCHAR(20)), \
     COALESCE(a.MON$REMOTE_ADDRESS, ''), COALESCE(a.MON$REMOTE_PROCESS, ''), \
     COALESCE(SUBSTRING(CAST(CAST(a.MON$TIMESTAMP AS TIMESTAMP) AS VARCHAR(24)) FROM 1 FOR 19), ''), \
     COALESCE(SUBSTRING(CAST(CAST(t.STARTED AS TIMESTAMP) AS VARCHAR(24)) FROM 1 FOR 19), ''), \
     CASE WHEN a.MON$ATTACHMENT_ID = CURRENT_CONNECTION THEN '1' ELSE '0' END, \
     COALESCE(CAST(SUBSTRING(q.MON$SQL_TEXT FROM 1 FOR 4000) AS VARCHAR(4000)), '') \
     FROM MON$ATTACHMENTS a \
     LEFT JOIN (SELECT MON$ATTACHMENT_ID, MON$TIMESTAMP, MON$SQL_TEXT, \
     ROW_NUMBER() OVER (PARTITION BY MON$ATTACHMENT_ID ORDER BY MON$TIMESTAMP) AS RN FROM MON$STATEMENTS WHERE MON$STATE = 1) q \
     ON q.MON$ATTACHMENT_ID = a.MON$ATTACHMENT_ID AND q.RN = 1 \
     LEFT JOIN (SELECT MON$ATTACHMENT_ID, MIN(MON$TIMESTAMP) AS STARTED FROM MON$TRANSACTIONS GROUP BY MON$ATTACHMENT_ID) t \
     ON t.MON$ATTACHMENT_ID = a.MON$ATTACHMENT_ID \
     WHERE a.MON$SYSTEM_FLAG = 0 ORDER BY a.MON$ATTACHMENT_ID";

static FIREBIRD_COLUMNS: [Column; 9] = [
    number("Session", 100.0),
    column("User", 110.0),
    column("Status", 90.0),
    number("Elapsed", 90.0),
    column("Query", QUERY_WIDTH),
    column("Address", 150.0),
    column("Application", 200.0),
    column("Backend start", 150.0),
    column("Transaction start", 150.0),
];

fn firebird_row(row: &Fields) -> Result<ProcessRow, String> {
    let id = row.id(0)?;
    let (user, status) = (row.text(1)?, row.text(2)?);
    let seconds = row.seconds(3)?;
    let resting = status != "active";
    let cells = vec![
        id.to_string(),
        user.to_owned(),
        status.to_owned(),
        if resting { String::new() } else { duration_text(seconds) },
        String::new(),
        row.text(4)?.to_owned(),
        row.text(5)?.to_owned(),
        row.text(6)?.to_owned(),
        row.text(7)?.to_owned(),
    ];
    Ok(Parts {
        target: Target::Number(id),
        cells,
        summary: t!("process_list.session", p1 = if user.is_empty() { t!("process_list.no_user").into_owned() } else { user.to_owned() }, id = id).into_owned(),
        user,
        database: "",
        query: row.text(9)?,
        idle: resting,
        resting,
        blocked_by: Vec::new(),
        wait_note: None,
        own: row.flag(8)?,
        seconds,
    }
    .build(0, 4))
}

/// `DELETE FROM MON$STATEMENTS` stops the statement an attachment is running (its client gets an "operation cancelled" error and the
/// attachment stays). The id is a number printed as one, and the app's own attachment is excluded in the statement itself.
fn firebird_cancel(target: &Target) -> Option<String> {
    match target {
        Target::Number(id) => Some(format!("DELETE FROM MON$STATEMENTS WHERE MON$ATTACHMENT_ID = {id} AND MON$STATE = 1 AND MON$ATTACHMENT_ID <> CURRENT_CONNECTION")),
        Target::Text(_) => None,
    }
}

/// `DELETE FROM MON$ATTACHMENTS` ends the attachment (the server rolls its open transactions back). Never the app's own.
fn firebird_kill(target: &Target) -> Option<String> {
    match target {
        Target::Number(id) => Some(format!("DELETE FROM MON$ATTACHMENTS WHERE MON$ATTACHMENT_ID = {id} AND MON$ATTACHMENT_ID <> CURRENT_CONNECTION")),
        Target::Text(_) => None,
    }
}

static FIREBIRD: ProcessEngine = ProcessEngine {
    label: "Firebird",
    list: FIREBIRD_LIST,
    columns: &FIREBIRD_COLUMNS,
    parse: firebird_row,
    cancel: Some(Action { label: "Cancel Query", question: "Cancel this query?", statement: firebird_cancel }),
    kill: Some(Action { label: "Kill Session", question: "Kill this session? Its open transaction is rolled back.", statement: firebird_kill }),
    blocked_column: None,
    waits: &[],
    locks: None,
};

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(rows: &[&[&str]]) -> TextRows {
        rows.iter().map(|row| row.iter().map(|cell| Some((*cell).to_owned())).collect()).collect()
    }

    fn pg_row<'a>(pid: &'a str, state: &'a str, seconds: &'a str, own: &'a str, query: &'a str) -> [&'a str; 15] {
        pg_blocked_row(pid, state, seconds, own, query, "")
    }

    /// A `pg_stat_activity` row waiting on the sessions in `blocked_by` ("41,42").
    fn pg_blocked_row<'a>(pid: &'a str, state: &'a str, seconds: &'a str, own: &'a str, query: &'a str, blocked_by: &'a str) -> [&'a str; 15] {
        [pid, "app", "warehouse", "psql", "10.0.0.5", state, "Lock", "relation", "2026-11-06 09:00:00", "", "2026-11-06 09:01:00", seconds, own, query, blocked_by]
    }

    fn pg_chain(rows: &[(&str, &str, &str)]) -> Vec<ProcessRow> {
        let engine = ProcessEngine::of(ConnectionKind::Postgres).unwrap();
        let rows: Vec<[&str; 15]> = rows.iter().map(|(pid, state, blocked)| pg_blocked_row(pid, state, "5", "false", "UPDATE t SET v = 1", blocked)).collect();
        engine.rows(&answer(&rows.iter().map(|row| row.as_slice()).collect::<Vec<_>>())).unwrap()
    }

    fn keys(rows: &[ProcessRow], at: &[usize]) -> Vec<String> {
        at.iter().map(|at| rows[*at].key()).collect()
    }

    /// A preset of a server with no session list the kind's statement can read (Amazon Redshift, PlanetScale) has no Process List; the
    /// ones that speak their kind's catalog keep the kind's own.
    #[test]
    fn a_service_preset_has_the_process_list_of_its_kind_unless_its_server_has_none() {
        for preset in engine_connect::preset::PRESETS {
            let saved = SavedConnection {
                id: uuid::Uuid::nil(),
                name: preset.label.into(),
                uri: String::new(),
                kind: preset.kind,
                save_password: false,
                is_pinned: false,
                disabled: false,
                ssh_tunnel: false,
                preset: Some(preset),
            };
            let engine = ProcessEngine::for_connection(&saved).map(|engine| engine.label);
            if preset.has(Quirk::NoProcessList) {
                assert_eq!(engine, None, "{}", preset.id);
            } else if preset.id == "ferretdb" {
                assert_eq!(engine, None, "FerretDB has no $currentOp");
            } else if preset.id == "opengauss" {
                assert_eq!(engine, Some("openGauss"), "openGauss reads its own pg_stat_activity");
            } else if preset.id != "tidb" {
                assert_eq!(engine, ProcessEngine::of(preset.kind).map(|engine| engine.label), "{}", preset.id);
            }
        }
    }

    #[test]
    fn sql_server_lists_sessions_and_can_only_end_them() {
        let engine = ProcessEngine::of(ConnectionKind::Mssql).expect("SQL Server has a process list");
        assert!(engine.list.contains("sys.dm_exec_sessions") && engine.list.contains("sys.dm_exec_requests") && engine.list.contains("is_user_process = 1"));
        let rows = engine
            .rows(&answer(&[
                &["54", "app", "sales", "sleeping", "host-a", "tablex", "", "0", "2026-11-06 09:00:00", "0", "", "0"],
                &["55", "report", "sales", "running", "host-b", "ssms", "LCK_M_S", "12.5", "2026-11-06 09:01:00", "1", "SELECT * FROM orders", "54"],
            ]))
            .unwrap();
        // The running one first; the session this list reads through is marked.
        assert_eq!(rows[0].target, Target::Number(55));
        assert!(rows[0].own && !rows[0].idle && rows[1].idle);
        assert_eq!(rows[0].query.as_ref(), "SELECT * FROM orders");
        assert!(rows[0].cells[0].contains("(this app)"));
        // No statement stops a query without ending the session: only Kill is offered.
        assert!(engine.action(ActionKind::Cancel).is_none());
        assert_eq!(engine.action(ActionKind::Kill).unwrap().statement(&Target::Number(55)).as_deref(), Some("KILL 55"));
        assert_eq!(engine.action(ActionKind::Kill).unwrap().statement(&Target::Text("x".into())), None);
    }

    #[test]
    fn every_server_with_sessions_has_an_engine_and_the_others_do_not() {
        for kind in [ConnectionKind::Postgres, ConnectionKind::Mysql, ConnectionKind::Mariadb, ConnectionKind::Clickhouse, ConnectionKind::Mongodb, ConnectionKind::Redis] {
            assert!(ProcessEngine::of(kind).is_some(), "{kind:?}");
        }
        // SQLite runs inside this app: there is no other session to list.
        assert!(ProcessEngine::of(ConnectionKind::Sqlite).is_none());
    }

    #[test]
    fn statements_per_dialect_are_the_ones_the_servers_take() {
        let pg = ProcessEngine::of(ConnectionKind::Postgres).unwrap();
        let pid = Target::Number(4242);
        assert_eq!(pg.cancel.as_ref().unwrap().statement(&pid).as_deref(), Some("SELECT pg_cancel_backend(4242)"));
        assert_eq!(pg.kill.as_ref().unwrap().statement(&pid).as_deref(), Some("SELECT pg_terminate_backend(4242)"));
        for kind in [ConnectionKind::Mysql, ConnectionKind::Mariadb] {
            let engine = ProcessEngine::of(kind).unwrap();
            let id = Target::Number(18_446_744_073_709_551_615);
            assert_eq!(engine.cancel.as_ref().unwrap().statement(&id).as_deref(), Some("KILL QUERY 18446744073709551615"));
            assert_eq!(engine.kill.as_ref().unwrap().statement(&id).as_deref(), Some("KILL 18446744073709551615"));
        }
        let ch = ProcessEngine::of(ConnectionKind::Clickhouse).unwrap();
        assert!(ch.kill.is_none(), "ClickHouse has no session to end");
        assert_eq!(
            ch.cancel.as_ref().unwrap().statement(&Target::Text("a1-b2".into())).as_deref(),
            Some("KILL QUERY WHERE query_id = 'a1-b2'")
        );
    }

    #[test]
    fn trino_lists_the_queries_not_over_and_cancels_one_by_its_id() {
        let engine = ProcessEngine::of(ConnectionKind::Trino).expect("Trino has a process list");
        assert!(engine.list.contains("system.runtime.queries") && engine.list.contains("NOT IN ('FINISHED', 'FAILED')") && engine.list.starts_with("/*tablex:process-list*/"));
        let rows = engine
            .rows(&answer(&[
                &["20261217_071938_02028_psdmq", "alice", "RUNNING", "12.5", "trino-cli", "SELECT count(*)\n  FROM big", "false"],
                &["20261217_071940_02029_psdmq", "tablex", "RUNNING", "0.01", "tablex", "/*tablex:process-list*/ SELECT query_id", "true"],
                &["20261217_071941_02030_psdmq", "bob", "QUEUED", "3", "", "SELECT 1", "false"],
            ]))
            .unwrap();
        // The longest first, then the app's own (its own query), then the one that waits in the queue.
        assert_eq!(rows.iter().map(ProcessRow::key).collect::<Vec<_>>(), ["20261217_071938_02028_psdmq", "20261217_071941_02030_psdmq", "20261217_071940_02029_psdmq"]);
        assert_eq!(rows[0].query.as_ref(), "SELECT count(*) FROM big");
        assert!(rows[2].own && rows[2].cells[0].contains("(this app)") && !rows[0].own);
        assert_eq!(engine.columns.len(), rows[0].cells.len());
        // A query is stopped, not ended: there is no session to end, and no one waits on another.
        assert!(engine.kill.is_none() && !engine.blocking());
        assert_eq!(
            engine.cancel.as_ref().unwrap().statement(&Target::Text("20261217_071938_02028_psdmq".into())).as_deref(),
            Some("CALL system.runtime.kill_query(query_id => '20261217_071938_02028_psdmq', message => 'stopped from the process list of tablex')")
        );
        // The id never leaves its string literal.
        let hostile = engine.cancel.as_ref().unwrap().statement(&Target::Text("x', message => 'y') --".into())).unwrap();
        assert!(hostile.contains("query_id => 'x'', message => ''y'') --'"), "{hostile}");
        assert_eq!(engine.cancel.as_ref().unwrap().statement(&Target::Number(5)), None);
    }

    #[test]
    fn a_text_id_never_leaves_its_string_literal_and_a_wrong_kind_of_id_has_no_statement() {
        let ch = ProcessEngine::of(ConnectionKind::Clickhouse).unwrap();
        let hostile = Target::Text("x' OR 1=1; DROP TABLE t; -- \\".into());
        let sql = ch.cancel.as_ref().unwrap().statement(&hostile).unwrap();
        // The quote is doubled and the backslash escaped (ClickHouse reads one as an escape): one literal, to the end of the statement.
        assert_eq!(sql, "KILL QUERY WHERE query_id = 'x'' OR 1=1; DROP TABLE t; -- \\\\'");
        let pg = ProcessEngine::of(ConnectionKind::Postgres).unwrap();
        assert_eq!(pg.cancel.as_ref().unwrap().statement(&hostile), None);
        assert_eq!(ch.cancel.as_ref().unwrap().statement(&Target::Number(1)), None);
    }

    #[test]
    fn postgres_rows_are_shaped_marked_ordered_and_filtered() {
        let pg = ProcessEngine::of(ConnectionKind::Postgres).unwrap();
        let rows = pg
            .rows(&answer(&[
                &pg_row("10", "idle", "900.5", "false", "SELECT 1"),
                &pg_row("11", "active", "3.25", "false", "SELECT\n  pg_sleep(30)"),
                &pg_row("12", "active", "61.0", "true", "SELECT pid FROM pg_stat_activity"),
            ]))
            .unwrap();
        // Running first, the longest at it first; idle last.
        assert_eq!(rows.iter().map(ProcessRow::key).collect::<Vec<_>>(), ["12", "11", "10"]);
        assert!(rows[0].own && !rows[1].own);
        assert_eq!(rows[0].cells[0].as_ref(), "12 (this app)");
        assert_eq!(rows[1].cells[9].as_ref(), "Lock: relation");
        assert_eq!(rows[1].cells[4].as_ref(), "3.25 s");
        assert_eq!(rows[1].query.as_ref(), "SELECT pg_sleep(30)", "a query is one line");
        assert_eq!(rows[1].target, Target::Number(11));
        assert!(rows[2].idle);
        // Hide idle, and the filter over the user, the database and the query (any case).
        assert_eq!(shown(&rows, true, ""), [0, 1]);
        assert_eq!(shown(&rows, false, ""), [0, 1, 2]);
        assert_eq!(shown(&rows, false, "  PG_SLEEP "), [1]);
        assert_eq!(shown(&rows, false, "warehouse"), [0, 1, 2]);
        assert_eq!(shown(&rows, false, "nobody"), Vec::<usize>::new());
        assert_eq!(shown(&rows, true, "select 1"), Vec::<usize>::new(), "the idle one stays hidden");
    }

    #[test]
    fn mysql_and_clickhouse_rows_are_shaped() {
        let mysql = ProcessEngine::of(ConnectionKind::Mysql).unwrap();
        let rows = mysql
            .rows(&answer(&[
                &["5", "root", "localhost:3306", "shop", "Query", "0", "executing", "SELECT SLEEP(30)", "0"],
                &["6", "app", "10.0.0.2:1", "", "Sleep", "120", "", "", "1"],
            ]))
            .unwrap();
        assert_eq!((rows[0].key(), rows[0].idle, rows[0].own), ("5".to_owned(), false, false));
        assert_eq!((rows[1].key(), rows[1].idle, rows[1].own), ("6".to_owned(), true, true));
        assert_eq!(rows[1].cells[5].as_ref(), "2 min 0 s");
        let ch = ProcessEngine::of(ConnectionKind::Clickhouse).unwrap();
        let rows = ch.rows(&answer(&[&["q-1", "tablex", "::ffff:172.17.0.1", "0.125", "1000", "1048576", "SELECT sleep(3)", "true"]])).unwrap();
        assert_eq!(rows[0].target, Target::Text("q-1".into()));
        assert!(rows[0].own && !rows[0].idle);
        assert_eq!(rows[0].cells[2].as_ref(), "125 ms");
        assert_eq!(rows[0].cells[5].as_ref(), "1000");
    }

    #[test]
    fn a_row_that_is_not_what_the_query_asks_for_is_an_error_and_never_a_statement() {
        let pg = ProcessEngine::of(ConnectionKind::Postgres).unwrap();
        let bad_id = pg.rows(&answer(&[&pg_row("1; DROP TABLE x", "active", "1", "false", "q")]));
        assert!(bad_id.err().is_some_and(|error| error.contains("not a session id")));
        let short = pg.rows(&answer(&[&["1", "app"]]));
        assert!(short.is_err());
        let ch = ProcessEngine::of(ConnectionKind::Clickhouse).unwrap();
        assert!(ch.rows(&answer(&[&["", "u", "a", "0", "0", "0", "q", "false"]])).is_err());
    }

    #[test]
    fn a_huge_but_finite_duration_does_not_panic() {
        let pg = ProcessEngine::of(ConnectionKind::Postgres).unwrap();
        let rows = pg.rows(&answer(&[&pg_row("1", "active", "1e300", "false", "q")])).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].cells[4].is_empty());
    }

    #[test]
    fn the_columns_that_say_most_come_first_and_the_query_is_wide() {
        let titles = |kind| ProcessEngine::of(kind).unwrap().columns.iter().map(|column| column.title).collect::<Vec<_>>();
        assert_eq!(titles(ConnectionKind::Postgres)[..7], ["PID", "User", "Database", "State", "Duration", "Blocked by", "Query"]);
        assert_eq!(titles(ConnectionKind::Mysql)[..8], ["ID", "User", "Database", "Command", "State", "Time", "Blocked by", "Query"]);
        assert_eq!(titles(ConnectionKind::Mariadb)[8], "Host");
        assert_eq!(titles(ConnectionKind::Clickhouse)[..4], ["Query ID", "User", "Elapsed", "Query"]);
        for kind in [ConnectionKind::Postgres, ConnectionKind::Mysql, ConnectionKind::Mariadb, ConnectionKind::Clickhouse] {
            let engine = ProcessEngine::of(kind).unwrap();
            let query = engine.columns.iter().find(|column| column.title == "Query").unwrap();
            assert!(query.width >= 600.0);
        }
    }

    #[test]
    fn postgres_says_who_each_waiting_session_waits_on_and_who_blocks_how_many() {
        // 10 holds a lock (idle in a transaction); 11 and 12 wait on it; 13 waits on 11; 14 on 10 and itself.
        let rows = pg_chain(&[("10", "idle in transaction", ""), ("11", "active", "10"), ("12", "active", "10"), ("13", "active", "11"), ("14", "active", "10, 14")]);
        let by_key = |key: &str| rows.iter().find(|row| row.key() == key).unwrap();
        assert_eq!(by_key("11").blocked_by, [10]);
        assert_eq!(by_key("14").blocked_by, [10], "a session is not its own blocker");
        assert_eq!((by_key("10").blocks, by_key("11").blocks, by_key("13").blocks), (3, 1, 0));
        assert_eq!(by_key("10").cells[5].as_ref(), "blocks 3");
        assert_eq!(by_key("11").cells[5].as_ref(), "10 \u{00B7} blocks 1");
        assert_eq!(by_key("13").cells[5].as_ref(), "11");
        assert!(by_key("13").waiting() && !by_key("10").waiting());
        assert!(by_key("10").resting && !by_key("10").idle, "idle in a transaction runs nothing, but is not hidden by Hide idle");
        let bad = ProcessEngine::of(ConnectionKind::Postgres).unwrap().rows(&answer(&[&pg_blocked_row("1", "active", "1", "false", "q", "2,x")]));
        assert!(bad.err().is_some_and(|error| error.contains("not a session id")));
    }

    #[test]
    fn a_blocker_is_never_hidden_by_hide_idle_or_the_filter() {
        let mut rows = pg_chain(&[("10", "idle", ""), ("11", "active", "10"), ("12", "idle", "")]);
        // 10 is idle (hidden by Hide idle) but blocks 11; 12 is idle and blocks nothing.
        rows.sort_by_key(ProcessRow::key);
        assert_eq!(keys(&rows, &shown(&rows, true, "")), ["10", "11"]);
        assert_eq!(keys(&rows, &shown(&rows, false, "")), ["10", "11", "12"]);
        assert_eq!(keys(&rows, &shown(&rows, true, "UPDATE")), ["10", "11"], "the filter matches 11; 10 stays as its blocker");
        assert_eq!(keys(&rows, &shown(&rows, true, "nothing like it")), ["10"]);
    }

    #[test]
    fn the_blocking_tree_is_depth_first_from_the_head_blockers_and_has_only_the_sessions_in_a_chain() {
        // A chain 1 <- 2 <- 3, a fan-out 5 <- {6, 7}, 8 waits on 7, and 9 that is not in any chain.
        let rows = pg_chain(&[("1", "idle in transaction", ""), ("2", "active", "1"), ("3", "active", "2"), ("5", "idle in transaction", ""), ("6", "active", "5"), ("7", "active", "5"), ("8", "active", "7"), ("9", "active", "")]);
        let tree = blocking_tree(&rows, true, "");
        let order: Vec<(String, u16)> = tree.order.iter().zip(&tree.depths).map(|(at, depth)| (rows[*at].key(), *depth)).collect();
        let expected = |pairs: &[(&str, u16)]| pairs.iter().map(|(key, depth)| ((*key).to_owned(), *depth)).collect::<Vec<_>>();
        // The roots come in the list's order (the longest at it first, then by id), each followed by what waits on it.
        assert_eq!(order, expected(&[("1", 0), ("2", 1), ("3", 2), ("5", 0), ("6", 1), ("7", 1), ("8", 2)]));
        assert!(!tree.cycle);
        // Nobody waits: the tree is empty.
        let quiet = pg_chain(&[("1", "active", ""), ("2", "idle", "")]);
        assert_eq!(blocking_tree(&quiet, false, ""), Tree::default());
    }

    #[test]
    fn sessions_that_wait_on_each_other_are_in_the_tree_once_and_say_so() {
        let rows = pg_chain(&[("1", "active", "2"), ("2", "active", "3"), ("3", "active", "1"), ("4", "active", "3")]);
        let tree = blocking_tree(&rows, true, "");
        let mut keys: Vec<String> = tree.order.iter().map(|at| rows[*at].key()).collect();
        assert!(tree.cycle, "a deadlock in progress");
        keys.sort();
        assert_eq!(keys, ["1", "2", "3", "4"], "each once, and none lost");
        // A waiter that waits on two sessions is under one of them only.
        let two = pg_chain(&[("1", "idle in transaction", ""), ("2", "idle in transaction", ""), ("3", "active", "1,2")]);
        let tree = blocking_tree(&two, true, "");
        assert_eq!(tree.order.len(), 3);
        assert!(!tree.cycle);
    }

    #[test]
    fn the_head_blocker_is_where_the_chain_of_waits_ends() {
        let rows = pg_chain(&[("1", "idle in transaction", ""), ("2", "active", "1"), ("3", "active", "2"), ("7", "active", "99"), ("8", "active", "9"), ("9", "active", "8")]);
        let at = |key: &str| rows.iter().position(|row| row.key() == key).unwrap();
        assert_eq!(head_blocker(&rows, at("3")), Head::Row(at("1")));
        assert_eq!(head_blocker(&rows, at("2")), Head::Row(at("1")));
        assert_eq!(head_blocker(&rows, at("1")), Head::None);
        assert_eq!(head_blocker(&rows, at("7")), Head::Unlisted, "99 is not in the list");
        assert_eq!(head_blocker(&rows, at("8")), Head::Cycle);
    }

    #[test]
    fn mysql_waits_come_from_a_statement_after_the_list_and_metadata_waits_are_marked() {
        let mysql = ProcessEngine::of(ConnectionKind::Mysql).unwrap();
        let mut rows = mysql
            .rows(&answer(&[
                &["5", "root", "h", "shop", "Sleep", "30", "", "", "0"],
                &["6", "app", "h", "shop", "Query", "20", "updating", "UPDATE t SET v = 1", "0"],
                &["7", "app", "h", "shop", "Query", "10", "Waiting for table metadata lock", "ALTER TABLE t ADD c INT", "0"],
            ]))
            .unwrap();
        assert!(rows.iter().all(|row| !row.waiting()));
        mysql
            .apply_waits(
                &mut rows,
                &answer(&[
                    &["6", "5", "20", "`shop`.`t`", "PRIMARY", "RECORD", "row"],
                    &["7", "5", "10", "shop.t", "", "EXCLUSIVE", "metadata"],
                    // The server lists a metadata wait both ways: a session on itself is not a blocker. A repeat is one.
                    &["7", "7", "10", "shop.t", "", "EXCLUSIVE", "metadata"],
                    &["6", "5", "20", "`shop`.`t`", "PRIMARY", "RECORD", "row"],
                    // A session that is not in the list is left alone.
                    &["999", "5", "1", "t", "", "RECORD", "row"],
                ]),
            )
            .unwrap();
        let by_key = |key: &str| rows.iter().find(|row| row.key() == key).unwrap();
        assert_eq!(by_key("6").blocked_by, [5]);
        assert_eq!(by_key("6").cells[6].as_ref(), "5");
        assert_eq!(by_key("7").cells[6].as_ref(), "5 (metadata lock)");
        assert_eq!(by_key("5").cells[6].as_ref(), "blocks 2");
        assert!(by_key("5").resting && by_key("5").idle);
        // Applying again does not count anything twice.
        mysql.apply_waits(&mut rows, &answer(&[&["6", "5", "20", "t", "", "RECORD", "row"]])).unwrap();
        assert_eq!(rows.iter().find(|row| row.key() == "5").unwrap().blocks, 2);
        assert!(mysql.apply_waits(&mut rows, &answer(&[&["x", "5", "1", "t", "", "RECORD", "row"]])).is_err());
    }

    #[test]
    fn sql_server_blockers_are_sessions_and_the_negative_ones_are_told() {
        let engine = ProcessEngine::of(ConnectionKind::Mssql).unwrap();
        let row = |id: &'static str, blocker: &'static str| [id, "app", "sales", "running", "h", "p", "LCK_M_X", "5", "2026-11-06 09:00:00", "0", "UPDATE t SET v = 1", blocker];
        let rows = engine.rows(&answer(&[&row("54", "0"), &row("55", "54"), &row("56", "-2"), &row("57", "-4"), &row("58", "-3")])).unwrap();
        let by_key = |key: &str| rows.iter().find(|row| row.key() == key).unwrap();
        assert_eq!(by_key("55").blocked_by, [54]);
        assert_eq!(by_key("54").cells[5].as_ref(), "blocks 1");
        assert!(!by_key("56").waiting() && by_key("56").cells[5].as_ref().contains("orphaned"));
        assert!(by_key("57").cells[5].as_ref().contains("latch") && by_key("58").cells[5].as_ref().contains("recovery"));
        assert!(engine.rows(&answer(&[&row("1", "soon")])).is_err());
    }

    #[test]
    fn lock_statements_print_the_session_as_an_integer_and_follow_the_servers_version() {
        assert_eq!(parse_version("170002"), 170_002);
        assert_eq!(parse_version("8.0.35"), 80_035);
        assert_eq!(parse_version("5.7.44-log"), 50_744);
        assert_eq!(parse_version("11.4.2-MariaDB-ubu2404"), 110_402);
        assert_eq!(parse_version("nonsense"), 0);
        let hostile = Target::Text("1; DROP TABLE t".into());
        let id = Target::Number(4242);
        for kind in [ConnectionKind::Postgres, ConnectionKind::Mysql, ConnectionKind::Mariadb, ConnectionKind::Mssql] {
            let locks = ProcessEngine::of(kind).unwrap().locks.as_ref().unwrap();
            assert_eq!(locks.statement(&hostile, 80_000), None, "{kind:?}");
            let sql = locks.statement(&id, 80_000).unwrap();
            assert!(sql.contains("4242") && !sql.contains('{'), "{sql}");
        }
        let pg = ProcessEngine::of(ConnectionKind::Postgres).unwrap().locks.as_ref().unwrap();
        assert!(pg.statement(&id, 140_000).unwrap().contains("l.waitstart") && !pg.statement(&id, 130_005).unwrap().contains("l.waitstart"));
        let mysql = ProcessEngine::of(ConnectionKind::Mysql).unwrap().locks.as_ref().unwrap();
        assert!(mysql.statement(&id, 80_035).unwrap().contains("performance_schema.data_locks"));
        assert!(mysql.statement(&id, 50_744).unwrap().contains("INNODB_LOCKS"));
        assert!(mysql.partial(50_744) && !mysql.partial(80_035));
        assert!(ProcessEngine::of(ConnectionKind::Mariadb).unwrap().locks.as_ref().unwrap().partial(0));
        assert!(ProcessEngine::of(ConnectionKind::Clickhouse).unwrap().locks.is_none() && !ProcessEngine::of(ConnectionKind::Clickhouse).unwrap().blocking());
    }

    #[test]
    fn the_wait_statements_of_each_server_are_tried_in_the_order_that_fits_its_versions() {
        let mysql = ProcessEngine::of(ConnectionKind::Mysql).unwrap();
        assert_eq!(mysql.waits.len(), 3);
        assert!(mysql.waits[0].contains("sys.innodb_lock_waits") && mysql.waits[0].contains("sys.schema_table_lock_waits"));
        assert!(mysql.waits[1].contains("performance_schema.data_lock_waits"));
        assert!(mysql.waits[2].contains("information_schema.INNODB_LOCK_WAITS"));
        assert_eq!(ProcessEngine::of(ConnectionKind::Mariadb).unwrap().waits.len(), 1);
        // PostgreSQL and SQL Server say it in the list itself.
        assert!(ProcessEngine::of(ConnectionKind::Postgres).unwrap().waits.is_empty());
        assert!(ProcessEngine::of(ConnectionKind::Postgres).unwrap().list.contains("pg_blocking_pids(pid)"));
        assert!(ProcessEngine::of(ConnectionKind::Mssql).unwrap().list.contains("blocking_session_id"));
    }

    #[test]
    fn a_huge_query_is_cut_for_the_list_and_the_filter() {
        let pg = ProcessEngine::of(ConnectionKind::Postgres).unwrap();
        let long = format!("SELECT {}", "x, ".repeat(100_000));
        let rows = pg.rows(&answer(&[&pg_row("1", "active", "1", "false", &long)])).unwrap();
        assert!(rows[0].query.chars().count() <= QUERY_LIMIT + 2);
        assert!(rows[0].query.ends_with('\u{2026}'));
    }

    /// What `$currentOp` answers on a 7.0 replica-set member (relaxed JSON, as the session hands it over): a query that has run 12 s, an
    /// idle connection, and the `$currentOp` the list itself is read with.
    fn mongo_ops() -> TextRows {
        answer(&[
            &[r#"{"type":"op","host":"rs-a:27017","desc":"conn812","connectionId":812,"client":"10.0.0.5:51024","appName":"billing","clientMetadata":{"application":{"name":"billing"}},"active":true,"currentOpTime":"2026-12-08T06:00:00.123+00:00","effectiveUsers":[{"user":"app","db":"admin"}],"opid":4321,"secs_running":12,"microsecs_running":12500000,"op":"query","ns":"shop.orders","command":{"find":"orders","filter":{"status":"open"},"$db":"shop"},"planSummary":"COLLSCAN","numYields":3,"waitingForLock":false}"#],
            &[r#"{"type":"op","host":"rs-a:27017","desc":"conn77","connectionId":77,"client":"10.0.0.9:40000","clientMetadata":{"application":{"name":"mongosh 2.3.0"}},"active":false,"currentOpTime":"2026-12-08T06:00:00.200+00:00","effectiveUsers":[{"user":"ops","db":"admin"},{"user":"ops2","db":"admin"}],"opid":77,"op":"none","ns":""}"#],
            &[r#"{"type":"op","host":"rs-a:27017","desc":"conn900","connectionId":900,"client":"10.0.0.7:50500","active":true,"opid":99,"microsecs_running":300,"op":"command","ns":"admin.$cmd.aggregate","command":{"aggregate":1,"pipeline":[{"$currentOp":{"allUsers":true,"idleConnections":true}},{"$match":{"opid":{"$exists":true}}}],"cursor":{"batchSize":5000},"$db":"admin"},"effectiveUsers":[{"user":"app","db":"admin"}],"waitingForLock":true}"#],
        ])
    }

    #[test]
    fn mongodb_lists_the_operations_of_current_op_and_cancels_with_kill_op() {
        let engine = ProcessEngine::of(ConnectionKind::Mongodb).expect("MongoDB has a process list");
        assert!(engine.list.contains("$currentOp") && engine.list.contains("\"allUsers\":true") && engine.list.contains("\"idleConnections\":true"));
        assert!(serde_json::from_str::<serde_json::Value>(engine.list).is_ok(), "the list command is JSON");
        let rows = engine.rows(&mongo_ops()).unwrap();
        // The operation running longest first, the idle connection last.
        assert_eq!(rows.iter().map(ProcessRow::key).collect::<Vec<_>>(), ["4321", "99", "77"]);
        let titles: Vec<&str> = engine.columns.iter().map(|column| column.title).collect();
        assert_eq!(titles, ["Operation ID", "User", "Database", "State", "Elapsed", "Type", "Query", "Namespace", "Client", "Application", "Wait"]);
        assert!(rows.iter().all(|row| row.cells.len() == titles.len()));
        let query = &rows[0];
        assert_eq!((query.cells[1].as_ref(), query.cells[2].as_ref(), query.cells[3].as_ref(), query.cells[5].as_ref()), ("app", "shop", "active", "query"));
        assert_eq!((query.cells[7].as_ref(), query.cells[8].as_ref(), query.cells[9].as_ref()), ("shop.orders", "10.0.0.5:51024", "billing"));
        assert!(query.query.contains("\"find\":\"orders\"") && query.cells[6] == query.query && !query.idle && !query.own);
        assert!(query.matches("orders") && query.matches("app") && query.matches("shop"), "the filter reads user, database and the command");
        // The session's own `$currentOp` is marked and says it waits on a lock; the idle connection has a user list and an application.
        assert!(rows[1].own && rows[1].cells[0].contains("(this app)") && rows[1].cells[10].as_ref() == t!("process_list.waiting_for_lock").as_ref());
        assert!(rows[2].idle && rows[2].resting && rows[2].cells[1].as_ref() == "ops, ops2" && rows[2].cells[9].as_ref() == "mongosh 2.3.0" && rows[2].cells[4].is_empty());
        // Only the operation can be stopped, with `killOp`, the id as a JSON number; there is no session to kill.
        assert!(engine.kill.is_none() && !engine.blocking() && engine.locks.is_none());
        assert_eq!(engine.action(ActionKind::Cancel).unwrap().statement(&query.target).as_deref(), Some(r#"{"killOp":1,"op":4321}"#));
    }

    #[test]
    fn a_mongos_operation_id_is_text_and_goes_into_the_command_as_a_json_string() {
        let engine = ProcessEngine::of(ConnectionKind::Mongodb).unwrap();
        let hostile = r#"shardA:12"}, "x": {"$where": "1"#;
        let op = serde_json::json!({ "opid": hostile, "active": true, "op": "getmore", "ns": "shop.orders", "secs_running": 2 }).to_string();
        let rows = engine.rows(&answer(&[&[op.as_str()]])).unwrap();
        assert_eq!(rows[0].target, Target::Text(hostile.into()));
        let statement = engine.action(ActionKind::Cancel).unwrap().statement(&rows[0].target).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&statement).unwrap();
        assert_eq!((parsed["killOp"].as_i64(), parsed["op"].as_str(), parsed.as_object().unwrap().len()), (Some(1), Some(hostile), 2));
        // An operation with no id (or a document that is not one) is an error with the offending text, not a row.
        assert!(engine.rows(&answer(&[&[r#"{"active":true}"#]])).is_err());
        assert!(engine.rows(&answer(&[&["not json"]])).is_err());
    }

    /// `CLIENT LIST` of a Redis 7.2 server: this session (`cmd=client|list`), a worker that has been idle, and a blocked consumer.
    fn redis_clients() -> TextRows {
        answer(&[
            &["id=8 addr=172.17.0.1:50822 laddr=172.17.0.2:6379 fd=9 name= age=3 idle=0 flags=N db=0 sub=0 psub=0 ssub=0 multi=-1 watch=0 qbuf=26 qbuf-free=20448 argv-mem=10 multi-mem=0 rbs=1024 rbp=0 obl=0 oll=0 omem=0 tot-mem=22298 events=r cmd=client|list user=default redir=-1 resp=2 lib-name= lib-ver=", "1"],
            &["id=5 addr=172.17.0.1:50810 laddr=172.17.0.2:6379 fd=8 name=worker-1 age=640 idle=600 flags=N db=3 sub=0 psub=0 ssub=0 multi=-1 watch=0 qbuf=0 qbuf-free=20474 argv-mem=0 multi-mem=0 rbs=1024 rbp=1024 obl=0 oll=0 omem=0 tot-mem=1800 events=r cmd=get user=app redir=-1 resp=2 lib-name=redis-py lib-ver=5.0.1", "0"],
            &["id=6 addr=172.17.0.1:50812 laddr=172.17.0.2:6379 fd=10 name= age=100 idle=100 flags=b db=0 sub=0 psub=0 ssub=0 multi=-1 watch=0 qbuf=0 qbuf-free=20474 argv-mem=0 multi-mem=0 rbs=1024 rbp=1024 obl=0 oll=0 omem=0 tot-mem=1800 events=r cmd=blpop user=default redir=-1 resp=2 lib-name= lib-ver=", "0"],
        ])
    }

    #[test]
    fn a_cluster_client_names_its_node_and_is_ended_on_it() {
        let engine = ProcessEngine::of(ConnectionKind::Redis).expect("Redis has a process list");
        let line = "node=10.0.4.3:7001 id=21 addr=10.0.4.13:51630 name=api age=86390 idle=1 flags=N db=0 cmd=set user=app";
        let saved = |uri: &str| SavedConnection {
            id: uuid::Uuid::nil(),
            name: "c".into(),
            uri: uri.into(),
            kind: ConnectionKind::Redis,
            save_password: false,
            is_pinned: false,
            disabled: false,
            ssh_tunnel: false,
            preset: None,
        };
        assert!(std::ptr::eq(ProcessEngine::for_connection(&saved("redis://h:7000?mode=sentinel")).unwrap(), engine));
        let engine = ProcessEngine::for_connection(&saved("redis://h:7000?mode=cluster&nodes=h2:7000")).unwrap();
        let titles: Vec<&str> = engine.columns.iter().map(|column| column.title).collect();
        assert_eq!(titles, ["ID", "Node", "User", "Address", "Name", "Database", "Age", "Idle", "Command", "Flags"]);
        let rows = engine.rows(&vec![vec![Some(line.to_owned()), Some("1".to_owned())]]).unwrap();
        let row = &rows[0];
        assert_eq!((row.cells[1].as_ref(), row.cells[3].as_ref(), row.cells[8].as_ref()), ("10.0.4.3:7001", "10.0.4.13:51630", "set"));
        assert!(row.own && row.cells[0].contains("(this app)"), "{}", row.cells[0]);
        let kill = engine.action(ActionKind::Kill).expect("a client can be ended");
        assert_eq!(kill.statement(&row.target).as_deref(), Some("ON 10.0.4.3:7001 CLIENT KILL ID 21"));
        // The id of a client of one server has no node, and its statement is the plain one.
        assert_eq!(kill.statement(&Target::Number(5)).as_deref(), Some("CLIENT KILL ID 5"));
        assert_eq!(kill.statement(&Target::Text("no-id".into())), None);
    }

    #[test]
    fn redis_lists_the_clients_of_client_list_and_ends_one_by_id() {
        let engine = ProcessEngine::of(ConnectionKind::Redis).expect("Redis has a process list");
        assert_eq!(engine.list, "CLIENT LIST");
        let rows = engine.rows(&redis_clients()).unwrap();
        // The longest connected first; every client stays (a client is a connection, not a statement), so Hide idle hides none.
        assert_eq!(rows.iter().map(ProcessRow::key).collect::<Vec<_>>(), ["5", "6", "8"]);
        assert!(rows.iter().all(|row| !row.idle && !row.resting && row.cells.len() == engine.columns.len()));
        let titles: Vec<&str> = engine.columns.iter().map(|column| column.title).collect();
        assert_eq!(titles, ["ID", "User", "Address", "Name", "Database", "Age", "Idle", "Command", "Flags"]);
        let worker = &rows[0];
        assert_eq!((worker.cells[1].as_ref(), worker.cells[2].as_ref(), worker.cells[3].as_ref(), worker.cells[4].as_ref()), ("app", "172.17.0.1:50810", "worker-1", "3"));
        assert_eq!((worker.cells[7].as_ref(), worker.cells[8].as_ref()), ("get", "N"));
        assert_eq!(rows[1].cells[8].as_ref(), "b", "a blocked client says so in its flags");
        assert!(!worker.matches("worker") && worker.matches("get") && worker.matches("app"), "the filter reads user, database and the command");
        assert!(rows[2].own && rows[2].cells[0].contains("(this app)") && !rows[0].own);
        // `CLIENT KILL ID`, the id printed as a number; no way to stop a command, and no blocking tree.
        assert!(engine.cancel.is_none() && !engine.blocking() && engine.locks.is_none());
        let kill = engine.action(ActionKind::Kill).unwrap();
        assert_eq!(kill.statement(&worker.target).as_deref(), Some("CLIENT KILL ID 5"));
        assert_eq!(kill.statement(&Target::Text("5 SKIPME no".into())), None);
        assert_eq!((redis_field("id=8 name= age=3", "age"), redis_field("id=8 name= age=3", "name"), redis_field("id=8", "ag")), (Some("3"), Some(""), None));
        // A line with no id is an error, not a row.
        assert!(engine.rows(&answer(&[&["addr=1.2.3.4:5 age=1", "0"]])).is_err());
    }

    #[test]
    fn oracle_statements_take_only_a_sid_and_a_serial() {
        let engine = ProcessEngine::of(ConnectionKind::Oracle).expect("Oracle has a process list");
        let target = Target::Text("42,1337".into());
        assert_eq!(engine.cancel.as_ref().unwrap().statement(&target).as_deref(), Some("ALTER SYSTEM CANCEL SQL '42,1337'"));
        assert_eq!(engine.kill.as_ref().unwrap().statement(&target).as_deref(), Some("ALTER SYSTEM KILL SESSION '42,1337' IMMEDIATE"));
        for bad in ["42", "42,", "a,1", "1,2'; DROP USER x --", "1,2,3"] {
            assert_eq!(engine.kill.as_ref().unwrap().statement(&Target::Text(bad.into())), None, "{bad}");
        }
        assert_eq!(engine.kill.as_ref().unwrap().statement(&Target::Number(42)), None);
        assert!(engine.list.contains("v$session"));
    }

    #[test]
    fn db2_lists_connections_with_their_longest_statement_and_can_only_end_them() {
        let engine = ProcessEngine::of(ConnectionKind::Db2).expect("Db2 has a process list");
        assert!(engine.list.contains("MON_GET_CONNECTION") && engine.list.contains("MON_CURRENT_SQL") && engine.list.contains("MON_GET_APPLICATION_HANDLE()"));
        // handle, user, state, host, application, connected, elapsed seconds, own, activity state, statement.
        let rows = engine
            .rows(&answer(&[
                &["31", "APP", "UOWWAIT", "10.0.0.5", "java", "2026-12-08 06:00:00", "0", "0", "", ""],
                &["32", "REPORT", "UOWEXEC", "10.0.0.6", "db2bp", "2026-12-08 06:01:00", "12.5", "0", "EXECUTING", "SELECT * FROM orders"],
                &["33", "DB2INST1", "UOWEXEC", "10.0.0.7", "tablex", "2026-12-08 06:02:00", "0", "1", "EXECUTING", "SELECT 1 FROM sysibm.sysdummy1"],
            ]))
            .unwrap();
        // The statement that has run longest first, then the one of the app, then the session that waits for a request.
        assert_eq!(rows.iter().map(ProcessRow::key).collect::<Vec<_>>(), ["32", "33", "31"]);
        assert!(!rows[0].idle && !rows[0].cells[3].is_empty() && rows[2].idle && rows[2].resting && rows[2].cells[3].is_empty());
        assert!(rows[1].own && rows[1].cells[0].contains("(this app)"));
        assert_eq!(rows[0].query.as_ref(), "SELECT * FROM orders");
        // Kill takes the application handle, nothing else; there is no cancel.
        assert!(engine.cancel.is_none());
        assert_eq!(engine.kill.as_ref().unwrap().statement(&Target::Number(32)).as_deref(), Some("CALL SYSPROC.ADMIN_CMD('FORCE APPLICATION (32)')"));
        assert_eq!(engine.kill.as_ref().unwrap().statement(&Target::Text("32".into())), None);
        // A handle that is not a number is no row.
        assert!(engine.rows(&answer(&[&["x", "APP", "UOWWAIT", "", "", "", "0", "0", "", ""]])).is_err());
    }

    #[test]
    fn db2_lock_waits_say_who_blocks_whom() {
        let engine = ProcessEngine::of(ConnectionKind::Db2).unwrap();
        assert_eq!(engine.waits.len(), 1);
        assert!(engine.waits[0].contains("SYSIBMADM.MON_LOCKWAITS") && engine.waits[0].contains("HLD_APPLICATION_HANDLE"));
        let mut rows = engine
            .rows(&answer(&[
                &["31", "APP", "UOWWAIT", "", "", "", "0", "0", "", ""],
                &["32", "REPORT", "UOWEXEC", "", "", "", "8", "0", "EXECUTING", "UPDATE orders SET total = 0"],
            ]))
            .unwrap();
        // Session 32 waits on 31 for a row lock of SHOP.ORDERS.
        engine.apply_waits(&mut rows, &answer(&[&["32", "31", "8", "SHOP.ORDERS", "", "ROW", "row"]])).unwrap();
        let waiting = rows.iter().find(|row| row.key() == "32").unwrap();
        let blocker = rows.iter().find(|row| row.key() == "31").unwrap();
        assert_eq!(waiting.blocked_by, [31]);
        assert_eq!(waiting.cells[4].as_ref(), "31");
        assert_eq!(blocker.blocks, 1);
        assert!(blocker.cells[4].contains('1'));
    }

    #[test]
    fn firebird_lists_attachments_with_their_running_statement_and_cancels_or_ends_them_by_number() {
        let engine = ProcessEngine::of(ConnectionKind::Firebird).expect("Firebird has a process list");
        assert!(engine.list.contains("MON$ATTACHMENTS") && engine.list.contains("MON$STATEMENTS") && engine.list.contains("MON$SYSTEM_FLAG = 0"));
        assert!(engine.list.contains("CURRENT_CONNECTION"));
        // The start times are cast to a plain TIMESTAMP first: Firebird 4 and 5 give them a time zone, and the text of a long zone name overflows.
        assert!(engine.list.contains("CAST(CAST(a.MON$TIMESTAMP AS TIMESTAMP) AS VARCHAR(24))") && engine.list.contains("CAST(CAST(t.STARTED AS TIMESTAMP) AS VARCHAR(24))"));
        assert!(!engine.list.contains("VARCHAR(40)"));
        let rows = engine
            .rows(&answer(&[
                &["12", "APP", "idle", "0", "10.0.0.5/50321", "/opt/app/bin/orders", "2026-12-10 09:00:00", "2026-12-10 09:30:00", "0", ""],
                &["13", "REPORT", "active", "42", "10.0.0.6/50999", "isql", "2026-12-10 09:01:00", "", "0", "SELECT * FROM orders\n  WHERE total > 100"],
                &["14", "SYSDBA", "active", "0", "127.0.0.1/40000", "tablex", "2026-12-10 09:02:00", "2026-12-10 09:02:00", "1", "SELECT 1 FROM MON$ATTACHMENTS"],
            ]))
            .unwrap();
        // The longest statement first, then the app's own, then the attachment that waits for its next request.
        assert_eq!(rows.iter().map(ProcessRow::key).collect::<Vec<_>>(), ["13", "14", "12"]);
        assert!(!rows[0].idle && rows[0].cells[3].as_ref() != "" && rows[2].idle && rows[2].resting && rows[2].cells[3].is_empty());
        assert_eq!(rows[0].query.as_ref(), "SELECT * FROM orders WHERE total > 100");
        assert!(rows[1].own && rows[1].cells[0].contains("(this app)"));
        assert_eq!((rows[2].cells[7].as_ref(), rows[2].cells[8].as_ref()), ("2026-12-10 09:00:00", "2026-12-10 09:30:00"));
        assert!(!engine.blocking());
        assert_eq!(engine.columns.len(), rows[0].cells.len());
        // The attachment number is printed as a number, and the app's own attachment is excluded by the statement itself.
        let cancel = engine.cancel.as_ref().unwrap().statement(&Target::Number(13)).unwrap();
        assert_eq!(cancel, "DELETE FROM MON$STATEMENTS WHERE MON$ATTACHMENT_ID = 13 AND MON$STATE = 1 AND MON$ATTACHMENT_ID <> CURRENT_CONNECTION");
        let kill = engine.kill.as_ref().unwrap().statement(&Target::Number(13)).unwrap();
        assert_eq!(kill, "DELETE FROM MON$ATTACHMENTS WHERE MON$ATTACHMENT_ID = 13 AND MON$ATTACHMENT_ID <> CURRENT_CONNECTION");
        assert_eq!(engine.kill.as_ref().unwrap().statement(&Target::Text("13 OR 1=1".into())), None);
        assert_eq!(engine.cancel.as_ref().unwrap().statement(&Target::Text("13".into())), None);
        // An id that is not a number is no row.
        assert!(engine.rows(&answer(&[&["x", "APP", "idle", "0", "", "", "", "", "0", ""]])).is_err());
    }
}
