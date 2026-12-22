//! The session a Process List reads and acts through.
//!
//! **A session of its own**, opened from the connection's profile exactly as the Users & Privileges tab and the structure apply open
//! theirs (`secondary_session_spec`: the same credentials, TLS and SSH tunnel) and never a SQL tab's: a SQL tab may hold a manual
//! transaction, and a `KILL` or a `SELECT` joined into it would be part of it (and wait for its locks). It also keeps working when
//! every editor session is busy or blocked, which is when a Process List is wanted most.
//!
//! The tab keeps that one session for as long as it lives, so an auto refresh every 2 seconds is a query, not a login; it opens
//! when the first read or action needs it, goes after a failure (the next one connects again) and with the tab. Everything runs
//! off the UI thread, one request at a time.

use std::sync::{Arc, Mutex};

use super::super::accounts::{CancelOperation, DriverCatalog};
use super::super::dashboard::Cancel;
use super::super::redis_session::{node_texts, text_reply, DriverRedisSession};
use super::super::structure_edit::apply::SessionSpec;
use super::engine::redis_field;
use crate::connections::ConnectionKind;
use crate::grid_arrow::{ArrowCellReader, BinaryDisplay};
use crate::sql_account::catalog::{ReadError, TextRows};

/// What a Process List asks of its session. The statement is what the engine of the kind says it is: SQL, a MongoDB command (a JSON
/// document, run on `admin`), or a Redis command line.
pub(in crate::app) trait ProcessSession: Send {
    /// A read, as text.
    fn rows(&mut self, sql: &str) -> Result<TextRows, ReadError>;
    /// An action: runs, and drops what it answers.
    fn run(&mut self, sql: &str) -> Result<(), ReadError>;
}

/// MongoDB: `$currentOp` and `killOp` through the driver's raw commands, as the dashboard's `serverStatus` is.
struct MongoProcess(DriverCatalog, Cancel);

/// What the tab calls when a read takes too long: keeps the cancel of the statement in flight in `cancel`.
fn keep_cancel(cancel: &Cancel) -> impl Fn(CancelOperation) + '_ {
    move |operation| *cancel.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(operation)
}

fn forget_cancel(cancel: &Cancel) {
    cancel.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
}

impl MongoProcess {
    /// The reply of `command` (relaxed JSON: plain numbers), an error in the server's own words when it answers `ok: 0`. A read can be
    /// cancelled through the tab's [`Cancel`].
    fn command(&mut self, command: &str, read_only: bool) -> Result<serde_json::Value, ReadError> {
        let command: serde_json::Value = serde_json::from_str(command).map_err(|error| ReadError::Malformed(error.to_string()))?;
        let started = keep_cancel(&self.1);
        let reply = self.0.mongo_admin_command(command, read_only, read_only.then_some(&started as &dyn Fn(CancelOperation)));
        forget_cancel(&self.1);
        let reply = crate::cell_value::relaxed_ejson(&reply?);
        match reply["ok"].as_f64() {
            Some(ok) if ok != 0.0 => Ok(reply),
            Some(_) => Err(ReadError::from_server(reply["errmsg"].as_str().unwrap_or("the server refused the command").to_owned())),
            None => Err(ReadError::Malformed("the server did not answer".into())),
        }
    }
}

impl ProcessSession for MongoProcess {
    /// One row per operation: its document, as JSON text.
    fn rows(&mut self, command: &str) -> Result<TextRows, ReadError> {
        let reply = self.command(command, true)?;
        let batch = reply["cursor"]["firstBatch"].as_array().ok_or_else(|| ReadError::Malformed("the server did not answer a list of operations".into()))?;
        Ok(batch.iter().map(|operation| vec![Some(operation.to_string())]).collect())
    }

    fn run(&mut self, command: &str) -> Result<(), ReadError> {
        self.command(command, false).map(|_| ())
    }
}

/// Redis and Valkey: `CLIENT LIST` and `CLIENT KILL ID` through the driver's commands path.
struct RedisProcess {
    redis: DriverRedisSession,
    /// The id of the client this session is (`CLIENT ID`, asked once); `Some(None)`: the server does not say (before Redis 5).
    own: Option<Option<String>>,
}

impl RedisProcess {
    fn own_id(&mut self) -> Option<&str> {
        self.own
            .get_or_insert_with(|| {
                let batch = self.redis.query("redis.command", crate::redis::command_payload("CLIENT ID", false), 0).ok()?;
                let reader = ArrowCellReader::new(batch.column_by_name("value")?.as_ref(), BinaryDisplay::Hex);
                (batch.num_rows() == 1 && !reader.is_null(0)).then(|| reader.text(0, &mut String::new()).trim().to_owned())
            })
            .as_deref()
    }
}

impl ProcessSession for RedisProcess {
    /// One row per client: its line of `CLIENT LIST`, and `1` when it is this session.
    fn rows(&mut self, command: &str) -> Result<TextRows, ReadError> {
        let batch = self.redis.query("redis.command", crate::redis::command_payload_each(command, false, "nodes"), 0).map_err(too_old_for_clients)?;
        // Every node of a cluster lists its own clients, and a client's id is its node's. This session has one connection to each
        // node, the one that listed: `CLIENT ID` on each node says which line is the app's own.
        let nodes = node_texts(&batch);
        if !nodes.is_empty() {
            let own: std::collections::HashMap<String, String> = self
                .redis
                .query("redis.command", crate::redis::command_payload_each("CLIENT ID", false, "nodes"), 0)
                .map(|ids| node_texts(&ids).into_iter().map(|(node, id)| (node, id.trim().to_owned())).collect())
                .unwrap_or_default();
            return Ok(nodes
                .iter()
                .flat_map(|(node, text)| {
                    let own_id = own.get(node).cloned();
                    text.lines().filter(|line| !line.trim().is_empty()).map(move |line| {
                        let mine = own_id.as_deref().is_some_and(|id| redis_field(line, "id") == Some(id));
                        vec![Some(format!("node={node} {line}")), Some(if mine { "1" } else { "0" }.to_owned())]
                    })
                })
                .collect());
        }
        let own = self.own_id().map(str::to_owned);
        let text = text_reply(&batch).ok_or_else(|| ReadError::Malformed("CLIENT LIST did not answer a text".into()))?;
        Ok(text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| vec![Some(line.to_owned()), Some(if own.is_some() && redis_field(line, "id") == own.as_deref() { "1" } else { "0" }.to_owned())])
            .collect())
    }

    fn run(&mut self, command: &str) -> Result<(), ReadError> {
        // `ON <node> CLIENT KILL ID <id>`: the id is the one of a client of that node of a cluster.
        let payload = match command.strip_prefix("ON ").and_then(|rest| rest.split_once(' ')) {
            Some((node, command)) => crate::redis::command_payload_on(command, true, node),
            None => crate::redis::command_payload(command, true),
        };
        self.redis.query("redis.command", payload, 0).map(|_| ()).map_err(too_old_for_clients)
    }
}

/// A driver from before the Process List refuses `CLIENT` (it is a command that changes what every command shares); say what to do.
fn too_old_for_clients(error: ReadError) -> ReadError {
    if error.to_string().contains("Redis command blocked") { ReadError::Failed(t!("process_list.redis_driver_too_old").into_owned()) } else { error }
}

/// SQL: the reads tell the tab how to cancel them; the actions (a `KILL`) are quick and never wait on a lock of their own.
struct SqlProcess(DriverCatalog, Cancel);

impl ProcessSession for SqlProcess {
    fn rows(&mut self, sql: &str) -> Result<TextRows, ReadError> {
        let started = |operation: CancelOperation| -> Result<(), ReadError> {
            keep_cancel(&self.1)(operation);
            Ok(())
        };
        let rows = self.0.rows_with(sql, Some(&started));
        forget_cancel(&self.1);
        rows
    }

    fn run(&mut self, sql: &str) -> Result<(), ReadError> {
        DriverCatalog::run(&mut self.0, sql)
    }
}

/// Test double: makes the session a tab asks for.
#[cfg(test)]
pub(in crate::app) type InjectedSession = dyn Fn() -> Box<dyn ProcessSession> + Send + Sync;

/// How to open the session, when the tab has none.
pub(in crate::app) enum SessionSource {
    /// The spec, and the kind of the connection (what is sent over the session depends on it).
    Driver(Box<SessionSpec>, ConnectionKind),
    #[cfg(test)]
    Injected(Arc<InjectedSession>),
}

impl SessionSource {
    fn open(self, cancel: &Cancel) -> Result<Box<dyn ProcessSession>, ReadError> {
        match self {
            Self::Driver(spec, ConnectionKind::Redis) => Ok(Box::new(RedisProcess { redis: DriverRedisSession(DriverCatalog::open(*spec)?), own: None })),
            Self::Driver(spec, ConnectionKind::Mongodb) => Ok(Box::new(MongoProcess(DriverCatalog::open(*spec)?, Arc::clone(cancel)))),
            Self::Driver(spec, _) => Ok(Box::new(SqlProcess(DriverCatalog::open(*spec)?, Arc::clone(cancel)))),
            #[cfg(test)]
            Self::Injected(make) => Ok(make()),
        }
    }
}

/// The tab's session, once it has one.
pub(in crate::app) type Slot = Arc<Mutex<Option<Box<dyn ProcessSession>>>>;

/// Runs `work` on the tab's session (opened from `source` if there is none), blocking: call it off the UI thread. A failed request
/// drops the session, so the next one starts from a new connection.
pub(in crate::app) fn with_session<T>(
    slot: &Slot,
    cancel: &Cancel,
    source: Result<SessionSource, String>,
    work: impl FnOnce(&mut dyn ProcessSession) -> Result<T, ReadError>,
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
    let session = guard.as_mut().expect("opened above");
    let result = work(&mut **session);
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
