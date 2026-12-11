//! Reading the roles, memberships and privileges of a connection, on a session of its own and off the UI thread.
//!
//! A load opens a second session of the connection (the one a structure apply uses: its own profile, credentials and tunnel),
//! runs the catalog queries of `sql_account::catalog` on it, and closes it. The window's own session is not used, so a
//! transaction open in a SQL tab is neither joined nor disturbed.

use engine_driver_api::QueryRequest;
use engine_driver_host::DriverSession;

use super::super::structure_edit::apply::SessionSpec;
use crate::connections::ConnectionKind;
use crate::grid_arrow::{ArrowCellReader, BinaryDisplay};
use crate::sql_account::catalog::{self, AccountCatalog, CatalogSession, PrivilegeCatalog, ReadError, TextRows};
use crate::sql_account::{AccountEngine, AccountId};
use crate::sql_ddl::dialect_in_mode;

/// What [`DriverCatalog::query_batch`] read.
pub(in crate::app) struct RowsRead {
    pub(in crate::app) batch: arrow_array::RecordBatch,
    /// The driver's type name of each column.
    pub(in crate::app) types: Vec<Option<String>>,
    /// The driver stopped at the row limit: there are more.
    pub(in crate::app) truncated: bool,
}

/// The most rows one catalog query returns (the roles of a server, the tables the editor lists).
const ROW_LIMIT: u64 = 50_000;

/// What to read.
pub(in crate::app) enum LoadJob {
    Accounts { engine: AccountEngine },
    Privileges { kind: ConnectionKind, sql_mode: String, id: AccountId, database: Option<String> },
}

/// What was read.
pub(in crate::app) enum Loaded {
    Accounts(Box<AccountCatalog>),
    Privileges(Box<PrivilegeCatalog>),
}

/// Cancels the statement that is running (the driver call).
pub(in crate::app) type CancelOperation = std::sync::Arc<dyn Fn() + Send + Sync>;

/// Where the queries go.
pub(in crate::app) enum CatalogSource {
    Driver(Box<SessionSpec>),
    #[cfg(test)]
    Injected(std::sync::Arc<InjectedCatalog>),
}

/// Test double: the session a load reads from, made for the database it is asked for.
#[cfg(test)]
pub(in crate::app) type InjectedCatalog = dyn Fn(Option<&str>) -> Box<dyn CatalogSession + Send> + Send + Sync;

impl CatalogSource {
    /// Runs `job`, blocking: call it off the UI thread.
    pub(in crate::app) fn run(self, job: LoadJob) -> Result<Loaded, ReadError> {
        let database = match &job {
            LoadJob::Privileges { database, .. } => database.clone(),
            LoadJob::Accounts { .. } => None,
        };
        let mut session: Box<dyn CatalogSession> = match self {
            Self::Driver(spec) => {
                let handle = Some(std::sync::Arc::clone(&spec.handle));
                let (session, tunnel) = spec.open().map_err(ReadError::Failed)?;
                Box::new(DriverCatalog { session, database, handle, _tunnel: tunnel })
            }
            #[cfg(test)]
            Self::Injected(make) => {
                let session = make(database.as_deref());
                let session: Box<dyn CatalogSession> = session;
                session
            }
        };
        match job {
            LoadJob::Accounts { engine } => catalog::load_accounts(&mut *session, engine).map(|catalog| Loaded::Accounts(Box::new(catalog))),
            LoadJob::Privileges { kind, sql_mode, id, .. } => {
                let engine = AccountEngine::of(kind).ok_or_else(|| ReadError::Failed(t!("accounts.this_connection_has_no_users_and").into_owned()))?;
                let dialect = dialect_in_mode(kind, &sql_mode).ok_or_else(|| ReadError::Failed(t!("accounts.this_connection_has_no_sql_dialect").into_owned()))?;
                catalog::load_privileges(&mut *session, &*dialect, engine, &id).map(|catalog| Loaded::Privileges(Box::new(catalog)))
            }
        }
    }
}

/// A driver session that answers catalog queries.
pub(in crate::app) struct DriverCatalog {
    session: DriverSession,
    database: Option<String>,
    /// The driver the session belongs to: what cancels one of its operations from another thread.
    handle: Option<std::sync::Arc<engine_driver_host::DriverHandle>>,
    /// Declared last: the tunnel goes after the session has disconnected through it.
    _tunnel: Option<engine_connect::connect::LiveTunnel>,
}

#[cfg(test)]
impl DriverCatalog {
    /// A session of the tests' own (another user of a live server) as a catalog session.
    pub(in crate::app) fn of_session(session: DriverSession) -> Self {
        Self { session, database: None, handle: None, _tunnel: None }
    }

    /// [`Self::of_session`] that can cancel a statement of the session (through the driver `handle` it was opened on).
    pub(in crate::app) fn of_session_on(session: DriverSession, handle: std::sync::Arc<engine_driver_host::DriverHandle>) -> Self {
        Self { session, database: None, handle: Some(handle), _tunnel: None }
    }
}

fn failure(error: &engine_driver_host::LoaderError) -> ReadError {
    let text = crate::sessions::redact_secrets(&error.to_string());
    ReadError::from_server(super::super::data_import::message_of(&text))
}

impl DriverCatalog {
    /// Opens the session `spec` describes (blocking: call it off the UI thread).
    pub(in crate::app) fn open(spec: SessionSpec) -> Result<Self, ReadError> {
        Self::open_in(spec, None)
    }

    /// Like [`Self::open`], with every query sent to `database` (the catalog of a PostgreSQL database is its own).
    pub(in crate::app) fn open_in(spec: SessionSpec, database: Option<String>) -> Result<Self, ReadError> {
        let handle = Some(std::sync::Arc::clone(&spec.handle));
        let (session, tunnel) = spec.open().map_err(ReadError::Failed)?;
        Ok(Self { session, database, handle, _tunnel: tunnel })
    }

    /// The session itself (its metadata calls).
    pub(in crate::app) fn driver_session(&mut self) -> &mut DriverSession {
        &mut self.session
    }

    fn send(&mut self, sql: &str) -> Result<engine_driver_api::QueryPage, ReadError> {
        self.send_with(sql, None)
    }

    /// Sends `sql`; `started` is handed a function that cancels it (callable from any thread) before it is sent, and may refuse.
    fn send_with(&mut self, sql: &str, started: Option<&dyn Fn(CancelOperation) -> Result<(), ReadError>>) -> Result<engine_driver_api::QueryPage, ReadError> {
        let operation = self.session.begin_operation().map_err(|error| failure(&error))?;
        if let (Some(started), Some(handle)) = (started, &self.handle) {
            let (handle, connection_id, operation_id) = (std::sync::Arc::clone(handle), self.session.connection_id(), operation.id());
            started(std::sync::Arc::new(move || {
                let _ = handle.cancel_operation(connection_id, &engine_driver_api::CancelRequest { operation_id });
            }))?;
        }
        let request = QueryRequest {
            kind: "sql".into(),
            operation_id: operation.id(),
            database: self.database.clone(),
            object: None,
            offset: 0,
            limit: ROW_LIMIT,
            payload: serde_json::json!({ "sql": sql, "confirmed": true }),
        };
        let json = serde_json::to_string(&request).map_err(|error| ReadError::Malformed(error.to_string()))?;
        self.session.open_query(&json).map_err(|error| failure(&error))
    }

    /// One raw MongoDB command on `admin` (the driver's `mongo_command`; `read_only` lets the driver refuse anything that writes): the
    /// server's reply document, as canonical Extended JSON. A server's refusal (`ok: 0`) is a reply, not an error. `started` is handed a
    /// function that cancels the command (callable from any thread) before it is sent.
    pub(in crate::app) fn mongo_admin_command(
        &mut self,
        command: serde_json::Value,
        read_only: bool,
        started: Option<&dyn Fn(CancelOperation)>,
    ) -> Result<serde_json::Value, ReadError> {
        self.mongo_command_on("admin", command, read_only, started)
    }

    /// [`Self::mongo_admin_command`] on another database (`local` holds the oplog).
    pub(in crate::app) fn mongo_command_on(
        &mut self,
        database: &str,
        command: serde_json::Value,
        read_only: bool,
        started: Option<&dyn Fn(CancelOperation)>,
    ) -> Result<serde_json::Value, ReadError> {
        let refused = |error: &dyn std::fmt::Display| ReadError::from_server(crate::sessions::redact_secrets(&error.to_string()));
        let runner = self.session.query_runner().map_err(|error| refused(&error))?;
        let request = serde_json::json!({ "operation_id": runner.operation_id().0, "database": database, "command": command, "read_only": read_only });
        if let Some(started) = started {
            let canceller = runner.clone();
            started(std::sync::Arc::new(move || {
                let _ = canceller.cancel_operation();
            }));
        }
        let reply = runner.mongo_command(&request.to_string());
        let envelope: serde_json::Value = serde_json::from_str(&reply.map_err(|error| refused(&error))?).map_err(|error| ReadError::Malformed(format!("bad driver reply: {error}")))?;
        if envelope["ok"].as_bool() == Some(true) {
            return Ok(envelope["value"]["reply"].clone());
        }
        Err(ReadError::from_server(crate::sessions::redact_secrets(envelope["error"]["message"].as_str().unwrap_or("the driver refused the command"))))
    }

    /// A runner for one request of the driver that does not borrow the session (a GridFS transfer runs for as long as the file takes).
    pub(in crate::app) fn gridfs_runner(&self) -> Result<engine_driver_host::QueryRunner, ReadError> {
        self.session.query_runner().map_err(|error| failure(&error))
    }

    /// One read of any kind of connection as a typed batch (a user dashboard's widget): `kind` is the driver's query kind (`sql`,
    /// `redis.command`, `mongo_script`, `mongo_aggregate`), `payload` its payload. `started` is handed a function that cancels
    /// the read (callable from any thread) before it is sent. Blocking.
    #[allow(clippy::too_many_arguments)] // the fields of one driver query request
    pub(in crate::app) fn query_batch(
        &mut self,
        kind: &str,
        database: Option<String>,
        object: Option<String>,
        limit: u64,
        payload: serde_json::Value,
        started: Option<&dyn Fn(CancelOperation)>,
    ) -> Result<RowsRead, ReadError> {
        let operation = self.session.begin_operation().map_err(|error| failure(&error))?;
        if let (Some(started), Some(handle)) = (started, &self.handle) {
            let (handle, connection_id, operation_id) = (std::sync::Arc::clone(handle), self.session.connection_id(), operation.id());
            started(std::sync::Arc::new(move || {
                let _ = handle.cancel_operation(connection_id, &engine_driver_api::CancelRequest { operation_id });
            }));
        }
        let request = QueryRequest { kind: kind.into(), operation_id: operation.id(), database, object, offset: 0, limit, payload };
        let json = serde_json::to_string(&request).map_err(|error| ReadError::Malformed(error.to_string()))?;
        let page = self.session.open_query(&json).map_err(|error| failure(&error))?;
        let types: Vec<Option<String>> = page.columns.iter().map(|column| Some(column.data_type.clone()).filter(|name| !name.is_empty())).collect();
        let read = (|| {
            if kind.starts_with("mongo") {
                let lease = self.session.acquire_page(page.page_id, 0, page.row_count).map_err(|error| ReadError::Malformed(error.to_string()))?;
                let source = crate::grid_bson::BsonGridSource::new(lease, page.columns.clone(), page.row_count);
                return source.to_record_batch().ok_or_else(|| ReadError::Malformed("the documents have no fields".into()));
            }
            let lease = self.session.acquire_arrow_page(page.page_id, 0, page.row_count).map_err(|error| ReadError::Malformed(error.to_string()))?;
            // SAFETY: the lease holds the Arrow C Data pair the driver exported for this page; import consumes it once.
            unsafe { lease.into_record_batch() }.map(|imported| imported.batch).map_err(|error| ReadError::Malformed(error.to_string()))
        })();
        let _ = self.session.release_page(page.page_id);
        Ok(RowsRead { batch: read?, types, truncated: page.flags.truncated })
    }

    /// Runs one statement and drops what it answers (a `KILL`, a `pg_cancel_backend`).
    pub(in crate::app) fn run(&mut self, sql: &str) -> Result<(), ReadError> {
        let page = self.send(sql)?;
        let _ = self.session.release_page(page.page_id);
        Ok(())
    }
}

impl CatalogSession for DriverCatalog {
    fn rows(&mut self, sql: &str) -> Result<TextRows, ReadError> {
        self.rows_with(sql, None)
    }
}

impl DriverCatalog {
    /// [`CatalogSession::rows`] that tells `started` how to cancel the statement (see `send_with`).
    pub(in crate::app) fn rows_with(&mut self, sql: &str, started: Option<&dyn Fn(CancelOperation) -> Result<(), ReadError>>) -> Result<TextRows, ReadError> {
        self.named_rows_with(sql, started).map(|(_, rows)| rows)
    }

    /// [`Self::rows_with`] with the names of the columns too (a `SHOW` statement answers its columns by name, and their order differs
    /// between versions).
    pub(in crate::app) fn named_rows_with(
        &mut self,
        sql: &str,
        started: Option<&dyn Fn(CancelOperation) -> Result<(), ReadError>>,
    ) -> Result<(Vec<String>, TextRows), ReadError> {
        let page = self.send_with(sql, started)?;
        let names: Vec<String> = page.columns.iter().map(|column| column.name.clone()).collect();
        let read = (|| {
            if page.flags.truncated {
                return Err(ReadError::Failed(t!("accounts.the_server_has_more_than_rows_here", ROW_LIMIT = ROW_LIMIT).into_owned()));
            }
            let lease = self
                .session
                .acquire_arrow_page(page.page_id, 0, page.row_count)
                .map_err(|error| ReadError::Malformed(error.to_string()))?;
            // SAFETY: the lease holds the Arrow C Data pair the driver exported for this page; import consumes it once.
            let imported = unsafe { lease.into_record_batch() }.map_err(|error| ReadError::Malformed(error.to_string()))?;
            let batch = &imported.batch;
            let readers: Vec<ArrowCellReader<'_>> = batch.columns().iter().map(|column| ArrowCellReader::new(column.as_ref(), BinaryDisplay::Hex)).collect();
            let mut buffer = String::new();
            Ok((0..batch.num_rows())
                .map(|row| readers.iter().map(|reader| (!reader.is_null(row)).then(|| reader.text(row, &mut buffer).to_owned())).collect())
                .collect::<TextRows>())
        })();
        let _ = self.session.release_page(page.page_id);
        read.map(|rows| (names, rows))
    }
}

impl Drop for DriverCatalog {
    fn drop(&mut self) {
        let _ = self.session.disconnect();
    }
}
