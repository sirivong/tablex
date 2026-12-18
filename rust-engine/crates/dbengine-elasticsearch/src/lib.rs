//! Elasticsearch and OpenSearch on the shared driver kit (ABI v2), over their REST API
//! (HTTP/HTTPS).
//!
//! * Transport: a small synchronous HTTP client (`ureq` + rustls, see `http`). The server is
//!   asked who it is when the connection opens (`GET /`: `version.distribution == "opensearch"`),
//!   and everything after that follows the flavour.
//! * Connection: `elasticsearch://user:pass@host:9200/?secure=true&ca_cert=...&api_key=...`, or
//!   `opensearch://...` (`config`). Basic and API-key authentication, only over TLS.
//! * Query: SQL (`POST /_sql` of Elasticsearch, `POST /_plugins/_sql` of OpenSearch, cursor
//!   paged) and Kibana-console-style requests (`GET index/_search {...}`), see `query`, `sql` and
//!   `console`. Both servers' SQL is read-only; a console request that is not one of a short list
//!   of read APIs is a write, which `payload.read_only` refuses and `payload.confirmed` allows.
//! * Names: a cluster has no schemas. The navigator's one `database` is the cluster; the tables
//!   are indices and data streams, the views aliases, the columns the flattened fields of the
//!   mapping (`navigator`, `describe`, `mapping`).
//! * Values: JSON cells become Arrow columns typed by the SQL reply or by the values
//!   (`types`): numbers of any width are exact, dates are UTC instants, and types the Arrow
//!   format cannot carry or text cannot write back are the server's text (`<type> (read-only)`).
//! * Cancel: the requests of an operation carry an `X-Opaque-Id`; a cancel cancels the tasks
//!   that carry it. A requested cancel is `query.cancelled`, an interruption nobody asked for is
//!   retryable `query.interrupted`. A server that does not react within [`CANCEL_GRACE`] is
//!   given up on locally (`<area>.not_connected`, the app reconnects).
//! * Mutations: document changes by `_id` through `_bulk` (`mutation`); a batch is validated, not
//!   atomic.

mod config;
mod console;
mod describe;
mod http;
mod mapping;
mod mutation;
mod navigator;
mod query;
mod sql;
mod types;

use config::Config;
use engine_driver_kit::api::{
    Capability, DriverCapabilities, MutationRequest, NavigatorPage, NavigatorRequest, OperationId,
    QueryRequest, RowFields, SqlDialectInfo,
};
use engine_driver_kit::{
    default_inspect_row, BackendError, ConnectRequest, DriverBackend, MutationOutcome,
    OperationGuard, Page, QueryOutput,
};
use http::{Area, Client, Inflight};
use query::PageSource;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

const DRIVER: &str = "elasticsearch";
/// How long a request may keep running after the host asked to cancel it. A server that does not
/// react (a dead peer, a sleeping laptop) would otherwise hold the calling thread and the
/// connection for ever: past this the request is dropped locally (`<area>.not_connected`, the
/// app reconnects), which also stops a search the server still runs.
const CANCEL_GRACE: Duration = Duration::from_secs(10);
/// How often the request of a cancel is looked at while it is within its grace period.
const GRACE_POLL: Duration = Duration::from_millis(100);
/// How long a cancel looks for the task of a request the server has not started yet.
const TASK_SEARCH: Duration = Duration::from_secs(3);
/// How long a call waits for the connection while another call still holds it.
const GATE_WAIT: Duration = Duration::from_secs(30);

/// Guards the connection for the whole of one user operation, so requests of one connection never
/// interleave.
pub(crate) struct UserSession;

/// One kit connection.
pub struct EsConnection {
    pub(crate) client: Arc<Client>,
    session: Mutex<UserSession>,
    pub(crate) inflight: Arc<Inflight>,
    closed: AtomicBool,
}

impl EsConnection {
    fn new(client: Client) -> Self {
        let inflight = Inflight::with_abandon_flag(client.abandon_flag());
        Self {
            client: Arc::new(client),
            session: Mutex::new(UserSession),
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

    /// The connection, exclusively, for one operation. Waits (blocking the calling thread) for at
    /// most [`GATE_WAIT`]: a call that still holds it is stuck on a server that does not answer,
    /// and the next call must fail (`<area>.busy`) instead of waiting with it.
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

    /// The error of the request in flight if its wait was ended by the cancel's grace period: the
    /// connection is lost as far as the app is concerned.
    pub(crate) fn abandoned(&self, area: Area) -> Option<BackendError> {
        self.inflight.abandoned().then(|| {
            BackendError::with_code(
                area.not_connected(),
                "the server did not react to the cancel; the request was dropped, reconnect",
            )
        })
    }
}

/// Cross-thread cancel handle: enough to cancel the tasks of the request in flight. It holds no
/// reference to the connection, so cancelling never takes its lock.
pub struct EsCanceller {
    client: Arc<Client>,
    inflight: Arc<Inflight>,
}

impl EsCanceller {
    /// Cancels the request of `operation` that is in flight (a cancel for another operation, or
    /// when nothing is in flight, does nothing). The server registers the task a moment after it
    /// received the request: when none is found yet, a thread keeps looking for a few seconds.
    fn cancel_query(&self, operation: OperationId) -> Result<(), BackendError> {
        let Some((generation, opaque)) = self.inflight.target(operation) else {
            return Ok(());
        };
        self.abandon_after_grace(generation, CANCEL_GRACE);
        if self.client.cancel_tasks(&opaque).unwrap_or(0) == 0 {
            let client = Arc::clone(&self.client);
            let inflight = Arc::clone(&self.inflight);
            std::thread::spawn(move || {
                let deadline = Instant::now() + TASK_SEARCH;
                while Instant::now() < deadline && inflight.is_current(generation) {
                    std::thread::sleep(GRACE_POLL);
                    if client.cancel_tasks(&opaque).unwrap_or(0) > 0 {
                        return;
                    }
                }
            });
        }
        Ok(())
    }

    /// Ends the blocked wait of request `generation` if it is still in flight `grace` from now:
    /// the cancel did not stop it, so the server is not answering. A thread of its own, so the
    /// cancel itself returns at once.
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
        "Elasticsearch",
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
            Capability::QueryReadOnly,
            Capability::QueryRunToEnd,
        ]
        .map(|capability| capability.as_str().to_owned())
        .into(),
    );
    capabilities.uri_schemes = ["elasticsearch", "opensearch"].map(String::from).into();
    capabilities.editors = vec!["sql".into()];
    capabilities.navigator_kinds = navigator::NAVIGATOR_KINDS.map(String::from).into();
    capabilities.sql_dialect = Some(SqlDialectInfo {
        identifier_quote: "\"".into(),
        string_literal_quote: "'".into(),
        supports_schemas: false,
        database_qualified_names: false,
        like_requires_text_cast: false,
        string_backslash_escapes: false,
        double_quote_identifiers: true,
        bracket_identifiers: false,
    });
    capabilities
}

/// Elasticsearch / OpenSearch backend.
struct Elasticsearch;

impl DriverBackend for Elasticsearch {
    type Connection = EsConnection;
    type PageContext = Option<PageSource>;
    type Canceller = EsCanceller;

    fn capabilities() -> DriverCapabilities {
        capabilities()
    }

    fn connect(request: &ConnectRequest) -> Result<EsConnection, BackendError> {
        let config = Config::parse(&request.uri)?;
        let mut client = Client::connect(&config)?;
        client.info.sql_row_caps = sql::row_caps(&client);
        Ok(EsConnection::new(client))
    }

    fn disconnect(connection: &EsConnection) {
        connection.closed.store(true, Ordering::Release);
    }

    fn list_nav_nodes(
        connection: &EsConnection,
        request: &NavigatorRequest,
    ) -> Result<NavigatorPage, BackendError> {
        navigator::list_nav_nodes(connection, request)
    }

    fn open_query(
        connection: &EsConnection,
        request: &QueryRequest,
        operation: &mut OperationGuard<'_>,
    ) -> Result<QueryOutput<Option<PageSource>>, BackendError> {
        query::open_query(connection, request, operation)
    }

    fn canceller(connection: &EsConnection) -> Result<EsCanceller, BackendError> {
        Ok(EsCanceller {
            client: Arc::clone(&connection.client),
            inflight: Arc::clone(&connection.inflight),
        })
    }

    fn cancel(canceller: &EsCanceller, operation: OperationId) -> Result<(), BackendError> {
        canceller.cancel_query(operation)
    }

    /// A row of a `_search` page knows its document: the identity is its `_id` and `_index`, and
    /// the fields that are one JSON scalar can be edited.
    fn inspect_row(page: &Page<Option<PageSource>>, row: usize) -> Result<RowFields, BackendError> {
        let mut fields = default_inspect_row::<Self>(page, row);
        if let Some(source) = &page.context {
            let cell = |index: usize| {
                fields
                    .fields
                    .get(index)
                    .map(|field| field.value.clone())
                    .unwrap_or(serde_json::Value::Null)
            };
            fields.mutation_identity = serde_json::json!({"_id": cell(source.id), "_index": cell(source.index)});
            for (index, field) in fields.fields.iter_mut().enumerate() {
                field.editable = index != source.id
                    && index != source.index
                    && source.editable.get(index).copied().unwrap_or(false);
            }
        }
        Ok(fields)
    }

    fn mutate(
        connection: &EsConnection,
        request: &MutationRequest,
        operation: &mut OperationGuard<'_>,
    ) -> Result<MutationOutcome, BackendError> {
        mutation::mutate(connection, request, operation)
    }

    fn describe_object(
        connection: &EsConnection,
        request: &serde_json::Value,
    ) -> Result<serde_json::Value, BackendError> {
        describe::describe_object(connection, request)
    }
}

engine_driver_kit::export_driver!(Elasticsearch; cancel_operation, mutate, describe_object);

#[cfg(test)]
mod tests {
    use super::*;
    use engine_driver_kit::ExportedSymbols;

    #[test]
    fn waiting_for_a_busy_connection_gives_up_instead_of_blocking_forever() {
        let connection = EsConnection::new(http::test_client());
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
        assert_eq!(capabilities.driver, "elasticsearch");
        assert_eq!(capabilities.uri_schemes, ["elasticsearch", "opensearch"]);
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
            Capability::QueryReadOnly,
            Capability::QueryRunToEnd,
        ] {
            assert!(capabilities.has(capability), "{capability}");
        }
        // Not advertised: no clusters to create, no schema listings, no exports.
        assert!(!capabilities.has(Capability::DatabaseCreate));
        assert!(!capabilities.has(Capability::MetadataSchemaColumns));
        assert!(!capabilities.has(Capability::MetadataSchemaProperties));
        assert!(!capabilities.has_any_export());
        assert!(capabilities.supports_mutation_kind("batch"));
        let dialect = capabilities.sql_dialect.as_ref().expect("dialect");
        assert_eq!(dialect.identifier_quote, "\"");
        assert_eq!(dialect.string_literal_quote, "'");
        assert!(!dialect.supports_schemas && !dialect.database_qualified_names);
        assert!(dialect.double_quote_identifiers && !dialect.string_backslash_escapes);
        for kind in ["database", "table", "view", "column"] {
            assert!(
                capabilities.navigator_kinds.iter().any(|k| k == kind),
                "{kind}"
            );
        }
    }

    fn canceller(connection: &EsConnection) -> EsCanceller {
        EsCanceller {
            client: Arc::clone(&connection.client),
            inflight: Arc::clone(&connection.inflight),
        }
    }

    #[test]
    fn a_cancel_that_the_server_ignores_abandons_the_request_after_the_grace_period() {
        let connection = EsConnection::new(http::test_client());
        let canceller = canceller(&connection);
        let (mark, _) = connection.inflight.begin(OperationId(1), 0);
        let (generation, _) = connection.inflight.target(OperationId(1)).unwrap();
        canceller.abandon_after_grace(generation, Duration::from_millis(300));
        std::thread::sleep(Duration::from_millis(150));
        assert!(connection.abandoned(Area::Query).is_none(), "still within the grace period");
        std::thread::sleep(Duration::from_millis(500));
        let error = connection.abandoned(Area::Query).expect("abandoned after the grace period");
        assert_eq!(error.code.as_deref(), Some("query.not_connected"));
        drop(mark);
        // A request that ends inside the grace period is left alone.
        let (mark, _) = connection.inflight.begin(OperationId(2), 0);
        let (generation, _) = connection.inflight.target(OperationId(2)).unwrap();
        canceller.abandon_after_grace(generation, Duration::from_millis(300));
        drop(mark);
        std::thread::sleep(Duration::from_millis(600));
        assert!(connection.abandoned(Area::Query).is_none());
    }

    #[test]
    fn a_cancel_names_only_the_request_of_its_own_operation() {
        let connection = EsConnection::new(http::test_client());
        let canceller = canceller(&connection);
        // Nothing in flight: nothing to do.
        assert!(canceller.cancel_query(OperationId(1)).is_ok());
        // Another operation's cancel does not touch this one.
        let (_mark, _) = connection.inflight.begin(OperationId(1), 0);
        assert!(canceller.cancel_query(OperationId(2)).is_ok());
        assert!(connection.inflight.target(OperationId(2)).is_none());
        assert!(connection.inflight.target(OperationId(1)).is_some());
    }

    #[test]
    fn a_cancel_cancels_the_tasks_of_its_request() {
        let (base, server) = http::serve(vec![
            r#"{"nodes":{"n1":{"tasks":{"n1:5":{"headers":{"X-Opaque-Id":"tablex-0-1"}}}}}}"#,
            r#"{}"#,
        ]);
        let connection = EsConnection::new(http::test_client_at(&base));
        let (_mark, opaque) = connection.inflight.begin(OperationId(1), 0);
        assert_eq!(opaque, "tablex-0-1");
        canceller(&connection).cancel_query(OperationId(1)).unwrap();
        let requests = server.join().unwrap();
        assert!(requests[1].starts_with("POST /_tasks/n1:5/_cancel"), "{}", requests[1]);
    }
}
