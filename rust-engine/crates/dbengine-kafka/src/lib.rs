//! Apache Kafka on the shared driver kit (ABI v2), over the wire protocol (pure Rust, no
//! librdkafka): the messages are `kafka-protocol`'s codecs, the client is ours.
//!
//! * Connection: `kafka://user:pass@broker1:9092,broker2:9092/?sasl=scram-sha-256&tls=true&...`
//!   (`config`). SASL PLAIN, SCRAM-SHA-256 and SCRAM-SHA-512, TLS with a CA and a client
//!   certificate, and `route=` entries that send the dial of an advertised broker to a local
//!   address (an SSH tunnel). One connection per broker, opened when a request needs it
//!   (`cluster`, `wire`).
//! * Names: the one `database` is the cluster; its three schemas are `topics`, `groups` and
//!   `brokers`, and the tables of a schema are the topics, the consumer groups and the brokers
//!   (`navigator`, `describe`). The columns of a topic are the columns of the message browser.
//! * Query: one command of the Kafka language per request (`engine_driver_kit::kafka`):
//!   `CONSUME` browses messages without joining a group or committing an offset, `SHOW`,
//!   `DESCRIBE` and `LAG` read the cluster, `PRODUCE`, `CREATE`, `ALTER`, `RESET` and `DELETE`
//!   change it (`query`, `exec`). `payload.read_only` refuses what changes something;
//!   `payload.confirmed` is needed for what cannot be taken back.
//! * Cancel: every wait of a request polls the kit's cancel flag.
//! * No mutations: nothing is edited in place; messages are append-only.

mod cluster;
mod config;
mod describe;
mod exec;
#[cfg(test)]
mod fake;
mod merge;
mod navigator;
mod query;
mod records;
mod sasl;
mod table;
mod tls;
mod wire;

use cluster::Cluster;
use config::Config;
use engine_driver_kit::api::{
    Capability, DriverCapabilities, NavigatorPage, NavigatorRequest, OperationId, QueryRequest, RowFields,
    SqlDialectInfo,
};
use engine_driver_kit::{
    default_inspect_row, BackendError, ConnectRequest, DriverBackend, OperationGuard, Page, QueryOutput,
};
use records::Shape;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

const DRIVER: &str = "kafka";
/// How long a call waits for the connection while another call still holds it.
pub(crate) const GATE_WAIT: Duration = Duration::from_secs(30);

/// Guards the connection for the whole of one user operation, so requests never interleave.
pub(crate) struct Gate;

/// One kit connection.
pub struct KafkaConnection {
    gate: Mutex<Gate>,
    pub(crate) cluster: Mutex<Cluster>,
    pub(crate) show_internal: bool,
    pub(crate) request_timeout: Duration,
    closed: AtomicBool,
}

impl KafkaConnection {
    pub(crate) fn check_open(&self, code: &'static str) -> Result<(), BackendError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(BackendError::with_code(code, "connection closed"));
        }
        Ok(())
    }

    /// The connection, exclusively, for one operation. Waits for at most [`GATE_WAIT`]: a call
    /// that still holds it is stuck on a broker that does not answer, and the next call must fail
    /// (`<area>.busy`) instead of waiting with it.
    pub(crate) fn lock(&self, busy: &'static str, not_connected: &'static str) -> Result<MutexGuard<'_, Gate>, BackendError> {
        self.lock_within(busy, not_connected, GATE_WAIT)
    }

    fn lock_within(&self, busy: &'static str, not_connected: &'static str, wait: Duration) -> Result<MutexGuard<'_, Gate>, BackendError> {
        let deadline = Instant::now() + wait;
        let mut pause = Duration::from_millis(1);
        loop {
            match self.gate.try_lock() {
                Ok(guard) => return Ok(guard),
                Err(TryLockError::Poisoned(_)) => {
                    return Err(BackendError::with_code(not_connected, "the connection state is poisoned"))
                }
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(pause);
                    pause = (pause * 2).min(Duration::from_millis(50));
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(BackendError::with_code(
                        busy,
                        "the connection is busy with another request that has not finished; try again",
                    )
                    .retryable())
                }
            }
        }
    }

    pub(crate) fn cluster(&self, not_connected: &'static str) -> Result<MutexGuard<'_, Cluster>, BackendError> {
        self.cluster
            .lock()
            .map_err(|_| BackendError::with_code(not_connected, "the connection state is poisoned"))
    }
}

/// What a message page remembers: the shape of the key and of the value of each row.
type PageShapes = Option<Arc<Vec<[Shape; 2]>>>;

/// The capabilities the driver advertises: exactly what it implements.
fn capabilities() -> DriverCapabilities {
    let mut capabilities = DriverCapabilities::new(
        DRIVER,
        "Apache Kafka",
        [
            Capability::Navigator,
            Capability::QuerySql,
            Capability::QueryArrowCData,
            Capability::OperationCancel,
            Capability::MetadataTableProperties,
            Capability::QueryReadOnly,
            Capability::QueryRunToEnd,
        ]
        .map(|capability| capability.as_str().to_owned())
        .into(),
    );
    capabilities.uri_schemes = vec!["kafka".to_owned()];
    capabilities.editors = vec!["sql".into()];
    capabilities.navigator_kinds = navigator::NAVIGATOR_KINDS.map(String::from).into();
    capabilities.sql_dialect = Some(SqlDialectInfo {
        identifier_quote: "\"".into(),
        string_literal_quote: "'".into(),
        supports_schemas: true,
        database_qualified_names: false,
        like_requires_text_cast: false,
        string_backslash_escapes: false,
        double_quote_identifiers: true,
        bracket_identifiers: false,
    });
    capabilities
}

/// Kafka backend.
struct Kafka;

impl DriverBackend for Kafka {
    type Connection = KafkaConnection;
    type PageContext = PageShapes;
    type Canceller = ();

    fn capabilities() -> DriverCapabilities {
        capabilities()
    }

    fn connect(request: &ConnectRequest) -> Result<KafkaConnection, BackendError> {
        let config = Config::parse(&request.uri)?;
        let tls = config.tls.as_ref().map(tls::client_config).transpose()?;
        let (show_internal, request_timeout) = (config.show_internal, config.request_timeout);
        let mut cluster = Cluster::new(Arc::new(config), tls);
        // Reach the cluster now, so a wrong address or password fails the connect.
        let never = || false;
        let control = wire::Control { cancelled: &never, timeout: request_timeout };
        cluster.describe_cluster(&control)?;
        Ok(KafkaConnection {
            gate: Mutex::new(Gate),
            cluster: Mutex::new(cluster),
            show_internal,
            request_timeout,
            closed: AtomicBool::new(false),
        })
    }

    fn disconnect(connection: &KafkaConnection) {
        connection.closed.store(true, Ordering::Release);
    }

    fn list_nav_nodes(connection: &KafkaConnection, request: &NavigatorRequest) -> Result<NavigatorPage, BackendError> {
        navigator::list_nav_nodes(connection, request)
    }

    fn open_query(
        connection: &KafkaConnection,
        request: &QueryRequest,
        operation: &mut OperationGuard<'_>,
    ) -> Result<QueryOutput<PageShapes>, BackendError> {
        query::open_query(connection, request, operation)
    }

    fn canceller(_connection: &KafkaConnection) -> Result<(), BackendError> {
        Ok(())
    }

    /// Nothing to do: the kit records the cancel and every wait of a request polls it.
    fn cancel(_canceller: &(), _operation: OperationId) -> Result<(), BackendError> {
        Ok(())
    }

    /// The key and the value of a message are shown as they are; the value of a JSON message is
    /// pretty-printed in the detail panel.
    fn inspect_row(page: &Page<PageShapes>, row: usize) -> Result<RowFields, BackendError> {
        let mut fields = default_inspect_row::<Self>(page, row);
        if let Some(shapes) = &page.context {
            if let Some([key, value]) = shapes.get(row) {
                for (name, shape) in [("key", key), ("value", value)] {
                    if let Some(field) = fields.fields.iter_mut().find(|field| field.name == name) {
                        field.native_type = shape.label().to_owned();
                        if *shape == Shape::Json {
                            if let Some(text) = field.value.as_str().and_then(|text| records::pretty(text.as_bytes())) {
                                field.display_text = text;
                            }
                        }
                    }
                }
            }
        }
        Ok(fields)
    }

    fn describe_object(connection: &KafkaConnection, request: &serde_json::Value) -> Result<serde_json::Value, BackendError> {
        describe::describe_object(connection, request)
    }
}

engine_driver_kit::export_driver!(Kafka; cancel_operation, describe_object);

#[cfg(test)]
mod tests {
    use super::*;
    use engine_driver_kit::ExportedSymbols;

    fn test_connection() -> KafkaConnection {
        let config = Config::parse("kafka://127.0.0.1:1").unwrap();
        KafkaConnection {
            gate: Mutex::new(Gate),
            cluster: Mutex::new(Cluster::new(Arc::new(config), None)),
            show_internal: false,
            request_timeout: Duration::from_secs(1),
            closed: AtomicBool::new(false),
        }
    }

    #[test]
    fn a_listing_behind_a_request_that_does_not_end_says_the_connection_is_busy_instead_of_waiting_with_it() {
        let connection = test_connection();
        let running = connection.lock("query.busy", "query.not_connected").expect("a query holds the gate");
        let started = Instant::now();
        let error = connection
            .lock_within("navigator.busy", "navigator.not_connected", Duration::from_millis(150))
            .err()
            .expect("busy");
        assert_eq!(error.code.as_deref(), Some("navigator.busy"));
        assert!(error.retryable && started.elapsed() >= Duration::from_millis(150) && started.elapsed() < Duration::from_secs(3));
        drop(running);
        assert!(connection.lock_within("navigator.busy", "navigator.not_connected", Duration::from_millis(150)).is_ok());
    }

    #[test]
    fn capabilities_match_the_exported_symbols_and_describe_the_dialect() {
        let capabilities = capabilities();
        ExportedSymbols::CANCEL_OPERATION
            .union(ExportedSymbols::DESCRIBE_OBJECT)
            .validate(&capabilities)
            .expect("exports exactly what is advertised");
        assert_eq!(capabilities.driver, "kafka");
        assert_eq!(capabilities.uri_schemes, ["kafka"]);
        for capability in [
            Capability::Navigator,
            Capability::QuerySql,
            Capability::QueryArrowCData,
            Capability::OperationCancel,
            Capability::MetadataTableProperties,
            Capability::QueryReadOnly,
            Capability::QueryRunToEnd,
        ] {
            assert!(capabilities.has(capability), "{capability}");
        }
        // Messages are appended and read, never edited in place.
        assert!(!capabilities.has_any_mutation() && !capabilities.has_any_export());
        assert!(!capabilities.has(Capability::MetadataSchemaColumns));
        let dialect = capabilities.sql_dialect.as_ref().expect("dialect");
        assert!(dialect.supports_schemas && !dialect.database_qualified_names);
        for kind in ["database", "schema", "table", "column"] {
            assert!(capabilities.navigator_kinds.iter().any(|k| k == kind), "{kind}");
        }
    }
}
