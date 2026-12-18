//! Elasticsearch's and OpenSearch's REST API over a small synchronous client (`ureq` with
//! rustls): requests, error mapping, the reply-size cap, the statement in flight and the cancel.
//! No query decisions are made here.
//!
//! * Credentials travel only as HTTP Basic or `ApiKey` over TLS (see `config`), never in the URL,
//!   and the client never follows a redirect (a redirect would send them to another origin).
//! * Three pools: user requests, which may run for minutes, with a long reply timeout; catalog
//!   calls, which are bounded, so they never wait behind a user request; and the cancel.
//! * Every user request carries an `X-Opaque-Id` naming its operation. A cancel lists the tasks
//!   of the cluster, cancels the ones that carry the id, and the server then ends the request
//!   with `task_cancelled_exception`. A server that does not react within the grace period is
//!   given up on locally (see [`Guarded`]): the connection is dropped, which also stops a search.

use crate::config::Config;
use base64::Engine as _;
use engine_driver_kit::api::OperationId;
use engine_driver_kit::BackendError;
use serde_json::Value;
use std::fmt;
use std::io::{self, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use ureq::tls::{Certificate, RootCerts, TlsConfig};
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{
    Buffers, Connector, DefaultConnector, NextTimeout, Transport,
};
use ureq::Agent;

/// The most one reply (a page of rows) may weigh before the query is stopped with
/// `query.reply_too_large`.
pub(crate) const MAX_REPLY_BYTES: u64 = 512 * 1024 * 1024;
const MAX_ERROR_BYTES: u64 = 64 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// One catalog call, and the whole of it.
const META_TIMEOUT: Duration = Duration::from_secs(60);
/// The cancel (`GET _tasks`, `POST _cancel`): it must not wait the catalog's timeouts on a
/// black-holed network.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(5);
/// The most a user request waits for the headers of its reply, and for its body. A search answers
/// when it is done, so this is the longest a query may run on the client's side (the server's own
/// timeouts are set to match, see `sql`); a reply that takes longer is a dead peer or a query
/// nobody waits for, and ends as an interrupted request instead of holding the connection until
/// the user cancels.
pub(crate) const QUERY_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const QUERY_RECV_BODY: Duration = Duration::from_secs(30 * 60);
/// Below the server's keep-alive, so a pooled connection is never one the server already closed.
const IDLE_AGE: Duration = Duration::from_secs(20);
/// A catalog `GET` that a proxy or a busy node answered with one of these is asked again.
const TRANSIENT: [u16; 3] = [502, 503, 504];
const RETRIES: u32 = 3;

/// Which kind of server answered `GET /`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Flavor {
    Elasticsearch,
    OpenSearch,
}

impl Flavor {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Elasticsearch => "Elasticsearch",
            Self::OpenSearch => "OpenSearch",
        }
    }
}

/// What `GET /` says about the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ServerInfo {
    pub flavor: Flavor,
    pub version: String,
    pub cluster_name: String,
    /// OpenSearch: the row counts at which its SQL plugin cuts a reply that has no cursor (see
    /// `sql::row_caps`). Empty for Elasticsearch, and until it has been read.
    pub sql_row_caps: Vec<u64>,
}

impl ServerInfo {
    /// `version.distribution == "opensearch"` is OpenSearch; anything else is Elasticsearch.
    pub(crate) fn parse(reply: &Value) -> Result<Self, HttpError> {
        let version = reply
            .get("version")
            .filter(|version| version.is_object())
            .ok_or_else(|| {
                HttpError::Protocol(
                    "the server's answer is not that of Elasticsearch or OpenSearch (no version)"
                        .into(),
                )
            })?;
        let flavor = match version.get("distribution").and_then(Value::as_str) {
            Some("opensearch") => Flavor::OpenSearch,
            _ => Flavor::Elasticsearch,
        };
        Ok(Self {
            flavor,
            version: version
                .get("number")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            cluster_name: reply
                .get("cluster_name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .unwrap_or("cluster")
                .to_owned(),
            sql_row_caps: Vec::new(),
        })
    }
}

/// Which connection pool a request uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Plane {
    /// User requests: no overall timeout.
    Query,
    /// Catalog calls: bounded, and a `GET` is asked again when a node is busy.
    Meta,
}

#[derive(Debug)]
pub(crate) enum HttpError {
    /// The server answered with an error: HTTP status, the error's `type` and its reason.
    Server {
        status: u16,
        kind: Option<String>,
        message: String,
    },
    /// The server could not be reached (DNS, connect, TLS, timeout).
    Connect(String),
    /// The reply broke while it was being read.
    Stream(String),
    /// A reply exceeded [`MAX_REPLY_BYTES`].
    TooLarge,
    /// The reply is not what the driver expects.
    Protocol(String),
    /// The wait was ended because the host asked to cancel the operation.
    Cancelled,
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Server {
                kind: Some(kind),
                message,
                ..
            } => write!(f, "{message} ({kind})"),
            Self::Server { message, .. } => f.write_str(message),
            Self::Connect(reason) => write!(f, "cannot reach the server: {reason}"),
            Self::Stream(reason) => write!(f, "the reply was interrupted: {reason}"),
            Self::TooLarge => write!(
                f,
                "a reply is larger than {} MiB; narrow the query or lower the page size",
                MAX_REPLY_BYTES / (1024 * 1024)
            ),
            Self::Protocol(reason) => f.write_str(reason),
            Self::Cancelled => f.write_str("operation cancelled"),
        }
    }
}

impl std::error::Error for HttpError {}

impl HttpError {
    pub(crate) fn status(&self) -> Option<u16> {
        match self {
            Self::Server { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// The server's error type (`index_not_found_exception`, `verification_exception` ...).
    pub(crate) fn kind(&self) -> Option<&str> {
        match self {
            Self::Server { kind, .. } => kind.as_deref(),
            _ => None,
        }
    }

    /// The index or document the request names does not exist.
    pub(crate) fn is_not_found(&self) -> bool {
        self.status() == Some(404)
    }

    /// The server stopped the request itself (a cancelled task).
    fn is_task_cancelled(&self) -> bool {
        self.kind() == Some("task_cancelled_exception")
    }

    /// After a write failed this way, the server may or may not have applied it: the connection
    /// broke or the wait was cut short. A server's own refusal (a mapping conflict, a version
    /// conflict, a permission) is the opposite: nothing was applied.
    pub(crate) fn outcome_unknown(&self) -> bool {
        match self {
            Self::Connect(_) | Self::Stream(_) | Self::TooLarge | Self::Cancelled => true,
            Self::Protocol(_) => true,
            Self::Server { status, .. } => TRANSIENT.contains(status) || *status == 429,
        }
    }
}

/// The API area of a call, for the error codes the contract names per area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Area {
    Query,
    Mutation,
    Navigator,
    Describe,
}

impl Area {
    fn failed(self) -> &'static str {
        match self {
            Self::Query => "query.failed",
            Self::Mutation => "mutation.failed",
            Self::Navigator => "navigator.failed",
            Self::Describe => "describe.failed",
        }
    }

    pub(crate) fn busy(self) -> &'static str {
        match self {
            Self::Query => "query.busy",
            Self::Mutation => "mutation.busy",
            Self::Navigator => "navigator.busy",
            Self::Describe => "describe.busy",
        }
    }

    pub(crate) fn not_connected(self) -> &'static str {
        match self {
            Self::Query => "query.not_connected",
            Self::Mutation => "mutation.not_connected",
            Self::Navigator => "navigator.not_connected",
            Self::Describe => "describe.not_connected",
        }
    }
}

impl HttpError {
    /// Maps the failure to a wire error. `cancel_requested`: the host asked to cancel the
    /// operation, so a stopped request is `query.cancelled`; a stop nobody asked for (the
    /// connection broke mid-reply, another user cancelled the task) is retryable
    /// `query.interrupted`.
    pub(crate) fn into_backend(self, area: Area, cancel_requested: bool) -> BackendError {
        let interrupted = matches!(self, Self::Stream(_) | Self::Cancelled) || self.is_task_cancelled();
        if interrupted && area == Area::Query {
            return if cancel_requested {
                BackendError::with_code("query.cancelled", "operation cancelled")
            } else {
                BackendError::with_code("query.interrupted", self.to_string()).retryable()
            };
        }
        if interrupted && area == Area::Mutation {
            return if cancel_requested {
                BackendError::with_code("mutation.cancelled", "operation cancelled")
            } else {
                BackendError::with_code("mutation.interrupted", self.to_string()).retryable()
            };
        }
        let retryable = match &self {
            Self::Connect(_) => true,
            Self::Server { status, .. } => TRANSIENT.contains(status) || *status == 429,
            _ => false,
        };
        let error = match self {
            Self::TooLarge if area == Area::Query => {
                BackendError::with_code("query.reply_too_large", Self::TooLarge.to_string())
            }
            error => BackendError::with_code(area.failed(), error.to_string()),
        };
        if retryable {
            error.retryable()
        } else {
            error
        }
    }
}

// ---------------------------------------------------------------------------------------
// The request in flight, for the cancel.
// ---------------------------------------------------------------------------------------

struct Slot {
    operation: OperationId,
    generation: u64,
    /// The `X-Opaque-Id` the requests of the operation carry.
    opaque: String,
}

/// The operation in flight and the flag that ends its blocked wait for the reply (see
/// [`Guarded`]).
#[derive(Default)]
pub(crate) struct Inflight {
    slot: Mutex<Option<Slot>>,
    generation: AtomicU64,
    abandon: Arc<AtomicBool>,
}

/// Marks an operation as the one in flight until dropped.
#[must_use = "the mark ends when the value is dropped"]
pub(crate) struct InflightMark<'a>(&'a Inflight);

impl Drop for InflightMark<'_> {
    fn drop(&mut self) {
        *self.0.lock() = None;
    }
}

impl Inflight {
    pub(crate) fn with_abandon_flag(abandon: Arc<AtomicBool>) -> Self {
        Self {
            slot: Mutex::default(),
            generation: AtomicU64::new(0),
            abandon,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Option<Slot>> {
        self.slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Another operation is the one in flight now: the flag of the last one is not the next
    /// one's. Returns the mark and the opaque id the operation's requests carry.
    pub(crate) fn begin(&self, operation: OperationId, nonce: u64) -> (InflightMark<'_>, String) {
        let opaque = format!("tablex-{nonce:x}-{}", operation.0);
        let mut slot = self.lock();
        *slot = Some(Slot {
            operation,
            generation: self.generation.fetch_add(1, Ordering::Relaxed) + 1,
            opaque: opaque.clone(),
        });
        self.abandon.store(false, Ordering::Release);
        (InflightMark(self), opaque)
    }

    /// `(generation, opaque id)` of the operation in flight when it is `operation`.
    pub(crate) fn target(&self, operation: OperationId) -> Option<(u64, String)> {
        self.lock()
            .as_ref()
            .filter(|slot| slot.operation == operation)
            .map(|slot| (slot.generation, slot.opaque.clone()))
    }

    pub(crate) fn is_current(&self, generation: u64) -> bool {
        self.lock()
            .as_ref()
            .is_some_and(|slot| slot.generation == generation)
    }

    /// Ends the blocked wait of operation `generation`, if it is still the one in flight (under
    /// the lock `begin` takes, so the flag can never reach the next operation).
    pub(crate) fn abandon(&self, generation: u64) {
        let slot = self.lock();
        if slot.as_ref().is_some_and(|slot| slot.generation == generation) {
            self.abandon.store(true, Ordering::Release);
        }
    }

    /// Whether the operation in flight was abandoned.
    pub(crate) fn abandoned(&self) -> bool {
        self.abandon.load(Ordering::Acquire)
    }
}

// ---------------------------------------------------------------------------------------
// The client.
// ---------------------------------------------------------------------------------------

/// The connection to one cluster: configuration and the pools.
pub(crate) struct Client {
    query_agent: Agent,
    meta_agent: Agent,
    cancel_agent: Agent,
    base: String,
    /// `Basic <base64>` or `ApiKey <key>`, only ever set over TLS.
    authorization: Option<String>,
    user: Option<String>,
    pub(crate) info: ServerInfo,
    /// Dot indices are listed without a filter that names them.
    pub(crate) system_indices: bool,
    /// Raised to end the blocked wait of the request in flight (see [`Guarded`]).
    abandon: Arc<AtomicBool>,
    /// Makes the opaque ids of this connection unique among the clients of a cluster.
    pub(crate) nonce: u64,
}

fn agent(
    tls: Option<&TlsConfig>,
    connect_timeout: Duration,
    global_timeout: Option<Duration>,
    abandon: Option<&Arc<AtomicBool>>,
    receive: Option<(Duration, Duration)>,
) -> Agent {
    let mut builder = Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_connect(Some(connect_timeout))
        .timeout_global(global_timeout)
        .max_idle_age(IDLE_AGE)
        .user_agent("tablex-elasticsearch-driver");
    if let Some((response, body)) = receive {
        builder = builder
            .timeout_recv_response(Some(response))
            .timeout_recv_body(Some(body));
    }
    if let Some(tls) = tls {
        builder = builder.tls_config(tls.clone());
    }
    let config = builder.build();
    match abandon {
        Some(abandon) => Agent::with_parts(
            config,
            DefaultConnector::new().chain(Guard(Arc::clone(abandon))),
            DefaultResolver::default(),
        ),
        None => Agent::new_with_config(config),
    }
}

/// How often a blocked wait for the reply looks at the abandon flag.
const GUARD_SLICE: Duration = Duration::from_millis(200);

/// Puts [`Guarded`] around every connection of the agent.
#[derive(Debug)]
struct Guard(Arc<AtomicBool>);

impl Connector<Box<dyn Transport>> for Guard {
    type Out = Guarded;

    fn connect(
        &self,
        _details: &ureq::unversioned::transport::ConnectionDetails,
        chained: Option<Box<dyn Transport>>,
    ) -> Result<Option<Guarded>, ureq::Error> {
        Ok(chained.map(|inner| Guarded {
            inner,
            abandon: Arc::clone(&self.0),
        }))
    }
}

/// A connection whose wait for the reply ends with an I/O error as soon as `abandon` is raised:
/// the thread that runs a request on a server that stopped answering (the laptop slept, the VPN
/// dropped) cannot be freed any other way, since the blocking read has no socket to shut down from
/// outside. Everything else is the wrapped transport's.
#[derive(Debug)]
struct Guarded {
    inner: Box<dyn Transport>,
    abandon: Arc<AtomicBool>,
}

impl Transport for Guarded {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.inner.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        self.inner.transmit_output(amount, timeout)
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        let started = Instant::now();
        loop {
            if self.abandon.load(Ordering::Acquire) {
                return Err(ureq::Error::Io(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "the server did not react to the cancel",
                )));
            }
            let remaining = (!timeout.after.is_not_happening())
                .then(|| (*timeout.after).saturating_sub(started.elapsed()));
            if remaining == Some(Duration::ZERO) {
                return Err(ureq::Error::Timeout(timeout.reason));
            }
            let slice = remaining.map_or(GUARD_SLICE, |remaining| remaining.min(GUARD_SLICE));
            match self.inner.await_input(NextTimeout {
                after: slice.into(),
                reason: timeout.reason,
            }) {
                Err(ureq::Error::Timeout(_)) => {}
                other => return other,
            }
        }
    }

    fn is_open(&mut self) -> bool {
        self.inner.is_open()
    }

    fn is_tls(&self) -> bool {
        self.inner.is_tls()
    }
}

/// Every certificate of a PEM bundle, or the single certificate of a DER file.
fn certificates(bytes: &[u8]) -> Result<Vec<Certificate<'static>>, String> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Ok(vec![Certificate::from_der(bytes).to_owned()]);
    };
    let mut certificates = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(BEGIN) {
        let block = &rest[start..];
        let end = block
            .find(END)
            .ok_or("a certificate block has no END line")?
            + END.len();
        certificates.push(
            Certificate::from_pem(&block.as_bytes()[..end]).map_err(|error| error.to_string())?,
        );
        rest = &block[end..];
    }
    if certificates.is_empty() {
        return Err("the file holds no certificate".into());
    }
    Ok(certificates)
}

fn tls_config(ca_cert: &Path) -> Result<TlsConfig, BackendError> {
    let bad = |reason: String| {
        BackendError::with_code(
            "connect.bad_request",
            format!("CA certificate {}: {reason}", ca_cert.display()),
        )
    };
    let bytes = std::fs::read(ca_cert).map_err(|error| bad(error.to_string()))?;
    let certificates = certificates(&bytes).map_err(bad)?;
    Ok(TlsConfig::builder()
        .root_certs(RootCerts::new_with_certs(&certificates))
        .build())
}

/// A request that got no usable reply. A reply that stopped coming (see [`QUERY_TIMEOUT`]) is an
/// interrupted request; anything else (DNS, connect, TLS, a reset) is an unreachable server.
fn transport_error(error: ureq::Error) -> HttpError {
    match error {
        ureq::Error::Timeout(ureq::Timeout::RecvResponse | ureq::Timeout::RecvBody) => {
            HttpError::Stream("the server stopped answering".into())
        }
        other => HttpError::Connect(other.to_string()),
    }
}

/// Reads at most `limit` bytes of `body`.
fn read_body(body: &mut ureq::Body, limit: u64) -> Result<String, HttpError> {
    let mut text = String::new();
    body.as_reader()
        .take(limit + 1)
        .read_to_string(&mut text)
        .map_err(|error| HttpError::Stream(error.to_string()))?;
    if text.len() as u64 > limit {
        return Err(HttpError::TooLarge);
    }
    Ok(text)
}

/// The error object of an error reply, in either server's shape: Elasticsearch
/// `{"error":{"root_cause":[..],"type":..,"reason":..},"status":..}`, OpenSearch's SQL plugin
/// `{"error":{"reason":..,"details":..,"type":..}}`, or a bare `{"error":"text"}`.
fn server_error(status: u16, body: &str) -> HttpError {
    let parsed: Option<Value> = serde_json::from_str(body).ok();
    let error = parsed.as_ref().and_then(|value| value.get("error"));
    let (kind, message) = match error {
        Some(Value::Object(error)) => {
            let text = |value: Option<&Value>| value.and_then(Value::as_str).map(str::to_owned);
            // The first root cause says what is wrong; the outer reason is often a generic
            // "all shards failed".
            let cause = error
                .get("root_cause")
                .and_then(Value::as_array)
                .and_then(|causes| causes.first());
            let kind = text(cause.and_then(|cause| cause.get("type"))).or_else(|| text(error.get("type")));
            let reason = text(cause.and_then(|cause| cause.get("reason")))
                .or_else(|| text(error.get("reason")))
                .unwrap_or_else(|| "the request failed".into());
            (kind, reason)
        }
        Some(Value::String(text)) => (None, text.clone()),
        _ => {
            let text: String = body.trim().chars().take(300).collect();
            (None, text)
        }
    };
    let message = match (status, message.is_empty()) {
        (401, _) => format!("the server refused the credentials (HTTP 401){}", suffix(&message)),
        (403, _) => format!("access refused (HTTP 403){}", suffix(&message)),
        (_, true) => format!("HTTP {status}"),
        (_, false) => message,
    };
    HttpError::Server {
        status,
        kind,
        message,
    }
}

fn suffix(text: &str) -> String {
    if text.is_empty() {
        String::new()
    } else {
        format!(": {text}")
    }
}

/// What a request carries besides its path.
#[derive(Clone, Copy, Default)]
pub(crate) struct Req<'a> {
    pub body: Option<&'a [u8]>,
    /// `application/x-ndjson` for `_msearch` and `_bulk`; JSON otherwise.
    pub ndjson: bool,
    pub opaque: Option<&'a str>,
}

impl Client {
    /// Builds the pools and asks the server who it is (`GET /`), so bad credentials or an
    /// unreachable host fail the connect.
    pub(crate) fn connect(config: &Config) -> Result<Self, BackendError> {
        let tls = match (config.secure, &config.ca_cert, config.tls_verify) {
            (false, ..) => None,
            (true, Some(path), _) => Some(tls_config(path)?),
            (true, None, false) => Some(TlsConfig::builder().disable_verification(true).build()),
            (true, None, true) => None,
        };
        let abandon = Arc::new(AtomicBool::new(false));
        let nonce = {
            use std::hash::{BuildHasher, Hasher};
            let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
            hasher.write_u128(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |elapsed| elapsed.as_nanos()),
            );
            hasher.finish() & 0xffff_ffff
        };
        let authorization = match (&config.user, &config.password, &config.api_key) {
            (_, _, Some(key)) => Some(format!("ApiKey {key}")),
            (Some(user), password, None) => Some(format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD
                    .encode(format!("{user}:{}", password.as_deref().unwrap_or_default()))
            )),
            _ => None,
        };
        let mut client = Self {
            query_agent: agent(
                tls.as_ref(),
                CONNECT_TIMEOUT,
                None,
                Some(&abandon),
                Some((QUERY_TIMEOUT, QUERY_RECV_BODY)),
            ),
            meta_agent: agent(tls.as_ref(), CONNECT_TIMEOUT, Some(META_TIMEOUT), None, None),
            cancel_agent: agent(tls.as_ref(), CANCEL_TIMEOUT, Some(CANCEL_TIMEOUT), None, None),
            base: config.base_url(),
            authorization,
            user: config.user.clone(),
            info: ServerInfo {
                flavor: Flavor::Elasticsearch,
                version: String::new(),
                cluster_name: String::new(),
                sql_row_caps: Vec::new(),
            },
            system_indices: config.system_indices,
            abandon,
            nonce,
        };
        let described = client
            .json(Plane::Meta, "GET", "/", Req::default())
            .and_then(|reply| ServerInfo::parse(&reply));
        client.info = described.map_err(|error| {
            let message = match &error {
                HttpError::Server {
                    status: 401 | 403, ..
                } => match &client.user {
                    Some(user) => format!("authentication failed for user `{user}`"),
                    None => "the server refused the credentials".to_owned(),
                },
                other => format!("{other} ({})", client.base),
            };
            BackendError::with_code("connect.failed", message)
        })?;
        Ok(client)
    }

    /// The flag [`Inflight`] raises to end the request in flight.
    pub(crate) fn abandon_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.abandon)
    }

    fn agent(&self, plane: Plane) -> &Agent {
        match plane {
            Plane::Query => &self.query_agent,
            Plane::Meta => &self.meta_agent,
        }
    }

    /// One request; the reply body of a success. `path` is the encoded path and query, starting
    /// with `/`.
    pub(crate) fn call(
        &self,
        plane: Plane,
        method: &str,
        path: &str,
        send: Req<'_>,
    ) -> Result<String, HttpError> {
        let agent = self.agent(plane);
        let mut tries = 0;
        loop {
            let mut request = ureq::http::Request::builder()
                .method(method)
                .uri(format!("{}{path}", self.base))
                .header("Accept", "application/json");
            if send.body.is_some() {
                request = request.header(
                    "Content-Type",
                    if send.ndjson {
                        "application/x-ndjson"
                    } else {
                        "application/json"
                    },
                );
            }
            if let Some(authorization) = &self.authorization {
                request = request.header("Authorization", authorization);
            }
            if let Some(opaque) = send.opaque {
                request = request.header("X-Opaque-Id", opaque);
            }
            let result = match send.body {
                Some(body) => agent.run(
                    request
                        .body(body)
                        .map_err(|error| HttpError::Protocol(error.to_string()))?,
                ),
                None => agent.run(
                    request
                        .body(())
                        .map_err(|error| HttpError::Protocol(error.to_string()))?,
                ),
            };
            let mut response = result.map_err(transport_error)?;
            let status = response.status().as_u16();
            let retry = plane == Plane::Meta
                && matches!(method, "GET" | "HEAD")
                && TRANSIENT.contains(&status)
                && tries < RETRIES;
            if retry {
                tries += 1;
                std::thread::sleep(Duration::from_millis(50 * 2_u64.pow(tries)));
                continue;
            }
            // A redirect is never followed (it would take the credentials to another origin).
            if (300..400).contains(&status) {
                let location = response
                    .headers()
                    .get("location")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or("another address");
                return Err(HttpError::Server {
                    status,
                    kind: None,
                    message: format!(
                        "the server redirected the request (HTTP {status}) to {location}; redirects are not followed, connect to that address instead"
                    ),
                });
            }
            let failed = status >= 400;
            let limit = if failed { MAX_ERROR_BYTES } else { MAX_REPLY_BYTES };
            let body = read_body(response.body_mut(), limit);
            if failed {
                // A body that broke or was too long still has the status to say.
                return Err(server_error(status, body.as_deref().unwrap_or_default()));
            }
            return body;
        }
    }

    /// A request whose reply is one JSON document (an empty reply is `null`).
    pub(crate) fn json(
        &self,
        plane: Plane,
        method: &str,
        path: &str,
        send: Req<'_>,
    ) -> Result<Value, HttpError> {
        let text = self.call(plane, method, path, send)?;
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text)
            .map_err(|error| HttpError::Protocol(format!("the reply is not JSON: {error}")))
    }

    /// A catalog call with a JSON body.
    pub(crate) fn meta(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, HttpError> {
        let bytes = body.map(Value::to_string);
        self.json(
            Plane::Meta,
            method,
            path,
            Req {
                body: bytes.as_deref().map(str::as_bytes),
                ..Req::default()
            },
        )
    }

    /// Cancels the tasks that carry `opaque` (a best effort): the search tasks of the request run
    /// on the nodes, and a cancelled one ends the request with `task_cancelled_exception`.
    pub(crate) fn cancel_tasks(&self, opaque: &str) -> Result<usize, HttpError> {
        let tasks = self.cancel_json("GET", "/_tasks?actions=indices:data/*&detailed=true")?;
        let ids = task_ids(&tasks, opaque);
        for id in &ids {
            // A task that finished on its own is as good as cancelled.
            let _ = self.cancel_json("POST", &format!("/_tasks/{id}/_cancel"));
        }
        Ok(ids.len())
    }

    fn cancel_json(&self, method: &str, path: &str) -> Result<Value, HttpError> {
        let mut request = ureq::http::Request::builder()
            .method(method)
            .uri(format!("{}{path}", self.base))
            .header("Accept", "application/json");
        if let Some(authorization) = &self.authorization {
            request = request.header("Authorization", authorization);
        }
        let mut response = self
            .cancel_agent
            .run(
                request
                    .body(())
                    .map_err(|error| HttpError::Protocol(error.to_string()))?,
            )
            .map_err(|error| HttpError::Connect(error.to_string()))?;
        let status = response.status().as_u16();
        let body = read_body(response.body_mut(), MAX_ERROR_BYTES.max(8 * 1024 * 1024))?;
        if status >= 400 {
            return Err(server_error(status, &body));
        }
        serde_json::from_str(&body).map_err(|error| HttpError::Protocol(error.to_string()))
    }
}

/// `node:id` of every task in a `GET _tasks?detailed` reply that carries `opaque`.
pub(crate) fn task_ids(tasks: &Value, opaque: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let Some(nodes) = tasks.get("nodes").and_then(Value::as_object) else {
        return ids;
    };
    for node in nodes.values() {
        let Some(list) = node.get("tasks").and_then(Value::as_object) else {
            continue;
        };
        for (id, task) in list {
            let carried = task
                .get("headers")
                .and_then(|headers| headers.get("X-Opaque-Id"))
                .and_then(Value::as_str);
            if carried == Some(opaque) {
                ids.push(id.clone());
            }
        }
    }
    ids
}

#[cfg(test)]
pub(crate) fn test_client() -> Client {
    let abandon = Arc::new(AtomicBool::new(false));
    Client {
        query_agent: agent(None, CONNECT_TIMEOUT, None, Some(&abandon), None),
        meta_agent: agent(None, CONNECT_TIMEOUT, Some(META_TIMEOUT), None, None),
        cancel_agent: agent(None, CANCEL_TIMEOUT, Some(CANCEL_TIMEOUT), None, None),
        base: String::new(),
        authorization: None,
        user: None,
        info: ServerInfo {
            flavor: Flavor::Elasticsearch,
            version: "8.19.0".into(),
            cluster_name: "test".into(),
            sql_row_caps: Vec::new(),
        },
        system_indices: false,
        abandon,
        nonce: 0,
    }
}

/// A client for the server at `base` (see [`serve`]).
#[cfg(test)]
pub(crate) fn test_client_at(base: &str) -> Client {
    let mut client = test_client();
    client.base = base.to_owned();
    client
}

/// A one-request-at-a-time server that answers each request with the next canned reply:
/// `"<status>:<body>"` (or just a body, status 200). Returns the base URL and the requests
/// received (head, blank line, body).
#[cfg(test)]
pub(crate) fn serve(replies: Vec<&str>) -> (String, std::thread::JoinHandle<Vec<String>>) {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    let replies: Vec<String> = replies.into_iter().map(str::to_owned).collect();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let handle = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for reply in replies {
            // A request that never comes ends the server after a while instead of hanging the test.
            let started = Instant::now();
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error)
                        if error.kind() == io::ErrorKind::WouldBlock
                            && started.elapsed() < Duration::from_secs(2) =>
                    {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return requests,
                }
            };
            stream.set_nonblocking(false).unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut head = String::new();
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                head.push_str(&line);
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            requests.push(format!("{head}\n{}", String::from_utf8_lossy(&body)));
            let (status, body) = match reply.split_once(':') {
                Some((status, body)) if status.parse::<u16>().is_ok() => (status.to_owned(), body.to_owned()),
                _ => ("200".to_owned(), reply.clone()),
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
        requests
    });
    (base, handle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_flavor_is_read_from_the_distribution() {
        let es = ServerInfo::parse(&json!({"cluster_name":"c","version":{"number":"8.19.26","build_flavor":"default"}})).unwrap();
        assert_eq!((es.flavor, es.version.as_str(), es.cluster_name.as_str()), (Flavor::Elasticsearch, "8.19.26", "c"));
        let os = ServerInfo::parse(&json!({"version":{"number":"2.19.9","distribution":"opensearch"}})).unwrap();
        assert_eq!(os.flavor, Flavor::OpenSearch);
        assert_eq!(os.cluster_name, "cluster");
        assert!(matches!(ServerInfo::parse(&json!({"hello":"world"})), Err(HttpError::Protocol(_))));
    }

    #[test]
    fn errors_of_both_servers_name_the_failure() {
        let es = server_error(
            400,
            r#"{"error":{"root_cause":[{"type":"verification_exception","reason":"Unknown index [nope]"}],"type":"verification_exception","reason":"Found 1 problem"},"status":400}"#,
        );
        assert_eq!(es.to_string(), "Unknown index [nope] (verification_exception)");
        let os = server_error(404, r#"{"error":{"reason":"Error occurred in OpenSearch engine: no such index [nope]","type":"IndexNotFoundException"},"status":404}"#);
        assert!(os.to_string().contains("no such index [nope]") && os.is_not_found());
        assert_eq!(server_error(405, r#"{"error":"Incorrect HTTP method"}"#).to_string(), "Incorrect HTTP method");
        assert!(server_error(401, "").to_string().contains("refused the credentials"));
        assert_eq!(server_error(500, "").to_string(), "HTTP 500");
    }

    #[test]
    fn a_stopped_request_is_cancelled_when_asked_and_interrupted_when_not() {
        let stopped = || server_error(400, r#"{"error":{"type":"task_cancelled_exception","reason":"cancelled"}}"#);
        let asked = stopped().into_backend(Area::Query, true);
        assert_eq!(asked.code.as_deref(), Some("query.cancelled"));
        let unasked = stopped().into_backend(Area::Query, false);
        assert_eq!(unasked.code.as_deref(), Some("query.interrupted"));
        assert!(unasked.retryable);
        let broken = HttpError::Stream("reset".into()).into_backend(Area::Mutation, false);
        assert_eq!(broken.code.as_deref(), Some("mutation.interrupted"));
        let busy = server_error(429, r#"{"error":{"type":"es_rejected_execution_exception","reason":"queue full"}}"#)
            .into_backend(Area::Navigator, false);
        assert_eq!(busy.code.as_deref(), Some("navigator.failed"));
        assert!(busy.retryable);
        assert_eq!(HttpError::TooLarge.into_backend(Area::Query, false).code.as_deref(), Some("query.reply_too_large"));
    }

    #[test]
    fn tasks_are_found_by_their_opaque_id() {
        let tasks = json!({"nodes":{"n1":{"tasks":{
            "n1:5":{"headers":{"X-Opaque-Id":"tablex-1-7"}},
            "n1:6":{"headers":{"X-Opaque-Id":"tablex-1-8"}},
            "n1:7":{}
        }}}});
        assert_eq!(task_ids(&tasks, "tablex-1-7"), ["n1:5"]);
        assert!(task_ids(&tasks, "other").is_empty());
        assert!(task_ids(&json!({}), "x").is_empty());
    }

    #[test]
    fn the_inflight_slot_belongs_to_one_operation_at_a_time() {
        let inflight = Inflight::default();
        assert!(inflight.target(OperationId(1)).is_none());
        let (mark, opaque) = inflight.begin(OperationId(1), 0xab);
        assert_eq!(opaque, "tablex-ab-1");
        let (generation, found) = inflight.target(OperationId(1)).unwrap();
        assert_eq!(found, opaque);
        assert!(inflight.target(OperationId(2)).is_none());
        inflight.abandon(generation);
        assert!(inflight.abandoned());
        drop(mark);
        assert!(inflight.target(OperationId(1)).is_none());
        // The next operation does not inherit the flag of the last.
        let (_mark, _) = inflight.begin(OperationId(2), 0xab);
        assert!(!inflight.abandoned());
        inflight.abandon(generation);
        assert!(!inflight.abandoned(), "a late abandon of the old operation is ignored");
    }

    #[test]
    fn a_catalog_get_is_asked_again_when_a_node_is_busy() {
        let (base, server) = serve(vec!["503:{}", r#"{"ok":true}"#]);
        let client = test_client_at(&base);
        let reply = client.json(Plane::Meta, "GET", "/x", Req::default()).unwrap();
        assert_eq!(reply, json!({"ok": true}));
        assert_eq!(server.join().unwrap().len(), 2);
    }

    #[test]
    fn a_post_is_never_sent_again_and_carries_its_headers() {
        let (base, server) = serve(vec!["503:{}"]);
        let mut client = test_client_at(&base);
        client.authorization = Some("ApiKey k".into());
        let error = client
            .json(
                Plane::Query,
                "POST",
                "/_sql?format=json",
                Req { body: Some(b"{\"query\":\"x\"}"), opaque: Some("tablex-1-1"), ..Req::default() },
            )
            .unwrap_err();
        assert_eq!(error.status(), Some(503));
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 1);
        let head = requests[0].to_lowercase();
        assert!(head.starts_with("post /_sql?format=json"), "{head}");
        assert!(head.contains("authorization: apikey k") && head.contains("x-opaque-id: tablex-1-1"), "{head}");
        assert!(head.contains("content-type: application/json") && requests[0].ends_with("{\"query\":\"x\"}"), "{head}");
    }

    #[test]
    fn a_redirect_is_an_error_and_is_never_followed() {
        let (base, server) = serve(vec!["301:"]);
        let client = test_client_at(&base);
        let error = client.json(Plane::Meta, "GET", "/x", Req::default()).unwrap_err();
        assert_eq!(error.status(), Some(301));
        assert!(error.to_string().contains("not followed"), "{error}");
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn a_get_may_carry_a_body() {
        let (base, server) = serve(vec![r#"{"hits":{}}"#]);
        let client = test_client_at(&base);
        client
            .json(Plane::Query, "GET", "/i/_search", Req { body: Some(b"{}"), ..Req::default() })
            .unwrap();
        let requests = server.join().unwrap();
        assert!(requests[0].starts_with("GET /i/_search") && requests[0].ends_with("{}"), "{}", requests[0]);
    }

    #[test]
    fn a_cancel_lists_the_tasks_and_cancels_the_ones_with_the_id() {
        let (base, server) = serve(vec![
            r#"{"nodes":{"n1":{"tasks":{"n1:5":{"headers":{"X-Opaque-Id":"tablex-1-7"}},"n1:6":{"headers":{"X-Opaque-Id":"x"}}}}}}"#,
            r#"{"node_failures":[]}"#,
        ]);
        let client = test_client_at(&base);
        assert_eq!(client.cancel_tasks("tablex-1-7").unwrap(), 1);
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].starts_with("GET /_tasks?actions="), "{}", requests[0]);
        assert!(requests[1].starts_with("POST /_tasks/n1:5/_cancel"), "{}", requests[1]);
    }

    #[test]
    fn a_ca_certificate_that_cannot_be_read_fails_the_connect_with_its_path() {
        let config = Config::parse("elasticsearch://h?secure=true&ca_cert=/nonexistent/ca.pem").unwrap();
        let error = Client::connect(&config).err().expect("fails");
        assert_eq!(error.code.as_deref(), Some("connect.bad_request"));
        assert!(error.message.contains("/nonexistent/ca.pem"), "{}", error.message);
    }

    #[test]
    fn a_server_that_is_not_elasticsearch_fails_the_connect() {
        let (base, server) = serve(vec![r#"{"hello":"world"}"#]);
        let config = Config::parse(&format!("elasticsearch://{}", base.trim_start_matches("http://"))).unwrap();
        let error = Client::connect(&config).err().expect("fails");
        assert_eq!(error.code.as_deref(), Some("connect.failed"));
        assert!(error.message.contains("no version"), "{}", error.message);
        server.join().unwrap();
    }

    #[test]
    fn a_connect_that_is_refused_names_the_user_and_never_the_secret() {
        let (base, server) = serve(vec![r#"401:{"error":"nope"}"#]);
        let mut config = Config::parse(&format!("elasticsearch://{}", base.trim_start_matches("http://"))).unwrap();
        config.user = Some("alice".into());
        config.password = Some("hunter2".into());
        let error = Client::connect(&config).err().expect("fails");
        assert!(error.message.contains("alice") && !error.message.contains("hunter2"), "{}", error.message);
        let requests = server.join().unwrap();
        // Basic alice:hunter2
        assert!(requests[0].to_lowercase().contains("authorization: basic ywxpy2u6ahvudgvymg=="), "{}", requests[0]);
    }

    #[test]
    fn a_server_that_stops_answering_ends_the_request_with_an_interruption() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let silent = std::thread::spawn(move || {
            let (_stream, _) = listener.accept().unwrap();
            std::thread::sleep(Duration::from_secs(3));
        });
        let mut client = test_client_at(&base);
        // A client whose reply wait ends after 300 ms.
        let abandon = Arc::new(AtomicBool::new(false));
        client.query_agent = agent(None, CONNECT_TIMEOUT, None, Some(&abandon), Some((Duration::from_millis(300), Duration::from_secs(1))));
        let error = client.json(Plane::Query, "GET", "/slow", Req::default()).unwrap_err();
        assert!(matches!(error, HttpError::Stream(_)), "{error}");
        silent.join().unwrap();
    }

    #[test]
    fn an_abandoned_request_does_not_wait_for_a_silent_server() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let silent = std::thread::spawn(move || {
            let (_stream, _) = listener.accept().unwrap();
            std::thread::sleep(Duration::from_secs(4));
        });
        let client = test_client_at(&base);
        let inflight = Inflight::with_abandon_flag(client.abandon_flag());
        let (mark, _) = inflight.begin(OperationId(1), 0);
        let (generation, _) = inflight.target(OperationId(1)).unwrap();
        let waiter = std::thread::spawn({
            let started = Instant::now();
            move || {
                let result = client.json(Plane::Query, "GET", "/slow", Req::default());
                (result.is_err(), started.elapsed())
            }
        });
        std::thread::sleep(Duration::from_millis(300));
        inflight.abandon(generation);
        let (failed, waited) = waiter.join().unwrap();
        assert!(failed && waited < Duration::from_secs(3), "{waited:?}");
        drop(mark);
        silent.join().unwrap();
    }
}
