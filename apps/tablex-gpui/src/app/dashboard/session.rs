//! The session a dashboard reads through.
//!
//! **One session of its own**, opened from the connection's profile exactly as the Process List and Find Data open theirs
//! (`secondary_session_spec`: the same credentials, TLS and SSH tunnel) and never a SQL tab's: a sample must not queue behind a
//! running query, nor join a manual transaction. Every statement it sends is a plain read.
//!
//! The tab keeps the session for as long as it lives, so a sample every second is a query, not a login. It opens when the first
//! sample needs it, goes after a failed sample (the next one connects again) and with the tab. Everything runs off the UI thread, one
//! sample at a time. A sample that takes too long is cancelled through [`Cancel`] (SQL servers and MongoDB; Redis answers `INFO` from
//! memory).

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use super::super::accounts::{CancelOperation, DriverCatalog};
use super::super::redis_session::{text_reply, DriverRedisSession};
use super::super::structure_edit::apply::SessionSpec;
use super::engine::{Clock, Family, Probe};
use crate::sql_account::catalog::{ReadError, TextRows};

/// What a dashboard asks of its session.
pub(in crate::app) trait DashSession: Send {
    /// A read, as text (SQL servers).
    fn rows(&mut self, sql: &str) -> Result<TextRows, ReadError>;
    /// `INFO` (Redis): the server's report.
    fn redis_info(&mut self) -> Result<String, ReadError>;
    /// `serverStatus` (MongoDB): the server's reply document, as the driver gives it (canonical Extended JSON).
    fn server_status(&mut self) -> Result<serde_json::Value, ReadError>;
    /// A read with the names of its columns (SQL servers): a `SHOW` statement answers by name, and the order differs between versions.
    /// Only the Replication section asks; a session that cannot says so.
    fn named_rows(&mut self, _sql: &str) -> Result<(Vec<String>, TextRows), ReadError> {
        Err(ReadError::Malformed("this session cannot name columns".into()))
    }
    /// One read command of MongoDB on `database` (the Replication section's `replSetGetStatus`, and the oplog on `local`): the reply
    /// document, as the driver gives it. A refusal of the server (`ok: 0`) is a reply.
    fn mongo_command(&mut self, _database: &str, _command: serde_json::Value) -> Result<serde_json::Value, ReadError> {
        Err(ReadError::Malformed("this is not a MongoDB session".into()))
    }
}

/// Where the cancel of the statement in flight is kept: the tab calls it when the sample has taken too long.
pub(in crate::app) type Cancel = Arc<Mutex<Option<CancelOperation>>>;

/// Takes the cancel of the statement in flight out of `cancel` and runs it on a worker thread: it can be a network round trip, so
/// the UI thread never calls it.
pub(in crate::app) fn cancel_off_thread(cancel: &Cancel) {
    let taken = cancel.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
    if let Some(cancel) = taken {
        std::thread::spawn(move || cancel());
    }
}

/// The session and what it has learned about its server.
pub(in crate::app) struct Live {
    session: Box<dyn DashSession>,
    pub(in crate::app) probe: Probe,
}

impl Live {
    pub(in crate::app) fn session(&mut self) -> (&mut dyn DashSession, &mut Probe) {
        (&mut *self.session, &mut self.probe)
    }
}

/// A session of the driver: SQL, Redis commands, or MongoDB commands.
enum DriverDash {
    Sql(DriverCatalog),
    Redis(DriverRedisSession),
    Mongo(DriverCatalog),
}

struct Driver {
    inner: DriverDash,
    cancel: Cancel,
}

impl DashSession for Driver {
    fn rows(&mut self, sql: &str) -> Result<TextRows, ReadError> {
        let DriverDash::Sql(catalog) = &mut self.inner else { return Err(ReadError::Malformed("this is not a SQL session".into())) };
        let cancel = Arc::clone(&self.cancel);
        let started = move |operation: CancelOperation| -> Result<(), ReadError> {
            *cancel.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(operation);
            Ok(())
        };
        let rows = catalog.rows_with(sql, Some(&started));
        self.cancel.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
        rows
    }

    fn named_rows(&mut self, sql: &str) -> Result<(Vec<String>, TextRows), ReadError> {
        let DriverDash::Sql(catalog) = &mut self.inner else { return Err(ReadError::Malformed("this is not a SQL session".into())) };
        let cancel = Arc::clone(&self.cancel);
        let started = move |operation: CancelOperation| -> Result<(), ReadError> {
            *cancel.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(operation);
            Ok(())
        };
        let rows = catalog.named_rows_with(sql, Some(&started));
        self.cancel.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
        rows
    }

    fn mongo_command(&mut self, database: &str, command: serde_json::Value) -> Result<serde_json::Value, ReadError> {
        let DriverDash::Mongo(catalog) = &mut self.inner else { return Err(ReadError::Malformed("this is not a MongoDB session".into())) };
        let cancel = Arc::clone(&self.cancel);
        let started = move |operation: CancelOperation| *cancel.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(operation);
        let reply = catalog.mongo_command_on(database, command, true, Some(&started));
        self.cancel.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
        reply
    }

    fn redis_info(&mut self) -> Result<String, ReadError> {
        let DriverDash::Redis(redis) = &mut self.inner else { return Err(ReadError::Malformed("this is not a Redis session".into())) };
        // Every master of a cluster answers, and what they report is added up (a replica holds the same keys and answers for
        // the same clients of its own; the masters' numbers are the cluster's). One server answers once, as it always did.
        let batch = redis.query("redis.command", crate::redis::command_payload_each("INFO", false, "masters"), 0)?;
        let nodes = super::super::redis_session::node_texts(&batch);
        if nodes.len() < 2 {
            return nodes.into_iter().next().map(|(_, text)| text).or_else(|| text_reply(&batch)).ok_or_else(|| ReadError::Malformed("INFO did not answer a text".into()));
        }
        Ok(super::engine::add_up_redis_info(nodes.iter().map(|(_, text)| text.as_str())))
    }

    fn server_status(&mut self) -> Result<serde_json::Value, ReadError> {
        let DriverDash::Mongo(catalog) = &mut self.inner else { return Err(ReadError::Malformed("this is not a MongoDB session".into())) };
        // The one command a MongoDB dashboard sends, on `admin`. The sections the charts do not read (replication, lock details,
        // allocator statistics) are left out: they are the big ones.
        let command = serde_json::json!({ "serverStatus": 1, "repl": 0, "locks": 0, "tcmalloc": 0 });
        let cancel = Arc::clone(&self.cancel);
        let started = move |operation: CancelOperation| *cancel.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(operation);
        let reply = catalog.mongo_admin_command(command, true, Some(&started));
        self.cancel.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
        reply
    }
}

/// Test double: what a tab gets for its session, and the clock that stamps its samples.
#[cfg(test)]
pub(in crate::app) struct Injected {
    pub(in crate::app) make: Box<dyn Fn() -> Box<dyn DashSession> + Send + Sync>,
    pub(in crate::app) clock: Clock,
}

/// How to open the session, when the tab has none.
pub(in crate::app) enum SessionSource {
    Driver { spec: Box<SessionSpec>, family: Family },
    #[cfg(test)]
    Injected(Arc<Injected>),
}

/// Seconds on a monotonic clock that starts with the first sample of the process.
pub(super) fn real_clock() -> Clock {
    static BASE: OnceLock<Instant> = OnceLock::new();
    Arc::new(|| BASE.get_or_init(Instant::now).elapsed().as_secs_f64())
}

impl SessionSource {
    /// The clock that stamps a sample read through this source.
    pub(in crate::app) fn clock(&self) -> Clock {
        match self {
            Self::Driver { .. } => real_clock(),
            #[cfg(test)]
            Self::Injected(injected) => Arc::clone(&injected.clock),
        }
    }

    fn open(self, cancel: &Cancel) -> Result<Live, ReadError> {
        let session: Box<dyn DashSession> = match self {
            Self::Driver { spec, family } => {
                let catalog = DriverCatalog::open(*spec)?;
                let inner = match family {
                    Family::Redis => DriverDash::Redis(DriverRedisSession(catalog)),
                    Family::Mongo => DriverDash::Mongo(catalog),
                    _ => DriverDash::Sql(catalog),
                };
                Box::new(Driver { inner, cancel: Arc::clone(cancel) })
            }
            #[cfg(test)]
            Self::Injected(injected) => (injected.make)(),
        };
        Ok(Live { session, probe: Probe::default() })
    }
}

/// The tab's session, once it has one.
pub(in crate::app) type Slot = Arc<Mutex<Option<Live>>>;

/// Runs `work` on the tab's session (opened from `source` if there is none), blocking: call it off the UI thread. A failed request
/// drops the session, so the next one starts from a new connection.
pub(in crate::app) fn with_session<T>(
    slot: &Slot,
    source: Result<SessionSource, String>,
    cancel: &Cancel,
    work: impl FnOnce(&mut Live) -> Result<T, ReadError>,
) -> Result<T, ReadError> {
    let mut guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    // A connection that is not open has no session either: nothing goes through one that is left from before.
    let source = source.map_err(|why| {
        *guard = None;
        ReadError::Failed(why)
    })?;
    if guard.is_none() {
        *guard = Some(source.open(cancel)?);
    }
    let live = guard.as_mut().expect("opened above");
    let result = work(live);
    if result.is_err() {
        *guard = None;
    }
    result
}

/// Lets go of the session without waiting for the server (a disconnect is a network round trip). The tab gets an empty slot; the
/// old one is dropped on a worker thread, or by the thread of the request still using it, which is then the last to hold it.
pub(in crate::app) fn release(slot: &mut Slot) {
    let old = std::mem::take(slot);
    std::thread::spawn(move || drop(old));
}
