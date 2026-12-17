//! Trino on the shared driver kit (ABI v2), over the client REST protocol (HTTP/HTTPS).
//!
//! * Transport: a small synchronous HTTP client (`ureq` + rustls, see `http`). A statement is
//!   posted and its replies are followed through `nextUri`; the JSON rows are decoded straight
//!   into Arrow builders and handed to the kit, which exports them through the Arrow C Data
//!   Interface. See `query` for paging and `types` for the Trino-to-Arrow mapping.
//! * Connection: `trino://user:pass@host:8080/catalog/schema?secure=true&ca_cert=...&<property>=...`
//!   (`config`). Trino's HTTP interface is stateless: the session (catalog, schema, session
//!   properties, prepared statements, transaction) lives in the client and travels in headers,
//!   and the replies say what a statement changed. A connection is a configuration, two
//!   connection pools (user statements; catalog calls and the cancel) and that session, so `USE`,
//!   `SET SESSION`, `PREPARE` and `START TRANSACTION` of one statement of a script are visible to
//!   the next, and to later queries on the connection.
//! * Names: a Trino *catalog* is the navigator's `database`, a Trino *schema* its `schema`
//!   (`supports_schemas`); objects are `catalog.schema.table`. A query's context is the request's
//!   `database` (catalog) and `payload.schema`, else the session's.
//! * Cancel: `DELETE` on the statement's current `nextUri`, from another thread, with no lock
//!   held. A requested cancel is `query.cancelled`, an interruption nobody asked for (another
//!   user's kill, a connection that broke mid-reply) is retryable `query.interrupted`. A server
//!   that does not answer within [`CANCEL_GRACE`] of the cancel is given up on locally
//!   (`<area>.not_connected`, the app reconnects).
//! * Values: what is shown and what is written agree (`types`, `literal`): numbers of any width
//!   are exact, time-zone-aware timestamps are UTC instants, and types the Arrow format cannot
//!   carry or text cannot write back are the server's text (`<type> (read-only)`).
//! * Navigator and `describe_object`: `navigator`, `describe`, from `information_schema` and
//!   `SHOW CREATE`.
//! * Mutations: `mutation`. Many connectors refuse `INSERT`, `UPDATE` and `DELETE` (or allow
//!   some of them); the server's refusal is returned as it is (`mutation.unsupported` for
//!   `NOT_SUPPORTED`). Trino has no transaction a driver can count on across connectors, so a
//!   `batch` is validated up front but **not atomic** (see there).
//! * Not supported: `query.read_only` (Trino's read-only transaction is not enforced by every
//!   connector, so the driver does not pretend), `SET SESSION AUTHORIZATION` and the spooled result
//!   protocol (the driver asks for inline JSON). `SET ROLE` and `SET PATH` carry over the
//!   statements of a connection like `SET SESSION`.

mod config;
mod describe;
mod http;
mod literal;
mod mutation;
mod navigator;
mod query;
mod sql;
mod types;

use config::Config;
use engine_driver_kit::api::{
    Capability, DriverCapabilities, MutationRequest, NavigatorPage, NavigatorRequest, OperationId,
    QueryRequest, SqlDialectInfo,
};
use engine_driver_kit::{
    BackendError, ConnectRequest, DriverBackend, MutationOutcome, OperationGuard, QueryOutput,
};
use http::{Area, Client, Inflight};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

const DRIVER: &str = "trino";
/// How long a statement may keep running after the host asked to cancel it. A server that does
/// not react (a dead peer, a sleeping laptop) would otherwise hold the calling thread and the
/// connection for ever: past this the statement is dropped locally (`<area>.not_connected`, the
/// app reconnects).
const CANCEL_GRACE: Duration = Duration::from_secs(10);
/// How often the statement of a cancel is looked at while it is within its grace period.
const GRACE_POLL: Duration = Duration::from_millis(100);
/// How long a call waits for the connection while another call still holds it.
const GATE_WAIT: Duration = Duration::from_secs(30);

/// Everything one user operation may touch; guarded by [`TrConnection::session`] for the whole
/// operation, so requests of one connection never interleave.
pub(crate) struct UserSession {
    /// Catalog, schema, properties, prepared statements and transaction: changed by the replies
    /// (see [`http::SessionState`]).
    pub(crate) state: RefCell<http::SessionState>,
}

/// One kit connection.
pub struct TrConnection {
    pub(crate) client: Arc<Client>,
    session: Mutex<UserSession>,
    pub(crate) inflight: Arc<Inflight>,
    closed: AtomicBool,
}

impl TrConnection {
    fn new(client: Client) -> Self {
        let inflight = Inflight::with_abandon_flag(client.abandon_flag());
        let state = client.initial.clone();
        Self {
            client: Arc::new(client),
            session: Mutex::new(UserSession {
                state: RefCell::new(state),
            }),
            inflight: Arc::new(inflight),
            closed: AtomicBool::new(false),
        }
    }

    /// Catalog calls fail with `<area>.not_connected` after a disconnect.
    pub(crate) fn check_open(&self, area: Area) -> Result<(), BackendError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(BackendError::with_code(
                area.not_connected(),
                "connection closed",
            ));
        }
        Ok(())
    }

    /// The user session, exclusively, for one operation. Waits (blocking the calling thread) for
    /// at most [`GATE_WAIT`]: a call that still holds it is stuck on a server that does not
    /// answer, and the next call must fail (`<area>.busy`) instead of waiting with it.
    pub(crate) fn lock(&self, area: Area) -> Result<MutexGuard<'_, UserSession>, BackendError> {
        self.lock_within(area, GATE_WAIT)
    }

    fn lock_within(
        &self,
        area: Area,
        wait: Duration,
    ) -> Result<MutexGuard<'_, UserSession>, BackendError> {
        let deadline = Instant::now() + wait;
        let mut pause = Duration::from_millis(1);
        loop {
            match self.session.try_lock() {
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

    /// The error of the statement in flight if its wait was ended by [`TrCanceller::cancel_query`]'s
    /// grace period: the connection is lost as far as the app is concerned.
    pub(crate) fn abandoned(&self, area: Area) -> Option<BackendError> {
        self.inflight.abandoned().then(|| {
            BackendError::with_code(
                area.not_connected(),
                "the server did not react to the cancel; the request was dropped, reconnect",
            )
        })
    }
}

/// Cross-thread cancel handle: enough to `DELETE` the statement in flight. It holds no reference
/// to the connection, so cancelling never takes its lock.
pub struct TrCanceller {
    client: Arc<Client>,
    inflight: Arc<Inflight>,
}

impl TrCanceller {
    /// Cancels the statement of `operation` that is in flight (a cancel for another operation, or
    /// when nothing is in flight, does nothing). A statement whose first reply has not arrived has
    /// no `nextUri` yet: its own thread cancels it as soon as it does (it looks at the cancel flag
    /// right after publishing the uri), so the two never miss each other.
    fn cancel_query(&self, operation: OperationId) -> Result<(), BackendError> {
        let Some((generation, uri)) = self.inflight.target(operation) else {
            return Ok(());
        };
        self.abandon_after_grace(generation, CANCEL_GRACE);
        match uri {
            Some(uri) => self.client.delete(&uri).map_err(|error| {
                BackendError::with_code("operation.failed", format!("cancel failed: {error}"))
            }),
            None => Ok(()),
        }
    }

    /// Ends the blocked wait of statement `generation` if it is still in flight `grace` from now:
    /// the cancel did not stop it, so the server is not answering. A thread of its own, so the
    /// cancel itself returns as soon as its `DELETE` did.
    fn abandon_after_grace(&self, generation: u64, grace: Duration) {
        let inflight = Arc::clone(&self.inflight);
        let deadline = Instant::now() + grace;
        std::thread::spawn(move || {
            while Instant::now() < deadline {
                if !inflight.is_current(generation) {
                    return;
                }
                std::thread::sleep(GRACE_POLL);
            }
            inflight.abandon(generation);
        });
    }
}

/// The capabilities the driver advertises: exactly what it implements.
fn capabilities() -> DriverCapabilities {
    let mut capabilities = DriverCapabilities::new(
        DRIVER,
        "Trino",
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
        ]
        .map(|capability| capability.as_str().to_owned())
        .into(),
    );
    capabilities.uri_schemes = ["trino", "http", "https"].map(String::from).into();
    capabilities.editors = vec!["sql".into()];
    capabilities.navigator_kinds = navigator::NAVIGATOR_KINDS.map(String::from).into();
    capabilities.sql_dialect = Some(SqlDialectInfo {
        identifier_quote: "\"".into(),
        string_literal_quote: "'".into(),
        supports_schemas: true,
        database_qualified_names: true,
        // `LIKE` only takes `varchar` on either side.
        like_requires_text_cast: true,
        string_backslash_escapes: false,
        double_quote_identifiers: true,
        bracket_identifiers: false,
    });
    capabilities
}

/// Trino backend.
struct Trino;

impl DriverBackend for Trino {
    type Connection = TrConnection;
    type PageContext = ();
    type Canceller = TrCanceller;

    fn capabilities() -> DriverCapabilities {
        capabilities()
    }

    fn connect(request: &ConnectRequest) -> Result<TrConnection, BackendError> {
        let config = Config::parse(&request.uri)?;
        Ok(TrConnection::new(Client::connect(&config)?))
    }

    fn disconnect(connection: &TrConnection) {
        connection.closed.store(true, Ordering::Release);
    }

    fn list_nav_nodes(
        connection: &TrConnection,
        request: &NavigatorRequest,
    ) -> Result<NavigatorPage, BackendError> {
        navigator::list_nav_nodes(connection, request)
    }

    fn open_query(
        connection: &TrConnection,
        request: &QueryRequest,
        operation: &mut OperationGuard<'_>,
    ) -> Result<QueryOutput, BackendError> {
        query::open_query(connection, request, operation)
    }

    fn canceller(connection: &TrConnection) -> Result<TrCanceller, BackendError> {
        Ok(TrCanceller {
            client: Arc::clone(&connection.client),
            inflight: Arc::clone(&connection.inflight),
        })
    }

    fn cancel(canceller: &TrCanceller, operation: OperationId) -> Result<(), BackendError> {
        canceller.cancel_query(operation)
    }

    fn mutate(
        connection: &TrConnection,
        request: &MutationRequest,
        operation: &mut OperationGuard<'_>,
    ) -> Result<MutationOutcome, BackendError> {
        mutation::mutate(connection, request, operation)
    }

    fn describe_object(
        connection: &TrConnection,
        request: &serde_json::Value,
    ) -> Result<serde_json::Value, BackendError> {
        describe::describe_object(connection, request)
    }
}

engine_driver_kit::export_driver!(Trino; cancel_operation, mutate, describe_object);

#[cfg(test)]
mod tests {
    use super::*;
    use engine_driver_kit::ExportedSymbols;

    #[test]
    fn waiting_for_a_busy_connection_gives_up_instead_of_blocking_forever() {
        let connection = TrConnection::new(http::test_client());
        let holder = connection.lock(Area::Query).expect("lock");
        let started = Instant::now();
        let error = connection
            .lock_within(Area::Mutation, Duration::from_millis(150))
            .err()
            .expect("busy");
        assert_eq!(error.code.as_deref(), Some("mutation.busy"));
        assert!(error.retryable);
        assert!(
            started.elapsed() >= Duration::from_millis(150)
                && started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
        drop(holder);
        assert!(connection
            .lock_within(Area::Query, Duration::from_millis(150))
            .is_ok());
    }

    #[test]
    fn capabilities_match_the_exported_symbols_and_describe_the_dialect() {
        let capabilities = capabilities();
        ExportedSymbols::CANCEL_OPERATION
            .union(ExportedSymbols::MUTATE)
            .union(ExportedSymbols::DESCRIBE_OBJECT)
            .validate(&capabilities)
            .expect("exports exactly what is advertised");
        assert_eq!(capabilities.driver, "trino");
        assert_eq!(capabilities.uri_schemes, ["trino", "http", "https"]);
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
        ] {
            assert!(capabilities.has(capability), "{capability}");
        }
        // Not advertised: no read-only scope, no catalogs to create, no exports.
        assert!(!capabilities.has(Capability::QueryReadOnly));
        assert!(!capabilities.has(Capability::DatabaseCreate));
        assert!(!capabilities.has(Capability::MetadataSchemaProperties));
        assert!(!capabilities.has_any_export());
        assert!(capabilities.supports_mutation_kind("batch"));
        let dialect = capabilities.sql_dialect.as_ref().expect("dialect");
        assert_eq!(dialect.identifier_quote, "\"");
        assert_eq!(dialect.string_literal_quote, "'");
        assert!(dialect.supports_schemas && dialect.database_qualified_names);
        assert!(dialect.like_requires_text_cast && !dialect.string_backslash_escapes);
        for kind in ["database", "schema", "table", "view", "materialized_view", "column"] {
            assert!(
                capabilities.navigator_kinds.iter().any(|k| k == kind),
                "{kind}"
            );
        }
    }

    #[test]
    fn a_cancel_that_the_server_ignores_abandons_the_statement_after_the_grace_period() {
        let connection = TrConnection::new(http::test_client());
        let canceller = TrCanceller {
            client: Arc::clone(&connection.client),
            inflight: Arc::clone(&connection.inflight),
        };
        let mark = connection.inflight.begin(OperationId(1));
        let (generation, _) = connection.inflight.target(OperationId(1)).unwrap();
        canceller.abandon_after_grace(generation, Duration::from_millis(300));
        std::thread::sleep(Duration::from_millis(150));
        assert!(connection.abandoned(Area::Query).is_none(), "still within the grace period");
        std::thread::sleep(Duration::from_millis(500));
        let error = connection.abandoned(Area::Query).expect("abandoned after the grace period");
        assert_eq!(error.code.as_deref(), Some("query.not_connected"));
        drop(mark);
        // A statement that ends inside the grace period is left alone.
        let mark = connection.inflight.begin(OperationId(2));
        let (generation, _) = connection.inflight.target(OperationId(2)).unwrap();
        canceller.abandon_after_grace(generation, Duration::from_millis(300));
        drop(mark);
        std::thread::sleep(Duration::from_millis(600));
        assert!(connection.abandoned(Area::Query).is_none());
    }

    #[test]
    fn a_cancel_names_only_the_statement_of_its_own_operation() {
        let connection = TrConnection::new(http::test_client());
        let canceller = TrCanceller {
            client: Arc::clone(&connection.client),
            inflight: Arc::clone(&connection.inflight),
        };
        // Nothing in flight: nothing to do.
        assert!(canceller.cancel_query(OperationId(1)).is_ok());
        // Another operation's cancel does not touch this one (it would have no uri to delete
        // anyway: the cancel returns without a request).
        let _mark = connection.inflight.begin(OperationId(1));
        assert!(canceller.cancel_query(OperationId(2)).is_ok());
        assert!(connection.inflight.target(OperationId(2)).is_none());
        assert!(connection.inflight.target(OperationId(1)).is_some());
    }
}
