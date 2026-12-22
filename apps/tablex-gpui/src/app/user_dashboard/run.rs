//! Running one widget: the read guard, the sessions, the blocking read and the chart's prepare step. Everything here is blocking and
//! runs off the UI thread (`smol::unblock`); the caller owns the cancel flag and the stale-answer check.
//!
//! **Sessions.** A dashboard reads through sessions of its own (`secondary_session_spec`: the connection's profile, credentials and
//! tunnel), never a SQL tab's: a widget must not queue behind a running query nor join a manual transaction, and the driver's
//! read-only run (`payload.read_only`) needs a session with no transaction of the user's. They are kept in a small pool per
//! connection, so a refresh is a query and not a login; one that fails is dropped, and they all go with the tab.
//!
//! **Reads only.** A statement is refused before anything is sent unless it is a single pure read: SQL by the driver kit's
//! classifier (a script, a write, `SELECT ... INTO`, a data-modifying CTE), a MongoDB script unless it is one `find` or one
//! read-only `aggregate`, a Redis command unless it is one of the read verbs, a Kafka command unless it only reads. SQL also goes with `read_only` set where the driver
//! has the capability, so the server refuses what a lexer cannot see (a function with side effects).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use arrow_array::RecordBatch;
use engine_connect::dashboard::{View, Widget};
use engine_driver_kit::sql::SqlLexOptions;

use super::super::accounts::{CancelOperation, DriverCatalog};
use super::super::structure_edit::apply::SessionSpec;
use crate::chart_data::{self, ChartIssue, ChartModel, ChartSource};
use crate::connections::ConnectionKind;
use crate::sql_account::catalog::ReadError;
use crate::user_dashboard::spec;

/// Sessions kept idle per connection.
const POOL_IDLE: usize = 4;

/// What a widget reads and how.
pub(in crate::app) enum Language {
    Sql(SqlLexOptions),
    Mongo,
    Redis,
    /// Filters are written in as SQL values are (`'…'` is a text of the Kafka language too); the command is judged as Kafka's.
    Kafka(SqlLexOptions),
}

impl Language {
    pub(in crate::app) fn of(kind: ConnectionKind, lex: SqlLexOptions) -> Self {
        match kind {
            ConnectionKind::Mongodb => Self::Mongo,
            ConnectionKind::Redis => Self::Redis,
            ConnectionKind::Kafka => Self::Kafka(lex),
            _ => Self::Sql(lex),
        }
    }
}

/// The statement is not a single pure read: why, in words for the widget.
pub(in crate::app) fn refusal(language: &Language, statement: &str) -> Option<String> {
    match language {
        Language::Sql(lex) => {
            let class = engine_driver_kit::sql::classify(statement, lex);
            if class.single().is_none() {
                return Some(t!("user_dashboard.refuse_script").into_owned());
            }
            if let Some(why) = class.read_only_refusal() {
                return Some(t!("user_dashboard.refuse_write", why = why).into_owned());
            }
            (!class.pageable).then(|| t!("user_dashboard.refuse_not_select").into_owned())
        }
        Language::Mongo => match crate::mongo_script::classify(statement) {
            crate::mongo_script::ScriptKind::Read(_) | crate::mongo_script::ScriptKind::Aggregate(_) => None,
            crate::mongo_script::ScriptKind::Empty(_) => Some(t!("user_dashboard.refuse_empty").into_owned()),
            crate::mongo_script::ScriptKind::Shell => Some(t!("user_dashboard.refuse_mongo").into_owned()),
        },
        // One command that reads (`CONSUME`, `SHOW`, `DESCRIBE`, `LAG`); the parser refuses a second one.
        Language::Kafka(_) => match engine_driver_kit::kafka::parse(statement) {
            Ok(command) if command.class() == engine_driver_kit::kafka::Class::Read => None,
            Ok(command) => Some(t!("user_dashboard.refuse_write", why = command.verb()).into_owned()),
            Err(error) => Some(error),
        },
        Language::Redis => {
            let command = statement.trim();
            if command.is_empty() {
                Some(t!("user_dashboard.refuse_empty").into_owned())
            } else if command.contains('\n') {
                Some(t!("user_dashboard.refuse_redis_script").into_owned())
            } else if !crate::redis::is_read_only(command) {
                Some(t!("user_dashboard.refuse_redis").into_owned())
            } else {
                None
            }
        }
    }
}

/// What a widget shows once it has read.
pub(in crate::app) enum Shown {
    Chart(Result<Arc<ChartModel>, ChartIssue>),
    Number(Option<String>),
    Table,
}

/// The answer of one run: the rows (shared, never copied), and what the view makes of them.
pub(in crate::app) struct WidgetData {
    pub(in crate::app) source: ChartSource,
    pub(in crate::app) batches: Vec<Arc<RecordBatch>>,
    pub(in crate::app) rows: usize,
    pub(in crate::app) truncated: bool,
    pub(in crate::app) millis: u64,
    pub(in crate::app) shown: Shown,
}

impl WidgetData {
    /// Builds what the widget's view needs from the rows; runs on the worker (the chart's prepare step is the heavy part).
    pub(in crate::app) fn new(widget: &Widget, batch: RecordBatch, types: &[Option<String>], truncated: bool, millis: u64, max_points: usize, cancel: &AtomicBool) -> Self {
        let batches = vec![Arc::new(batch)];
        let source = ChartSource::with_types(&batches, types).partial(truncated);
        let rows = source.rows();
        let shown = match widget.view_kind() {
            View::Number => Shown::Number(spec::number_text(&batches, source.columns(), &widget.columns)),
            View::Table => Shown::Table,
            _ => match spec::chart_spec(widget, &source) {
                Some(chart) => Shown::Chart(chart_data::prepare(&source, &chart, max_points, cancel).map(Arc::new)),
                None => Shown::Table,
            },
        };
        Self { source, batches, rows, truncated, millis, shown }
    }
}

/// What a worker needs to run one widget (everything resolved on the UI thread).
pub(in crate::app) struct Job {
    pub(in crate::app) widget: Widget,
    pub(in crate::app) connection: String,
    pub(in crate::app) kind: ConnectionKind,
    pub(in crate::app) database: String,
    /// The text to send: the query with the filters written in. Already checked by [`refusal`].
    pub(in crate::app) statement: String,
    pub(in crate::app) spec: Result<SessionSpec, String>,
    /// The driver can run SQL read-only.
    pub(in crate::app) read_only: bool,
    pub(in crate::app) max_points: usize,
    pub(in crate::app) cancelled: Arc<AtomicBool>,
    /// Where the cancel of the statement in flight is kept.
    pub(in crate::app) cancel: Arc<Mutex<Option<CancelOperation>>>,
    /// [`Pool::releases`] of the connection when the job was made: its session spec is of that time.
    pub(in crate::app) releases: u64,
}

/// How a run is done: the driver's, or a test double.
pub(in crate::app) type Runner = Arc<dyn Fn(Job) -> Result<WidgetData, String> + Send + Sync>;

/// The idle sessions of a dashboard, by connection.
#[derive(Default)]
pub(in crate::app) struct Pool {
    idle: Mutex<HashMap<String, Sessions>>,
}

/// One connection's idle sessions, and how many times the connection was released. A run is made with that count: after a release
/// (the connection may have been edited to another server meanwhile) its session is neither used again nor kept.
#[derive(Default)]
struct Sessions {
    releases: u64,
    idle: Vec<DriverCatalog>,
}

impl Pool {
    fn sessions(&self) -> std::sync::MutexGuard<'_, HashMap<String, Sessions>> {
        self.idle.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// How many times `connection` was released.
    pub(in crate::app) fn releases(&self, connection: &str) -> u64 {
        self.sessions().get(connection).map_or(0, |sessions| sessions.releases)
    }

    fn take(&self, connection: &str, releases: u64) -> Option<DriverCatalog> {
        self.sessions().get_mut(connection).filter(|sessions| sessions.releases == releases).and_then(|sessions| sessions.idle.pop())
    }

    /// Keeps the session of a run made at `releases`. `false`: the connection was released since, and the session is dropped here
    /// (on the run's worker thread).
    fn give_back(&self, connection: &str, releases: u64, session: DriverCatalog) -> bool {
        let mut all = self.sessions();
        let sessions = all.entry(connection.to_owned()).or_default();
        if sessions.releases != releases {
            drop(all);
            drop(session);
            return false;
        }
        if sessions.idle.len() < POOL_IDLE {
            sessions.idle.push(session);
        }
        true
    }

    /// The connection is closing: its idle sessions go (on a worker thread, a disconnect is a round trip).
    pub(in crate::app) fn release_connection(&self, connection: &str) {
        let mut all = self.sessions();
        let sessions = all.entry(connection.to_owned()).or_default();
        sessions.releases += 1;
        let taken = std::mem::take(&mut sessions.idle);
        drop(all);
        if !taken.is_empty() {
            std::thread::spawn(move || drop(taken));
        }
    }

    /// Lets go of every idle session (the tab closes): on a worker thread.
    pub(in crate::app) fn release(&self) {
        let taken: Vec<DriverCatalog> = self.sessions().drain().flat_map(|(_, sessions)| sessions.idle).collect();
        if !taken.is_empty() {
            std::thread::spawn(move || drop(taken));
        }
    }
}

/// Cancels the statement in flight (a round trip: off the UI thread).
pub(in crate::app) fn cancel_off_thread(cancel: &Arc<Mutex<Option<CancelOperation>>>) {
    let taken = cancel.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
    if let Some(cancel) = taken {
        std::thread::spawn(move || cancel());
    }
}

/// Runs `job` on a session of the pool (opened from the job's spec when none is idle). Blocking.
pub(in crate::app) fn run_on_driver(pool: &Pool, job: Job) -> Result<WidgetData, String> {
    let started = Instant::now();
    let Job { widget, connection, kind, database, statement, spec, read_only, max_points, cancelled, cancel, releases } = job;
    if cancelled.load(Ordering::Relaxed) {
        return Err(t!("user_dashboard.cancelled").into_owned());
    }
    // Released while it waited for a worker: its spec is of the connection as it was.
    let closed = || t!("user_dashboard.connection_closed").into_owned();
    if pool.releases(&connection) != releases {
        return Err(closed());
    }
    let mut session = match pool.take(&connection, releases) {
        Some(session) => session,
        None => DriverCatalog::open(spec?).map_err(|error| error.to_string())?,
    };
    let limit = u64::from(widget.row_limit());
    let register = {
        let cancel = Arc::clone(&cancel);
        move |operation: CancelOperation| *cancel.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(operation)
    };
    let read = match kind {
        ConnectionKind::Mongodb => {
            let (collection, payload, request) = match crate::mongo_script::classify(&statement) {
                crate::mongo_script::ScriptKind::Read(find) => {
                    let script = engine_mongo_script::normalized_read_script(&statement).unwrap_or_else(|_| statement.clone());
                    (find.collection, serde_json::json!({ "script": script }), "mongo_script")
                }
                crate::mongo_script::ScriptKind::Aggregate(aggregate) => (aggregate.collection.clone(), crate::mongo_script::aggregate_payload(&aggregate), "mongo_aggregate"),
                _ => return Err(t!("user_dashboard.refuse_mongo").into_owned()),
            };
            session.query_batch(request, Some(database), Some(collection), limit, payload, Some(&register))
        }
        ConnectionKind::Redis => session.query_batch("redis.command", None, None, limit, crate::redis::command_payload(statement.trim(), false), Some(&register)),
        _ => {
            let mut payload = serde_json::json!({ "sql": statement });
            if read_only {
                payload["read_only"] = true.into();
            }
            session.query_batch("sql", Some(database).filter(|database| !database.is_empty()), None, limit, payload, Some(&register))
        }
    };
    cancel.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
    match read {
        Ok(rows) => {
            // What a released session read is not shown: it may be another server's.
            if !pool.give_back(&connection, releases, session) {
                return Err(closed());
            }
            let millis = started.elapsed().as_millis() as u64;
            Ok(WidgetData::new(&widget, rows.batch, &rows.types, rows.truncated, millis, max_points, &cancelled))
        }
        // The session may be in any state after a failure: it is dropped, the next run connects again.
        Err(error) => Err(if cancelled.load(Ordering::Relaxed) { t!("user_dashboard.cancelled").into_owned() } else { read_error(&error) }),
    }
}

fn read_error(error: &ReadError) -> String {
    crate::sessions::redact_secrets(&error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sql(statement: &str) -> Option<String> {
        refusal(&Language::Sql(SqlLexOptions::postgres()), statement)
    }

    #[test]
    fn a_single_select_passes_and_everything_that_could_change_data_is_refused() {
        assert_eq!(sql("SELECT a, count(*) FROM t GROUP BY a"), None);
        assert_eq!(sql("WITH x AS (SELECT 1) SELECT * FROM x"), None);
        for write in [
            "INSERT INTO t VALUES (1)",
            "UPDATE t SET a = 1",
            "DELETE FROM t",
            "DROP TABLE t",
            "TRUNCATE t",
            "CREATE TABLE x AS SELECT 1",
            "SELECT * INTO x FROM t",
            "WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d",
            "SELECT 1; DELETE FROM t",
            "BEGIN",
            "COMMIT",
            "SET search_path = x",
            "CALL do_it()",
            "",
        ] {
            assert!(sql(write).is_some(), "{write:?} must be refused");
        }
    }

    #[test]
    fn kafka_runs_one_command_that_reads_and_nothing_else() {
        let kafka = |text: &str| refusal(&Language::of(ConnectionKind::Kafka, SqlLexOptions::postgres()), text);
        for read in ["CONSUME orders", "CONSUME orders FILTER 'x';", "SHOW TOPICS", "DESCRIBE GROUP g", "LAG g"] {
            assert_eq!(kafka(read), None, "{read}");
        }
        for other in ["DELETE TOPIC t", "PRODUCE t VALUE 'x'", "CREATE TOPIC t", "SHOW TOPICS; DELETE TOPIC t", "SELECT 1", ""] {
            assert!(kafka(other).is_some(), "{other:?} must be refused");
        }
    }

    #[test]
    fn mongodb_runs_one_find_or_one_read_aggregate_and_nothing_else() {
        let mongo = |text: &str| refusal(&Language::Mongo, text);
        assert_eq!(mongo("db.orders.find({status: \"paid\"}).limit(10)"), None);
        assert_eq!(mongo("db.orders.aggregate([{$group: {_id: \"$region\", n: {$sum: 1}}}])"), None);
        for refused in ["db.orders.insertOne({a: 1})", "db.orders.deleteMany({})", "db.orders.drop()", "db.orders.aggregate([{$out: \"x\"}])", "db.orders.updateOne({}, {$set: {a: 1}})", ""] {
            assert!(mongo(refused).is_some(), "{refused:?} must be refused");
        }
    }

    #[test]
    fn the_forms_the_live_tests_use_are_reads() {
        let mut refused: Vec<String> = Vec::new();
        let mongo = |text: &str| refusal(&Language::Mongo, text);
        for text in [
            "db.c.find({n: {$gte: 2}}).sort({n: 1})",
            "db.c.find({tag: \"x'y\\\"z\"})",
            "db.c.find({n: {$gte: 2}})",
            "db.c.aggregate([{$group: {_id: null, total: {$sum: \"$n\"}}}])",
        ] {
            if mongo(text).is_some() {
                refused.push(text.to_owned());
            }
        }
        let redis = |text: &str| refusal(&Language::Redis, text);
        for text in ["SCAN 0 MATCH tablex_dash_ab12* COUNT 1000", "GET \"tablex_dash_ab12\"", "DBSIZE", "TTL a", "EXISTS a", "SCAN 0", "TYPE a", "LRANGE a 0 -1", "SMEMBERS a", "ZRANGE a 0 -1", "INFO", "HGETALL a"] {
            if redis(text).is_some() {
                refused.push(text.to_owned());
            }
        }
        assert!(refused.is_empty(), "refused reads: {refused:#?}");
    }

    #[test]
    fn redis_runs_one_read_command() {
        let redis = |text: &str| refusal(&Language::Redis, text);
        assert_eq!(redis("DBSIZE"), None);
        assert_eq!(redis("GET greeting"), None);
        assert_eq!(redis("HGETALL user:1"), None);
        for refused in ["SET a 1", "DEL a", "FLUSHALL", "EVAL \"return 1\" 0", "", "GET a\nSET a 1"] {
            assert!(redis(refused).is_some(), "{refused:?} must be refused");
        }
    }
}
