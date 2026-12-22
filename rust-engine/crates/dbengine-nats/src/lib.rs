//! NATS (core and JetStream) on the shared driver kit (ABI v2), over the official `async-nats`
//! client (pure Rust, rustls on ring).
//!
//! * Connection: `nats://user:pass@host:4222/?servers=h2:4222&auth=...&tls=true` (`config`):
//!   no authentication, user and password, token, NKey seed or a credentials file; TLS with a
//!   CA, a client certificate and the skip-verify switch of the other kinds.
//! * Names: a server has no databases. The navigator's root lists what a NATS server holds:
//!   JetStream streams, Key-Value buckets, Object stores and the server's own information
//!   (`navigator`). A Key-Value bucket and an Object store are streams of their own on the server
//!   (`KV_<bucket>`, `OBJ_<store>`); the first list leaves them out.
//! * Queries (`QueryRequest.kind`, capability token `query.nats`): `nats.info`, `nats.streams`,
//!   `nats.stream_info`, `nats.consumers`, `nats.messages` (`browse`), `nats.kv_keys`,
//!   `nats.kv_history` (`kv`), `nats.objects`, `nats.object_get` (`objects`), `nats.request`
//!   (`core`) and `nats.subscribe` (`subscribe`, a long poll like Redis Pub/Sub, on a session of
//!   its own).
//! * Browsing reads through an ephemeral pull consumer that is deleted when the page is read: no
//!   durable consumer, no state left on the server.
//! * Mutations (`MutationRequest.kind`, one `mutation.<kind>` token each, see `mutation`): publish,
//!   stream, consumer, Key-Value and Object store changes.
//! * Cancel: a request waits on the network at most [`OPERATION_TIMEOUT`] and ends at once when
//!   the host cancels it.

mod browse;
mod config;
mod core;
mod js;
mod kv;
mod mutation;
mod navigator;
mod objects;
mod payload;
mod permissions;
mod streams;
mod subscribe;
mod table;

use async_nats::{Client, ConnectOptions};
use config::{Auth, Config};
use permissions::{names, Violations};
use engine_driver_kit::api::{
    Capability, DriverCapabilities, MutationRequest, NavigatorPage, NavigatorRequest, OperationId, PageFlags,
    QueryRequest, RowField, RowFields,
};
use engine_driver_kit::{
    page_columns, BackendError, CellFormatter, ConnectRequest, DriverBackend, MutationOutcome, OperationGuard, Page,
    QueryOutput,
};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use table::{type_label, Table};
use tokio::sync::{watch, Mutex};

const DRIVER: &str = "nats";
/// One driver call (waiting for the connection included) may not take longer than this; a request
/// that names its own timeout (`nats.request`) is given that and a little more.
pub(crate) const OPERATION_TIMEOUT: Duration = Duration::from_secs(60);
/// A Key-Value or object store request, a file transfer: no overall limit but the host's cancel.
pub(crate) const TRANSFER_TIMEOUT: Duration = Duration::from_secs(24 * 3600);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Rows of a page when the request's `limit` is `0`.
pub(crate) const DEFAULT_ROWS: u64 = 100;
/// Hard cap on the rows of one page.
pub(crate) const MAX_ROWS: u64 = 10_000;

pub(crate) static RUNTIME: engine_ffi_util::DriverRuntime = engine_ffi_util::DriverRuntime::new("dbengine-nats-worker", 4);

/// What a page was read from, kept with it for `inspect_row`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum PageSource {
    #[default]
    Plain,
    /// A page of `nats.messages`: its rows are messages of this stream.
    Messages(String),
    /// A page of `nats.kv_keys` or `nats.kv_history`: its rows are entries of this bucket.
    Kv(String),
}

/// One connection.
pub struct NatsConn {
    pub(crate) client: Client,
    /// What the server refused to let this account publish or subscribe to.
    pub(crate) violations: Arc<Violations>,
    /// Serializes the operations of the connection: the kit has one active operation at a time.
    gate: Mutex<()>,
    /// The id of the operation the host cancelled last (`u64::MAX`: none).
    cancel: Arc<watch::Sender<u64>>,
    /// The subscriptions of `nats.subscribe` (see `subscribe`).
    pub(crate) subscriptions: Mutex<Option<subscribe::State>>,
    closed: AtomicBool,
}

impl NatsConn {
    pub(crate) fn check_open(&self) -> Result<(), BackendError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(BackendError::with_code("query.not_connected", "connection closed"));
        }
        Ok(())
    }
}

/// Cross-thread cancel handle: tells the operation in flight to stop. It holds no lock of the
/// connection, so cancelling never waits for the operation.
pub struct NatsCanceller {
    cancel: Arc<watch::Sender<u64>>,
}

/// Runs `future` on the driver runtime for the operation `id`: it ends with `<area>.cancelled` as
/// soon as the host cancels `id`, and with `operation.timeout` after `timeout`. A timeout of a
/// read can be repeated (`retryable`); a write (or a request, which a service may have acted on)
/// may have been applied, so it cannot.
pub(crate) async fn guarded<T>(
    connection: &NatsConn,
    id: OperationId,
    timeout: Duration,
    write: bool,
    future: impl Future<Output = Result<T, BackendError>>,
) -> Result<T, BackendError> {
    let wait_for_cancel = cancelled(connection.cancel.subscribe(), id);
    let area = if write { "mutation" } else { "query" };
    tokio::select! {
        outcome = tokio::time::timeout(timeout, future) => outcome.unwrap_or_else(|_| {
            let text = format!("NATS did not answer within {}s", timeout.as_secs());
            Err(if write {
                BackendError::with_code("operation.timeout", format!("{text}; the change may have been applied"))
            } else {
                BackendError::with_code("operation.timeout", text).retryable()
            })
        }),
        () = wait_for_cancel => Err(BackendError::with_code(
            if write { "mutation.cancelled" } else { "query.cancelled" },
            format!("{area} cancelled"),
        )),
    }
}

/// A request is a message a service may act on: one that got no answer is not to be sent again unasked.
fn not_to_be_repeated(error: BackendError) -> BackendError {
    if error.retryable {
        BackendError::with_code(error.code.unwrap_or_else(|| "operation.timeout".into()), format!("{}; it may have been handled", error.message))
    } else {
        error
    }
}

/// Returns when the host cancels the operation `id`.
async fn cancelled(mut cancel: watch::Receiver<u64>, id: OperationId) {
    loop {
        if *cancel.borrow_and_update() == id.0 {
            return;
        }
        if cancel.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Rows of a request's page: `limit` as a count, `0` meaning the default page.
pub(crate) fn page_rows(limit: u64) -> u64 {
    if limit == 0 {
        DEFAULT_ROWS
    } else {
        limit.min(MAX_ROWS)
    }
}

/// A page of rows as a kit result. `truncated`: more rows exist beyond this page.
pub(crate) fn output(table: Table, total: Option<u64>, truncated: bool, source: PageSource) -> Result<QueryOutput<PageSource>, BackendError> {
    let batch = table.finish()?;
    let columns = page_columns(&batch, type_label);
    Ok(QueryOutput {
        batch,
        columns,
        total_count: total,
        total_is_exact: total.is_some(),
        flags: PageFlags { truncated, cancelled: false, read_only: true },
        context: source,
    })
}

/// The `payload` of a request as an object (`null` is an empty one).
pub(crate) fn payload_of(request: &QueryRequest) -> &serde_json::Value {
    static EMPTY: serde_json::Value = serde_json::Value::Null;
    if request.payload.is_object() {
        &request.payload
    } else {
        &EMPTY
    }
}

pub(crate) fn text_of<'a>(payload: &'a serde_json::Value, name: &str) -> Option<&'a str> {
    payload.get(name).and_then(serde_json::Value::as_str).map(str::trim).filter(|text| !text.is_empty())
}

pub(crate) fn bad_request(message: impl Into<String>) -> BackendError {
    BackendError::with_code("query.bad_request", message)
}

/// Accepts any server certificate (`tls_verify=false`): the handshake still runs, the identity of
/// the server is not checked.
#[derive(Debug)]
struct AcceptAnyServer(Arc<rustls::crypto::CryptoProvider>);

impl rustls::client::danger::ServerCertVerifier for AcceptAnyServer {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// The rustls configuration of `tls_verify=false`, with the client certificate when there is one.
fn unverified_tls(config: &Config) -> Result<rustls::ClientConfig, BackendError> {
    use rustls::pki_types::pem::PemObject;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .map_err(|error| BackendError::new(format!("TLS setup failed: {error}")))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAnyServer(provider)));
    match (&config.client_cert, &config.client_key) {
        (Some(cert), Some(key)) => {
            let certs = rustls::pki_types::CertificateDer::pem_file_iter(cert)
                .and_then(|iter| iter.collect::<Result<Vec<_>, _>>())
                .map_err(|error| BackendError::with_code("connect.bad_request", format!("the client certificate {} cannot be read: {error}", cert.display())))?;
            let key = rustls::pki_types::PrivateKeyDer::from_pem_file(key)
                .map_err(|error| BackendError::with_code("connect.bad_request", format!("the client key {} cannot be read: {error}", key.display())))?;
            builder.with_client_auth_cert(certs, key).map_err(|error| BackendError::with_code("connect.bad_request", format!("the client certificate does not fit its key: {error}")))
        }
        _ => Ok(builder.with_no_client_auth()),
    }
}

async fn open(config: &Config, violations: Arc<Violations>) -> Result<Client, BackendError> {
    // The first caller of this library installs the provider; later ones find it there.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let file_error = |what: &str, path: &std::path::Path, error: std::io::Error| {
        BackendError::with_code("connect.bad_request", format!("the {what} {} cannot be read: {error}", path.display()))
    };
    let mut options = match &config.auth {
        Auth::None => ConnectOptions::new(),
        Auth::UserPassword { user, password } => ConnectOptions::with_user_and_password(user.clone(), password.clone()),
        Auth::Token(token) => ConnectOptions::with_token(token.clone()),
        Auth::NKey(seed) => ConnectOptions::with_nkey(seed.clone()),
        Auth::Credentials(path) => ConnectOptions::with_credentials_file(path).await.map_err(|error| file_error("credentials file", path, error))?,
    };
    options = options
        .name(config.name.clone().unwrap_or_else(|| "tablex".into()))
        .connection_timeout(CONNECT_TIMEOUT)
        .request_timeout(Some(Duration::from_secs(30)))
        // The address's own server is tried first and `servers=` after it, as written.
        .retain_servers_order()
        .event_callback(move |event| {
            violations.note(&event);
            std::future::ready(())
        });
    if config.require_tls {
        options = options.require_tls(true);
    }
    if let Some(name) = &config.tls_server_name {
        options = options.tls_server_name(name);
        if config.leaves_tls_to_the_server() {
            options = options.tls_optional();
        }
    }
    if config.ignore_discovered() {
        options = options.ignore_discovered_servers();
    }
    if config.tls_first {
        options = options.tls_first();
    }
    if config.require_tls && !config.tls_verify {
        options = options.tls_client_config(unverified_tls(config)?);
    } else {
        if let Some(ca) = &config.ca_cert {
            if !ca.is_file() {
                return Err(BackendError::with_code("connect.bad_request", format!("the CA certificate {} does not exist", ca.display())));
            }
            options = options.add_root_certificates(ca.clone());
        }
        if let (Some(cert), Some(key)) = (&config.client_cert, &config.client_key) {
            options = options.add_client_certificate(cert.clone(), key.clone());
        }
    }
    options.connect(config.urls()).await.map_err(|error| connect_error(&error, config))
}

/// A connect failure in the words the host looks for (`is_auth_failure` reads "authorization
/// violation" and "authentication").
fn connect_error(error: &async_nats::ConnectError, config: &Config) -> BackendError {
    failure_text(&error.to_string(), config)
}

fn failure_text(text: &str, config: &Config) -> BackendError {
    let lower = text.to_ascii_lowercase();
    if lower.contains("authorization") || lower.contains("authentication") {
        return BackendError::with_code("connect.auth_failed", format!("NATS authentication failed: {text}"));
    }
    // A server that needs TLS is checked against the name in the address, and a local address (a tunnel's end) is not a name the
    // certificate carries: say what to add instead of the certificate error alone.
    // Only a wrong name: an unknown CA or a missing client certificate would send the user to the wrong setting.
    let wrong_name = lower.contains("notvalidforname") || lower.contains("not valid for name");
    if wrong_name && config.ignore_discovered() && config.tls_server_name.is_none() {
        return BackendError::new(format!(
            "NATS connection failed: {text}. The address is a local one, so the server's certificate cannot match it: add `tls_server_name=<the server's name>` to the address (a connection through an SSH tunnel does this by itself)"
        ));
    }
    BackendError::new(format!("NATS connection failed: {text}"))
}

pub(crate) struct NatsBackend;

impl DriverBackend for NatsBackend {
    type Connection = NatsConn;
    type PageContext = PageSource;
    type Canceller = NatsCanceller;

    fn capabilities() -> DriverCapabilities {
        let mut features: Vec<String> = [Capability::Navigator, Capability::QueryArrowCData, Capability::OperationCancel, Capability::QueryNats]
            .map(|capability| capability.as_str().to_owned())
            .into();
        features.extend(mutation::KINDS.iter().map(|kind| format!("mutation.{kind}")));
        let mut capabilities = DriverCapabilities::new(DRIVER, "NATS", features);
        capabilities.uri_schemes = vec!["nats".into()];
        capabilities.editors = Vec::new();
        capabilities.navigator_kinds = navigator::NAVIGATOR_KINDS.map(String::from).into();
        capabilities
    }

    fn shutdown() {
        RUNTIME.stop();
    }

    fn connect(request: &ConnectRequest) -> Result<NatsConn, BackendError> {
        let config = Config::parse(&request.uri)?;
        RUNTIME.block_on(async {
            let violations = Arc::new(Violations::default());
            let client = open(&config, Arc::clone(&violations)).await?;
            let (cancel, _) = watch::channel(u64::MAX);
            Ok(NatsConn {
                client,
                violations,
                gate: Mutex::new(()),
                cancel: Arc::new(cancel),
                subscriptions: Mutex::new(None),
                closed: AtomicBool::new(false),
            })
        })
    }

    fn disconnect(connection: &NatsConn) {
        connection.closed.store(true, Ordering::Release);
        // Ends the subscriptions of the session now; the client closes with its last handle. A poll that holds the lock is ending the
        // same way: the subscriptions go with the connection when the last handle of it does.
        if let Ok(mut subscriptions) = connection.subscriptions.try_lock() {
            subscriptions.take();
        }
    }

    fn list_nav_nodes(connection: &NatsConn, request: &NavigatorRequest) -> Result<NavigatorPage, BackendError> {
        connection.check_open()?;
        RUNTIME.block_on(async {
            tokio::time::timeout(OPERATION_TIMEOUT, navigator::list(connection, request))
                .await
                .unwrap_or_else(|_| Err(BackendError::with_code("operation.timeout", "NATS did not answer in time").retryable()))
        })
    }

    fn open_query(
        connection: &NatsConn,
        request: &QueryRequest,
        operation: &mut OperationGuard<'_>,
    ) -> Result<QueryOutput<PageSource>, BackendError> {
        RUNTIME.block_on(async {
            let gate = connection.gate.lock().await;
            let active = operation.activate(gate)?;
            connection.check_open()?;
            let timeout = match request.kind.as_str() {
                "nats.object_get" => TRANSFER_TIMEOUT,
                "nats.request" => core::request_timeout(payload_of(request)) + Duration::from_secs(5),
                _ => OPERATION_TIMEOUT,
            };
            // A request the account may not send ends at once, saying so.
            let object = request.object.as_deref().map(str::trim).filter(|name| !name.is_empty());
            let sent = text_of(payload_of(request), "subject");
            let about = |subject: &str| object.is_some_and(|object| names(subject, object)) || sent == Some(subject);
            let query = connection.violations.watched("query", about, dispatch_query(connection, request));
            let mut outcome = guarded(connection, active.operation_id(), timeout, false, query).await;
            if request.kind == "nats.request" {
                outcome = outcome.map_err(not_to_be_repeated);
            }
            drop(active);
            outcome
        })
    }

    fn canceller(connection: &NatsConn) -> Result<NatsCanceller, BackendError> {
        Ok(NatsCanceller { cancel: Arc::clone(&connection.cancel) })
    }

    fn cancel(canceller: &NatsCanceller, operation: OperationId) -> Result<(), BackendError> {
        canceller.cancel.send_replace(operation.0);
        Ok(())
    }

    fn cell_formatter(page: &Page<PageSource>, column: usize) -> CellFormatter<'_> {
        CellFormatter::new(page.batch.column(column))
    }

    fn inspect_row(page: &Page<PageSource>, row: usize) -> Result<RowFields, BackendError> {
        let mut fields = engine_driver_kit::default_inspect_row::<Self>(page, row);
        let cell = |name: &str| {
            page.columns
                .iter()
                .position(|column| column.name == name)
                .and_then(|index| fields.fields.get(index))
                .map(|field| field.value.clone())
                .unwrap_or(serde_json::Value::Null)
        };
        let identity = match &page.context {
            PageSource::Messages(stream) => serde_json::json!({ "stream": stream, "seq": cell("seq") }),
            PageSource::Kv(bucket) => serde_json::json!({ "bucket": bucket, "key": cell("key"), "revision": cell("revision") }),
            PageSource::Plain => serde_json::json!({}),
        };
        fields.mutation_identity = identity;
        // The value of a live entry of a bucket can be edited: a new revision is written.
        if matches!(page.context, PageSource::Kv(_)) && matches!(cell("operation").as_str(), Some("PUT")) {
            for RowField { name, editable, .. } in &mut fields.fields {
                *editable = name == "value";
            }
        }
        Ok(fields)
    }

    fn mutate(
        connection: &NatsConn,
        request: &MutationRequest,
        operation: &mut OperationGuard<'_>,
    ) -> Result<MutationOutcome, BackendError> {
        RUNTIME.block_on(async {
            let gate = connection.gate.lock().await;
            let active = operation.activate(gate)?;
            connection.check_open()?;
            let timeout = if request.kind == "object_put" { TRANSFER_TIMEOUT } else { OPERATION_TIMEOUT };
            let object = request.object.as_deref().map(str::trim).filter(|name| !name.is_empty());
            let sent = text_of(&request.payload, "subject").filter(|_| request.kind == "publish");
            // An upload first asks whether the object is there, and goes on when it may not; last it purges the old version, which the
            // change says itself. Only a refusal of the upload ends it.
            let upload = request.kind == "object_put";
            let around = |subject: &str| upload && ["$JS.API.STREAM.MSG.GET.", "$JS.API.DIRECT.GET.", "$JS.API.STREAM.PURGE."].iter().any(|api| subject.starts_with(api));
            let about = |subject: &str| (object.is_some_and(|object| names(subject, object)) && !around(subject)) || sent == Some(subject);
            let change = connection.violations.watched("mutation", about, mutation::run(connection, request));
            let outcome = guarded(connection, active.operation_id(), timeout, true, change).await;
            drop(active);
            outcome.map(MutationOutcome::new)
        })
    }
}

async fn dispatch_query(connection: &NatsConn, request: &QueryRequest) -> Result<QueryOutput<PageSource>, BackendError> {
    match request.kind.as_str() {
        "nats.info" => streams::server_info(connection).await,
        "nats.streams" => streams::list(connection, request).await,
        "nats.stream_info" => streams::stream_info(connection, request).await,
        "nats.consumers" => streams::consumers(connection, request).await,
        "nats.messages" => browse::messages(connection, request).await,
        "nats.kv_keys" => kv::keys(connection, request).await,
        "nats.kv_history" => kv::history(connection, request).await,
        "nats.objects" => objects::list(connection, request).await,
        "nats.object_get" => objects::download(connection, request).await,
        "nats.request" => core::request(connection, request).await,
        "nats.subscribe" => subscribe::poll(connection, request).await,
        other => Err(BackendError::with_code(
            "query.unsupported",
            format!("NATS accepts kind=nats.info, nats.streams, nats.stream_info, nats.consumers, nats.messages, nats.kv_keys, nats.kv_history, nats.objects, nats.object_get, nats.request or nats.subscribe, got `{other}`"),
        )),
    }
}

engine_driver_kit::export_driver!(NatsBackend; cancel_operation, mutate);

#[cfg(test)]
mod tests {
    use super::*;
    use engine_driver_kit::ExportedSymbols;

    #[test]
    fn a_certificate_failure_on_a_local_address_says_to_name_the_server() {
        let local = Config::parse("nats://127.0.0.1:40001").unwrap();
        let error = failure_text("invalid peer certificate: NotValidForName", &local);
        assert!(error.message.contains("tls_server_name"), "{}", error.message);
        // A named server, a remote address and other failures keep their own words.
        let named = Config::parse("nats://127.0.0.1:40001?tls_server_name=nats.example.com").unwrap();
        assert!(!failure_text("invalid peer certificate: NotValidForName", &named).message.contains("add `tls_server_name"));
        let remote = Config::parse("nats://nats.example.com").unwrap();
        assert!(!failure_text("invalid peer certificate: NotValidForName", &remote).message.contains("local one"));
        // rustls's longer wording of the same failure.
        let long = "invalid peer certificate: certificate not valid for name \"127.0.0.1\"; certificate is only valid for DnsName(\"nats.example.com\")";
        assert!(failure_text(long, &local).message.contains("add `tls_server_name"));
        // Another certificate problem has nothing to do with the name.
        for other in ["invalid peer certificate: UnknownIssuer", "received fatal alert: CertificateRequired", "invalid peer certificate: Expired"] {
            assert!(!failure_text(other, &local).message.contains("tls_server_name"), "{other}");
        }
        assert_eq!(failure_text("authorization violation", &local).code.as_deref(), Some("connect.auth_failed"));
    }

    #[test]
    fn capabilities_match_the_exported_symbols() {
        let capabilities = NatsBackend::capabilities();
        ExportedSymbols::CANCEL_OPERATION
            .union(ExportedSymbols::MUTATE)
            .validate(&capabilities)
            .expect("exports exactly what is advertised");
        assert_eq!(capabilities.driver, "nats");
        assert_eq!(capabilities.uri_schemes, ["nats"]);
        assert!(capabilities.has(Capability::Navigator) && capabilities.has(Capability::QueryArrowCData));
        assert!(capabilities.has(Capability::QueryNats));
        assert!(!capabilities.has(Capability::QuerySql) && capabilities.sql_dialect.is_none());
        assert!(!capabilities.has_any_export());
        for kind in mutation::KINDS {
            assert!(capabilities.supports_mutation_kind(kind), "{kind}");
        }
        assert!(!capabilities.supports_mutation_kind("insert"));
        for kind in navigator::NAVIGATOR_KINDS {
            assert!(capabilities.navigator_kinds.iter().any(|k| k == kind), "{kind}");
        }
    }

    #[test]
    fn a_request_that_got_no_answer_is_not_offered_again() {
        let timeout = BackendError::with_code("operation.timeout", "NATS did not answer within 10s").retryable();
        let error = not_to_be_repeated(timeout);
        assert!(!error.retryable && error.message.contains("may have been handled"), "{}", error.message);
        assert_eq!(error.code.as_deref(), Some("operation.timeout"));
        assert_eq!(not_to_be_repeated(BackendError::new("no")).message, "no");
    }

    #[test]
    fn page_rows_defaults_and_caps() {
        assert_eq!(page_rows(0), DEFAULT_ROWS);
        assert_eq!(page_rows(25), 25);
        assert_eq!(page_rows(u64::MAX), MAX_ROWS);
    }

    #[test]
    fn a_cancel_ends_the_operation_it_names_and_only_that_one() {
        RUNTIME.block_on(async {
            // A connection is not needed to cancel: the watch channel is the whole mechanism.
            let (sender, _) = watch::channel(u64::MAX);
            let sender = Arc::new(sender);
            let canceller = NatsCanceller { cancel: Arc::clone(&sender) };
            let mine = tokio::spawn(cancelled(sender.subscribe(), OperationId(7)));
            canceller.cancel.send_replace(8);
            assert!(!mine.is_finished());
            canceller.cancel.send_replace(7);
            tokio::time::timeout(Duration::from_secs(2), mine).await.unwrap().unwrap();
        });
    }
}
