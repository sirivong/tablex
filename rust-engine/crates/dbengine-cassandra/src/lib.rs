//! Apache Cassandra 4 and 5 and ScyllaDB on the shared driver kit (ABI v2), over the CQL native
//! protocol (v4) with the `scylla` client (vendored: rust-engine/vendor/scylla, rustls on `ring`).
//!
//! * Transport: the client is asynchronous; the kit's calls are synchronous. One tokio runtime
//!   (`RUNTIME`, stopped by `dbengine_shutdown`) drives every connection, and a call blocks its
//!   thread on it (`block_on`), like the PostgreSQL and Redis drivers. A connection is one client
//!   session (a pool per node, requests multiplexed), the connection settings and the user state.
//! * Connection: `cassandra://user:pass@host1,host2:9042/keyspace?datacenter=&consistency=&tls=true
//!   &ca_cert=...` (`config`). The cluster is discovered from the contact points; a single loopback
//!   contact point (a port forward, Docker, an SSH tunnel) is not: its own address answers for
//!   every node (`discovery=false`).
//! * Names: a *keyspace* is the navigator's `database` (no schema level); objects are
//!   `keyspace.table`. A query runs in the request's `database` (the session `USE`s it when it
//!   changes); the catalog and mutations spell every name out, so they never depend on it.
//! * Paging: CQL pages natively with a paging state and has no `OFFSET`. A page is read with the
//!   state the previous one left (a small cache per connection), a jump to another offset skips
//!   rows by counting them without decoding; one more row is probed to tell whether a next page
//!   exists (`query`).
//! * Cancel: CQL has no way to stop a statement on the server. A cancel ends the wait and drops the
//!   request here, at once (the connection stays usable), so there is no grace period to wait for;
//!   a request whose node never answers ends at its timeout (`request_timeout`). A write that had
//!   been sent when it was cancelled or timed out may have been applied: that is
//!   `mutation.commit_unknown`, never a plain cancel (`mutation`).
//! * Values: what is shown and what is written agree (`types`, `literal`): numbers of any width are
//!   exact (`varint`, `decimal` are their digits), timestamps are UTC instants, and types text
//!   cannot write back (collections, tuples, UDTs, `duration`, `counter`) are read-only.
//! * Navigator and `describe_object`: `navigator`, `describe`, from `system_schema`.
//! * Mutations: `mutation`. CQL writes are upserts: a change by key is checked against the table
//!   first, so an insert never overwrites a row and an update never creates one. `batch` is
//!   validated up front but **not atomic** (see there).
//! * Writes carry a timestamp the client makes (`MonotonicTimestampGenerator`, one per connection),
//!   so two writes of one connection are ordered whichever coordinators take them.
//! * Not supported: transactions (CQL has none; Cassandra 6's `BEGIN TRANSACTION ... COMMIT
//!   TRANSACTION` is cut at its `;` like any script and its statements run one by one, not as one
//!   transaction), `create_database` (a keyspace needs a replication
//!   strategy: a statement), tracing, counters and collections as editable cells.

mod config;
mod cql;
mod describe;
mod errors;
mod literal;
mod mutation;
mod navigator;
mod query;
mod schema;
mod tls;
mod types;

use config::Config;
use engine_driver_kit::api::{
    Capability, DriverCapabilities, MutationRequest, NavigatorPage, NavigatorRequest, OperationId, QueryRequest,
    SqlDialectInfo,
};
use engine_driver_kit::{BackendError, ConnectRequest, DriverBackend, MutationOutcome, OperationGuard, QueryOutput};
use engine_ffi_util::DriverRuntime;
use errors::Area;
use scylla::client::execution_profile::ExecutionProfile;
use scylla::client::session::Session;
use scylla::client::session_builder::SessionBuilder;
use scylla::policies::address_translator::{AddressTranslator, UntranslatedPeer};
use scylla::policies::timestamp_generator::MonotonicTimestampGenerator;
use std::cell::RefCell;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, Instant};

const DRIVER: &str = "cassandra";
/// How long a call waits for the connection while another call still holds it.
const GATE_WAIT: Duration = Duration::from_secs(30);
/// What a wait gets on top of the request timeout before it gives up on the client library itself:
/// room for the schema agreement a `CREATE` or `ALTER` waits for after its own request.
const WAIT_SLACK: Duration = Duration::from_secs(65);

/// The driver's runtime; `dbengine_shutdown` stops it (threads joined) so the host can unload
/// the library.
pub(crate) static RUNTIME: DriverRuntime = DriverRuntime::new("dbengine-cassandra-worker", 2);

/// What one user operation may touch; guarded by [`CassConnection::gate`] for the whole
/// operation, so statements of one connection never interleave.
pub(crate) struct UserState {
    /// The keyspace the session is in (`USE`).
    pub(crate) keyspace: Option<String>,
    /// Where the pages already read left off (see `query`).
    pub(crate) cursors: Vec<query::Cursor>,
}

/// The cross-thread handle a cancel uses: which operation waits, and a wake-up for it.
pub(crate) struct Inflight {
    current: Mutex<Option<OperationId>>,
    wake: tokio::sync::Notify,
}

impl Inflight {
    fn new() -> Self {
        Self {
            current: Mutex::new(None),
            wake: tokio::sync::Notify::new(),
        }
    }

    fn set(&self, operation: Option<OperationId>) {
        *self.current.lock().unwrap_or_else(PoisonError::into_inner) = operation;
    }

    fn cancel(&self, operation: OperationId) {
        if *self.current.lock().unwrap_or_else(PoisonError::into_inner) == Some(operation) {
            self.wake.notify_one();
        }
    }
}

/// The wait of one operation on the connection's requests; dropping it ends the registration.
pub(crate) struct Watch<'a> {
    inflight: &'a Inflight,
    cancelled: &'a dyn Fn() -> bool,
    limit: Duration,
}

/// How a wait ended.
pub(crate) enum Waited<T> {
    Done(T),
    /// The host asked to cancel and the request was dropped.
    Cancelled,
    /// The client library did not answer within its own timeout plus [`WAIT_SLACK`].
    TimedOut,
}

impl Watch<'_> {
    /// Whether a cancel was requested (look before sending, so nothing goes out after one).
    pub(crate) fn cancelled(&self) -> bool {
        (self.cancelled)()
    }

    /// Waits for `request`; a cancel drops it. The connection stays usable: the client library
    /// forgets a request nobody waits for.
    pub(crate) async fn wait<T>(&self, request: impl Future<Output = T>) -> Waited<T> {
        let mut request = std::pin::pin!(request);
        let mut deadline = std::pin::pin!(tokio::time::sleep(self.limit));
        loop {
            if self.cancelled() {
                return Waited::Cancelled;
            }
            tokio::select! {
                biased;
                done = &mut request => return Waited::Done(done),
                () = self.inflight.wake.notified() => {}
                () = &mut deadline => return Waited::TimedOut,
            }
        }
    }
}

impl Drop for Watch<'_> {
    fn drop(&mut self) {
        self.inflight.set(None);
    }
}

/// What a statement needs from the URI.
pub(crate) struct Settings {
    pub(crate) page_size: i32,
    pub(crate) request_timeout: Duration,
    pub(crate) keyspace: Option<String>,
}

/// One kit connection.
pub struct CassConnection {
    pub(crate) session: Session,
    pub(crate) settings: Settings,
    gate: Mutex<RefCell<UserState>>,
    pub(crate) inflight: Arc<Inflight>,
    closed: AtomicBool,
    /// Whether the server has `DESCRIBE` as a statement: 0 not known yet, 1 yes, 2 no.
    pub(crate) server_describe: AtomicU8,
}

impl CassConnection {
    /// Calls fail with `<area>.not_connected` after a disconnect.
    pub(crate) fn check_open(&self, area: Area) -> Result<(), BackendError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(BackendError::with_code(area.not_connected(), "connection closed"));
        }
        Ok(())
    }

    /// The user state, exclusively, for one operation. Waits (blocking the calling thread) for at
    /// most [`GATE_WAIT`]: a call that still holds it is stuck on a node that does not answer, and
    /// the next call must fail (`<area>.busy`) instead of waiting with it.
    pub(crate) fn lock(&self, area: Area) -> Result<MutexGuard<'_, RefCell<UserState>>, BackendError> {
        self.lock_within(area, GATE_WAIT)
    }

    fn lock_within(&self, area: Area, wait: Duration) -> Result<MutexGuard<'_, RefCell<UserState>>, BackendError> {
        let deadline = Instant::now() + wait;
        let mut pause = Duration::from_millis(1);
        loop {
            match self.gate.try_lock() {
                Ok(guard) => return Ok(guard),
                Err(TryLockError::Poisoned(_)) => {
                    return Err(BackendError::with_code(
                        area.not_connected(),
                        "the connection state is poisoned",
                    ))
                }
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(pause);
                    pause = (pause * 2).min(Duration::from_millis(50));
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(BackendError::with_code(
                        area.busy(),
                        "the connection is busy with another statement that has not finished; try again",
                    )
                    .retryable())
                }
            }
        }
    }

    /// The wait of operation `operation` for requests on this connection.
    pub(crate) fn watch<'a>(&'a self, operation: OperationId, cancelled: &'a dyn Fn() -> bool) -> Watch<'a> {
        self.inflight.set(Some(operation));
        Watch {
            inflight: &self.inflight,
            cancelled,
            limit: self.settings.request_timeout + WAIT_SLACK,
        }
    }

    /// A catalog call outside any operation: bounded by the request timeout, never behind the
    /// user's statement (the session multiplexes requests).
    pub(crate) fn bounded<T>(&self, area: Area, request: impl Future<Output = T>) -> Result<T, BackendError> {
        self.check_open(area)?;
        let limit = self.settings.request_timeout + WAIT_SLACK;
        RUNTIME.block_on(async { tokio::time::timeout(limit, request).await }).map_err(|_| {
            BackendError::with_code(
                area.code("timeout"),
                format!("the server did not answer in {}s", limit.as_secs()),
            )
            .retryable()
        })
    }
}

/// Every node address the cluster reports is answered by the one contact point (a forward).
struct Pinned(SocketAddr);

#[async_trait::async_trait]
impl AddressTranslator for Pinned {
    async fn translate_address(
        &self,
        _peer: &UntranslatedPeer,
    ) -> Result<SocketAddr, scylla::errors::TranslationError> {
        Ok(self.0)
    }
}

fn connect_error(message: impl std::fmt::Display) -> BackendError {
    BackendError::with_code("connect.failed", message.to_string())
}

fn host_text(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

async fn open(config: &Config) -> Result<Session, BackendError> {
    let profile = ExecutionProfile::builder()
        .consistency(config.consistency.driver())
        .serial_consistency(config.serial.map(config::Serial::driver))
        .request_timeout(Some(config.request_timeout))
        .build()
        .into_handle();
    let mut builder = SessionBuilder::new()
        .known_nodes(config.hosts.iter().map(|(host, port)| host_text(host, *port)))
        .default_execution_profile_handle(profile)
        .connection_timeout(config.connect_timeout)
        // The catalog is read by the driver's own queries: the client library's copy is not used.
        .fetch_schema_metadata(false)
        // The client stamps every write, strictly rising: with the server's clock a write can get an
        // older stamp than the one before it when two coordinators' clocks differ (a delete then an
        // insert of one key would lose the insert).
        .timestamp_generator(Arc::new(MonotonicTimestampGenerator::new()))
        .tcp_nodelay(true);
    if let Some(keyspace) = &config.keyspace {
        builder = builder.use_keyspace(keyspace, true);
    }
    if let Some(user) = &config.user {
        builder = builder.user(user, config.password.as_deref().unwrap_or_default());
    }
    if let Some(datacenter) = &config.datacenter {
        builder = builder.prefer_datacenter(datacenter.clone());
    }
    if let Some(tls) = &config.tls {
        builder = builder.tls_context(Some(tls::client_config(tls)?));
    }
    if config.pinned {
        let (host, port) = &config.hosts[0];
        let address = tokio::net::lookup_host((host.as_str(), *port))
            .await
            .map_err(|error| connect_error(format!("cannot resolve `{host}`: {error}")))?
            .next()
            .ok_or_else(|| connect_error(format!("`{host}` has no address")))?;
        builder = builder
            .address_translator(Arc::new(Pinned(address)))
            .disallow_shard_aware_port(true);
    }
    builder.build().await.map_err(connect_error)
}

impl CassConnection {
    fn connect(config: Config) -> Result<Self, BackendError> {
        let limit = config.connect_timeout * 2 + Duration::from_secs(5);
        let session = RUNTIME
            .block_on(async { tokio::time::timeout(limit, open(&config)).await })
            .map_err(|_| connect_error(format!("no node answered in {}s", limit.as_secs())).retryable())??;
        Ok(Self {
            session,
            settings: Settings {
                page_size: config.page_size,
                request_timeout: config.request_timeout,
                keyspace: config.keyspace.clone(),
            },
            gate: Mutex::new(RefCell::new(UserState {
                keyspace: config.keyspace,
                cursors: Vec::new(),
            })),
            inflight: Arc::new(Inflight::new()),
            closed: AtomicBool::new(false),
            server_describe: AtomicU8::new(0),
        })
    }
}

/// Cross-thread cancel handle: it wakes the operation that waits.
pub struct CassCanceller {
    inflight: Arc<Inflight>,
}

/// The capabilities the driver advertises: exactly what it implements.
fn capabilities() -> DriverCapabilities {
    let mut capabilities = DriverCapabilities::new(
        DRIVER,
        "Apache Cassandra",
        [
            Capability::Navigator,
            Capability::QuerySql,
            Capability::QueryArrowCData,
            Capability::OperationCancel,
            Capability::MutationInsert,
            Capability::MutationUpdate,
            Capability::MutationDelete,
            Capability::MutationBatch,
            Capability::MetadataTableProperties,
            Capability::MetadataSchemaColumns,
            Capability::QueryRunToEnd,
            Capability::QueryReadOnly,
        ]
        .map(|capability| capability.as_str().to_owned())
        .into(),
    );
    capabilities.uri_schemes = vec!["cassandra".into()];
    capabilities.editors = vec!["sql".into()];
    capabilities.navigator_kinds = navigator::NAVIGATOR_KINDS.map(String::from).into();
    capabilities.sql_dialect = Some(SqlDialectInfo {
        identifier_quote: "\"".into(),
        string_literal_quote: "'".into(),
        supports_schemas: false,
        database_qualified_names: true,
        like_requires_text_cast: false,
        string_backslash_escapes: false,
        double_quote_identifiers: true,
        bracket_identifiers: false,
    });
    capabilities
}

/// Cassandra and ScyllaDB backend.
struct Cassandra;

impl DriverBackend for Cassandra {
    type Connection = CassConnection;
    type PageContext = ();
    type Canceller = CassCanceller;

    fn capabilities() -> DriverCapabilities {
        capabilities()
    }

    fn shutdown() {
        RUNTIME.stop();
    }

    fn connect(request: &ConnectRequest) -> Result<CassConnection, BackendError> {
        CassConnection::connect(Config::parse(&request.uri)?)
    }

    fn disconnect(connection: &CassConnection) {
        connection.closed.store(true, Ordering::Release);
    }

    fn list_nav_nodes(connection: &CassConnection, request: &NavigatorRequest) -> Result<NavigatorPage, BackendError> {
        navigator::list_nav_nodes(connection, request)
    }

    fn open_query(
        connection: &CassConnection,
        request: &QueryRequest,
        operation: &mut OperationGuard<'_>,
    ) -> Result<QueryOutput, BackendError> {
        query::open_query(connection, request, operation)
    }

    fn canceller(connection: &CassConnection) -> Result<CassCanceller, BackendError> {
        Ok(CassCanceller {
            inflight: Arc::clone(&connection.inflight),
        })
    }

    fn cancel(canceller: &CassCanceller, operation: OperationId) -> Result<(), BackendError> {
        canceller.inflight.cancel(operation);
        Ok(())
    }

    fn mutate(
        connection: &CassConnection,
        request: &MutationRequest,
        operation: &mut OperationGuard<'_>,
    ) -> Result<MutationOutcome, BackendError> {
        mutation::mutate(connection, request, operation)
    }

    fn describe_object(
        connection: &CassConnection,
        request: &serde_json::Value,
    ) -> Result<serde_json::Value, BackendError> {
        describe::describe_object(connection, request)
    }
}

engine_driver_kit::export_driver!(Cassandra; cancel_operation, mutate, describe_object);

#[cfg(test)]
mod tests {
    use super::*;
    use engine_driver_kit::ExportedSymbols;

    #[test]
    fn capabilities_match_the_exported_symbols_and_describe_the_dialect() {
        let capabilities = capabilities();
        ExportedSymbols::CANCEL_OPERATION
            .union(ExportedSymbols::MUTATE)
            .union(ExportedSymbols::DESCRIBE_OBJECT)
            .validate(&capabilities)
            .expect("exports exactly what is advertised");
        assert_eq!(capabilities.driver, "cassandra");
        assert_eq!(capabilities.uri_schemes, ["cassandra"]);
        assert_eq!(capabilities.editors, ["sql"]);
        for capability in [
            Capability::Navigator,
            Capability::QuerySql,
            Capability::QueryArrowCData,
            Capability::OperationCancel,
            Capability::MutationInsert,
            Capability::MutationUpdate,
            Capability::MutationDelete,
            Capability::MutationBatch,
            Capability::MetadataTableProperties,
            Capability::MetadataSchemaColumns,
            Capability::QueryRunToEnd,
            Capability::QueryReadOnly,
        ] {
            assert!(capabilities.has(capability), "{capability}");
        }
        // Not advertised: a keyspace needs a replication strategy, nothing is exported.
        assert!(!capabilities.has(Capability::DatabaseCreate));
        assert!(!capabilities.has(Capability::MetadataSchemaProperties));
        assert!(!capabilities.has_any_export());
        assert!(capabilities.supports_mutation_kind("batch"));
        let dialect = capabilities.sql_dialect.as_ref().expect("dialect");
        assert_eq!(dialect.identifier_quote, "\"");
        assert_eq!(dialect.string_literal_quote, "'");
        assert!(!dialect.supports_schemas && dialect.database_qualified_names);
        assert!(!dialect.string_backslash_escapes && dialect.double_quote_identifiers);
        for kind in ["database", "table", "materialized_view", "type", "function", "column"] {
            assert!(capabilities.navigator_kinds.iter().any(|k| k == kind), "{kind}");
        }
    }

    #[test]
    fn a_cancel_wakes_only_the_wait_of_its_own_operation() {
        let inflight = Inflight::new();
        let asked = AtomicBool::new(false);
        let cancelled = || asked.load(Ordering::SeqCst);
        inflight.set(Some(OperationId(7)));
        let watch = Watch {
            inflight: &inflight,
            cancelled: &cancelled,
            limit: Duration::from_secs(30),
        };
        let started = Instant::now();
        // A request that never finishes: the cancel ends the wait, from another thread.
        let outcome = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                // Another operation's cancel changes nothing.
                inflight.cancel(OperationId(8));
                asked.store(true, Ordering::SeqCst);
                inflight.cancel(OperationId(7));
            });
            RUNTIME.block_on(watch.wait(std::future::pending::<()>()))
        });
        assert!(matches!(outcome, Waited::Cancelled));
        assert!(started.elapsed() >= Duration::from_millis(90) && started.elapsed() < Duration::from_secs(5));
        drop(watch);
        assert!(inflight.current.lock().unwrap().is_none());
    }

    #[test]
    fn a_request_that_finishes_or_never_answers_ends_the_wait() {
        let inflight = Inflight::new();
        let cancelled = || false;
        let watch = Watch {
            inflight: &inflight,
            cancelled: &cancelled,
            limit: Duration::from_millis(200),
        };
        assert!(matches!(RUNTIME.block_on(watch.wait(async { 5 })), Waited::Done(5)));
        let started = Instant::now();
        assert!(matches!(
            RUNTIME.block_on(watch.wait(std::future::pending::<()>())),
            Waited::TimedOut
        ));
        assert!(started.elapsed() >= Duration::from_millis(190) && started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_contact_point_that_does_not_answer_fails_at_its_timeout() {
        // A server that accepts and never speaks.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let config = Config::parse(&format!("cassandra://127.0.0.1:{port}?connect_timeout=1")).unwrap();
        let started = Instant::now();
        let error = CassConnection::connect(config).err().expect("no session");
        assert!(
            error.code.as_deref().is_some_and(|code| code.starts_with("connect.")),
            "{error:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(20), "{:?}", started.elapsed());
        drop(listener);
    }
}
