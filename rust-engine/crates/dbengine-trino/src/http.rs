//! Trino's client REST protocol over a small synchronous client (`ureq` with rustls):
//! requests, error mapping, session headers, the reply-size cap and the cancel. No SQL
//! decisions are made here.
//!
//! * A statement is `POST /v1/statement` with the SQL as the body; the reply names
//!   `nextUri`, which is fetched (`GET`) until a reply has none. `columns` and `data` arrive
//!   spread over the replies, `error` ends the statement, `updateType` / `updateCount` say what
//!   a write did. See [`Cursor`].
//! * The session lives in the *client*: every statement carries its catalog, schema, session
//!   properties, prepared statements and transaction in headers, and the replies say what the
//!   statement changed (`X-Trino-Set-Catalog`, `-Set-Session`, `-Added-Prepare`,
//!   `-Started-Transaction-Id` ...). [`SessionState`] folds those in, so `USE`, `SET SESSION`,
//!   `PREPARE` and `START TRANSACTION` work across the statements of a script and of later
//!   queries on the connection.
//! * Credentials travel only as HTTP Basic over TLS (see `config`), never in the URL.
//! * Two pools: user statements, which may run for hours and have no overall timeout, and
//!   catalog calls and the cancel, which are bounded, so neither waits behind a user statement.

use crate::config::Config;
use base64::Engine as _;
use engine_driver_kit::api::OperationId;
use engine_driver_kit::BackendError;
use percent_encoding::{percent_decode_str, utf8_percent_encode, NON_ALPHANUMERIC};
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::Value;
use std::cell::RefCell;
use std::fmt;
use std::io::{self, Read};
use std::ops::Range;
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
pub(crate) const MAX_PAGE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_ERROR_BYTES: u64 = 64 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// One request of a catalog call, and the whole call.
const META_TIMEOUT: Duration = Duration::from_secs(60);
const META_DEADLINE: Duration = Duration::from_secs(120);
/// The cancel (`DELETE`), connect and overall: it must not wait the catalog's timeouts on a
/// black-holed network.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(5);
/// The most the user pool waits for the headers of one reply, and for the body of one. The
/// server answers every `nextUri` within about a second (it long-polls), so a reply that takes
/// minutes is a dead peer (the laptop slept, the VPN dropped, a proxy lost the connection): the
/// request then ends as an interrupted statement instead of holding the connection until the user
/// cancels. A long statement is not affected, it is many short requests. The headers' wait is
/// short because nothing legitimate keeps them back; the body's is the total for one page, which
/// is at most [`MAX_PAGE_BYTES`] (512 MiB in 30 minutes is about 0.3 MB/s).
const QUERY_RECV_RESPONSE: Duration = Duration::from_secs(5 * 60);
const QUERY_RECV_BODY: Duration = Duration::from_secs(30 * 60);
/// Below the server's keep-alive, so a pooled connection is never one the server already closed.
const IDLE_AGE: Duration = Duration::from_secs(20);
/// A reply `GET` the proxy or a busy coordinator answered with one of these is asked again.
const TRANSIENT: [u16; 3] = [502, 503, 504];
const RETRIES: u32 = 5;

/// The error names the driver reacts to.
pub(crate) mod name {
    pub const USER_CANCELED: &str = "USER_CANCELED";
    pub const ADMINISTRATIVELY_KILLED: &str = "ADMINISTRATIVELY_KILLED";
    pub const ADMINISTRATIVELY_PREEMPTED: &str = "ADMINISTRATIVELY_PREEMPTED";
    pub const NOT_SUPPORTED: &str = "NOT_SUPPORTED";
    pub const TRANSACTION_NOT_FOUND: &str = "TRANSACTION_NOT_FOUND";
    pub const SERVER_STARTING_UP: &str = "SERVER_STARTING_UP";
    pub const NOT_FOUND: [&str; 4] = [
        "TABLE_NOT_FOUND",
        "SCHEMA_NOT_FOUND",
        "CATALOG_NOT_FOUND",
        "VIEW_NOT_FOUND",
    ];
}

/// Which connection pool a request uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Plane {
    /// User statements: no overall timeout.
    Query,
    /// Catalog calls: bounded.
    Meta,
}

/// The error object of a reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QueryError {
    pub message: String,
    /// `errorName`: `SYNTAX_ERROR`, `TABLE_NOT_FOUND`, `USER_CANCELED` ...
    pub name: Option<String>,
    /// `errorType`: `USER_ERROR`, `INTERNAL_ERROR`, `INSUFFICIENT_RESOURCES`, `EXTERNAL`.
    pub kind: Option<String>,
}

#[derive(Debug)]
pub(crate) enum HttpError {
    /// The statement failed on the server.
    Query(QueryError),
    /// The server answered with an HTTP error that carries no query error. `accepted`: the
    /// statement had been accepted (a `nextUri` came back) before this reply, so the server may
    /// have run it whatever this reply says.
    Http {
        status: u16,
        message: String,
        accepted: bool,
    },
    /// The query is gone (`404` on its `nextUri`): the server dropped it.
    Gone,
    /// The server could not be reached (DNS, connect, TLS, timeout).
    Connect(String),
    /// The reply broke while it was being read.
    Stream(String),
    /// A reply exceeded [`MAX_PAGE_BYTES`].
    TooLarge,
    /// The reply is not what the driver expects.
    Protocol(String),
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Query(error) => match &error.name {
                Some(name) => write!(f, "{} ({name})", error.message),
                None => f.write_str(&error.message),
            },
            Self::Http { message, .. } => f.write_str(message),
            Self::Gone => f.write_str("the server no longer knows this query"),
            Self::Connect(reason) => write!(f, "cannot reach Trino: {reason}"),
            Self::Stream(reason) => write!(f, "the Trino reply was interrupted: {reason}"),
            Self::TooLarge => write!(
                f,
                "a reply is larger than {} MiB; narrow the query or lower the page size",
                MAX_PAGE_BYTES / (1024 * 1024)
            ),
            Self::Protocol(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for HttpError {}

impl HttpError {
    /// What a statement fails with when the host asked to cancel it and the driver gave up
    /// waiting (the server's own `USER_CANCELED`).
    pub(crate) fn cancelled() -> Self {
        Self::Query(QueryError {
            message: "operation cancelled".into(),
            name: Some(name::USER_CANCELED.into()),
            kind: None,
        })
    }

    pub(crate) fn error_name(&self) -> Option<&str> {
        match self {
            Self::Query(error) => error.name.as_deref(),
            _ => None,
        }
    }

    /// The server (or a connector) refuses the statement as a kind of statement it does not
    /// run (`This connector does not support updates`).
    pub(crate) fn is_not_supported(&self) -> bool {
        self.error_name() == Some(name::NOT_SUPPORTED)
    }

    /// The server does not know the catalog, schema or table.
    pub(crate) fn is_not_found(&self) -> bool {
        self.error_name()
            .is_some_and(|name| name::NOT_FOUND.contains(&name))
    }

    /// After a write failed this way, the server may or may not have applied it: the
    /// connection broke, or the wait was cut short after the statement was accepted, or the
    /// reply that followed the acceptance could not be used (an HTTP error on a `nextUri`, a
    /// reply that is not a statement result). A server's own refusal of the statement (syntax,
    /// type, value, permission) is the opposite: nothing was applied.
    pub(crate) fn outcome_unknown(&self) -> bool {
        match self {
            Self::Connect(_) | Self::Stream(_) | Self::TooLarge | Self::Gone => true,
            // Only a 2xx reply is read as a statement result, so the server had the statement.
            Self::Protocol(_) => true,
            Self::Query(error) => matches!(
                error.name.as_deref(),
                Some(
                    name::USER_CANCELED
                        | name::ADMINISTRATIVELY_KILLED
                        | name::ADMINISTRATIVELY_PREEMPTED
                )
            ) || error.kind.as_deref() == Some("INTERNAL_ERROR"),
            Self::Http {
                status, accepted, ..
            } => *accepted || TRANSIENT.contains(status),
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

    fn cancelled(self) -> Option<&'static str> {
        match self {
            Self::Query => Some("query.cancelled"),
            Self::Mutation => Some("mutation.cancelled"),
            _ => None,
        }
    }

    fn interrupted(self) -> Option<&'static str> {
        match self {
            Self::Query => Some("query.interrupted"),
            Self::Mutation => Some("mutation.interrupted"),
            _ => None,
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
    /// operation, so an interrupted statement is `<area>.cancelled`; an interruption nobody
    /// asked for (another user killed the query, the connection broke mid-reply) is retryable
    /// `<area>.interrupted`.
    pub(crate) fn into_backend(self, area: Area, cancel_requested: bool) -> BackendError {
        let interrupted = match &self {
            Self::Query(error) => matches!(
                error.name.as_deref(),
                Some(
                    name::USER_CANCELED
                        | name::ADMINISTRATIVELY_KILLED
                        | name::ADMINISTRATIVELY_PREEMPTED
                )
            ),
            Self::Stream(_) | Self::Gone => true,
            _ => false,
        };
        if interrupted {
            if let (Some(cancelled), Some(interrupted_code)) =
                (area.cancelled(), area.interrupted())
            {
                return if cancel_requested {
                    BackendError::with_code(cancelled, self.to_string())
                } else {
                    BackendError::with_code(interrupted_code, self.to_string()).retryable()
                };
            }
        }
        let retryable = match &self {
            Self::Connect(_) => true,
            Self::Http { status, .. } => TRANSIENT.contains(status),
            Self::Query(error) => error.name.as_deref() == Some(name::SERVER_STARTING_UP),
            _ => false,
        };
        let error = match self {
            Self::TooLarge if area == Area::Query => {
                BackendError::with_code("query.reply_too_large", Self::TooLarge.to_string())
            }
            error if area == Area::Mutation && error.is_not_supported() => {
                BackendError::with_code("mutation.unsupported", error.to_string())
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
// The session.
// ---------------------------------------------------------------------------------------

/// What a statement carries in its headers, and what the replies change.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SessionState {
    pub catalog: Option<String>,
    pub schema: Option<String>,
    /// Session properties, in the order they were set.
    pub properties: Vec<(String, String)>,
    /// `PREPARE name FROM ...`: name and statement text.
    pub prepared: Vec<(String, String)>,
    /// The id of the transaction a `START TRANSACTION` opened.
    pub transaction: Option<String>,
    /// `SET PATH`: the server's text, sent back as it came.
    pub path: Option<String>,
    /// `SET ROLE`: catalog and the server's (URL-encoded) role, sent back as they came.
    pub roles: Vec<(String, String)>,
}

/// Java's `URLDecoder`: `+` is a space, `%XX` a byte. The server encodes its header values so.
fn url_decode(value: &str) -> String {
    percent_decode_str(&value.replace('+', " "))
        .decode_utf8_lossy()
        .into_owned()
}

fn url_encode(value: &str) -> String {
    utf8_percent_encode(value, NON_ALPHANUMERIC).to_string()
}

fn put(list: &mut Vec<(String, String)>, name: String, value: String) {
    match list.iter_mut().find(|(existing, _)| *existing == name) {
        Some(entry) => entry.1 = value,
        None => list.push((name, value)),
    }
}

impl SessionState {
    /// A state that names only where a catalog call looks.
    pub(crate) fn at(catalog: Option<&str>, schema: Option<&str>) -> Self {
        Self {
            catalog: catalog.map(str::to_owned),
            schema: schema.map(str::to_owned),
            ..Self::default()
        }
    }

    /// Folds one response header in (`name` is lower case). Unknown headers do nothing.
    pub(crate) fn apply(&mut self, name: &str, value: &str) {
        match name {
            "x-trino-set-catalog" => self.catalog = Some(value.to_owned()),
            "x-trino-set-schema" => self.schema = Some(value.to_owned()),
            "x-trino-set-session" => {
                if let Some((property, value)) = value.split_once('=') {
                    put(&mut self.properties, property.trim().to_owned(), url_decode(value));
                }
            }
            "x-trino-clear-session" => {
                let property = url_decode(value);
                self.properties.retain(|(existing, _)| *existing != property);
            }
            "x-trino-added-prepare" => {
                if let Some((statement, sql)) = value.split_once('=') {
                    put(&mut self.prepared, url_decode(statement), url_decode(sql));
                }
            }
            "x-trino-deallocated-prepare" => {
                let statement = url_decode(value);
                self.prepared.retain(|(existing, _)| *existing != statement);
            }
            "x-trino-set-path" => self.path = Some(value.to_owned()),
            "x-trino-set-role" => {
                if let Some((catalog, role)) = value.split_once('=') {
                    put(&mut self.roles, catalog.to_owned(), role.to_owned());
                }
            }
            "x-trino-started-transaction-id" => self.transaction = Some(value.to_owned()),
            "x-trino-clear-transaction-id" => self.transaction = None,
            _ => {}
        }
    }

    /// The request headers that describe this session.
    fn headers(&self) -> Vec<(&'static str, String)> {
        let mut headers = Vec::new();
        if let Some(catalog) = &self.catalog {
            headers.push(("X-Trino-Catalog", catalog.clone()));
        }
        if let Some(schema) = &self.schema {
            headers.push(("X-Trino-Schema", schema.clone()));
        }
        for (property, value) in &self.properties {
            headers.push(("X-Trino-Session", format!("{property}={}", url_encode(value))));
        }
        for (statement, sql) in &self.prepared {
            headers.push((
                "X-Trino-Prepared-Statement",
                format!("{}={}", url_encode(statement), url_encode(sql)),
            ));
        }
        if let Some(path) = &self.path {
            headers.push(("X-Trino-Path", path.clone()));
        }
        for (catalog, role) in &self.roles {
            headers.push(("X-Trino-Role", format!("{catalog}={role}")));
        }
        headers.push((
            "X-Trino-Transaction-Id",
            self.transaction.clone().unwrap_or_else(|| "NONE".into()),
        ));
        headers
    }
}

// ---------------------------------------------------------------------------------------
// The statement in flight, for the cancel.
// ---------------------------------------------------------------------------------------

struct Slot {
    operation: OperationId,
    generation: u64,
    /// The latest `nextUri`: a `DELETE` on it cancels the query.
    uri: Option<String>,
}

/// The statement in flight and the flag that ends its blocked wait for the reply (see
/// [`Guarded`]).
#[derive(Default)]
pub(crate) struct Inflight {
    slot: Mutex<Option<Slot>>,
    generation: AtomicU64,
    abandon: Arc<AtomicBool>,
}

/// Marks a statement as the one in flight until dropped.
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

    /// Another statement is the one in flight now: the flag of the last one is not the next
    /// one's.
    pub(crate) fn begin(&self, operation: OperationId) -> InflightMark<'_> {
        let mut slot = self.lock();
        *slot = Some(Slot {
            operation,
            generation: self.generation.fetch_add(1, Ordering::Relaxed) + 1,
            uri: None,
        });
        self.abandon.store(false, Ordering::Release);
        InflightMark(self)
    }

    fn set_uri(&self, uri: Option<&str>) {
        if let Some(slot) = self.lock().as_mut() {
            slot.uri = uri.map(str::to_owned);
        }
    }

    /// `(generation, uri)` of the statement in flight when it belongs to `operation`.
    pub(crate) fn target(&self, operation: OperationId) -> Option<(u64, Option<String>)> {
        self.lock()
            .as_ref()
            .filter(|slot| slot.operation == operation)
            .map(|slot| (slot.generation, slot.uri.clone()))
    }

    pub(crate) fn is_current(&self, generation: u64) -> bool {
        self.lock()
            .as_ref()
            .is_some_and(|slot| slot.generation == generation)
    }

    /// Ends the blocked wait of statement `generation`, if it is still the one in flight (under
    /// the lock `begin` takes, so the flag can never reach the next statement).
    pub(crate) fn abandon(&self, generation: u64) {
        // The check and the store under one guard: `begin` cannot slip in between.
        let slot = self.lock();
        if slot.as_ref().is_some_and(|slot| slot.generation == generation) {
            self.abandon.store(true, Ordering::Release);
        }
    }

    /// Whether the statement in flight was abandoned.
    pub(crate) fn abandoned(&self) -> bool {
        self.abandon.load(Ordering::Acquire)
    }
}

// ---------------------------------------------------------------------------------------
// The client.
// ---------------------------------------------------------------------------------------

/// The connection to one Trino server: configuration and the pools.
pub(crate) struct Client {
    query_agent: Agent,
    meta_agent: Agent,
    cancel_agent: Agent,
    base: String,
    user: String,
    /// `Basic <base64>`, only ever set over TLS.
    authorization: Option<String>,
    time_zone: String,
    /// The session the URI describes: where a new connection starts.
    pub(crate) initial: SessionState,
    /// Raised to end the blocked wait of the statement in flight (see [`Guarded`]).
    abandon: Arc<AtomicBool>,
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
        .user_agent("tablex-trino-driver");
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
/// the thread that runs a statement on a server that stopped answering (the laptop slept, the
/// VPN dropped) cannot be freed any other way, since the blocking read has no socket to shut
/// down from outside. Everything else is the wrapped transport's.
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

/// A request that got no usable reply. A reply that stopped coming (see [`QUERY_RECV_RESPONSE`])
/// is an interrupted statement; anything else (DNS, connect, TLS, a reset) is an unreachable server.
fn transport_error(error: ureq::Error) -> HttpError {
    match error {
        ureq::Error::Timeout(ureq::Timeout::RecvResponse | ureq::Timeout::RecvBody) => {
            HttpError::Stream("the server stopped answering".into())
        }
        other => HttpError::Connect(other.to_string()),
    }
}

/// What the headers of one reply said.
struct Response {
    status: u16,
    /// The `x-trino-*` headers, names in lower case.
    trino: Vec<(String, String)>,
    body: ureq::Body,
}

impl Client {
    /// Builds the pools and checks the server answers (`SELECT 1`), so bad credentials or an
    /// unreachable host fail the connect.
    pub(crate) fn connect(config: &Config) -> Result<Self, BackendError> {
        let tls = match (&config.ca_cert, config.secure) {
            (Some(path), true) => Some(tls_config(path)?),
            _ => None,
        };
        let abandon = Arc::new(AtomicBool::new(false));
        let client = Self {
            query_agent: agent(
                tls.as_ref(),
                CONNECT_TIMEOUT,
                None,
                Some(&abandon),
                Some((QUERY_RECV_RESPONSE, QUERY_RECV_BODY)),
            ),
            meta_agent: agent(tls.as_ref(), CONNECT_TIMEOUT, Some(META_TIMEOUT), None, None),
            cancel_agent: agent(tls.as_ref(), CANCEL_TIMEOUT, Some(CANCEL_TIMEOUT), None, None),
            base: config.base_url(),
            user: config.user.clone(),
            authorization: config.password.as_ref().map(|password| {
                format!(
                    "Basic {}",
                    base64::engine::general_purpose::STANDARD
                        .encode(format!("{}:{password}", config.user))
                )
            }),
            time_zone: config.time_zone.clone(),
            initial: SessionState {
                catalog: config.catalog.clone(),
                schema: config.schema.clone(),
                properties: config.session.clone(),
                ..SessionState::default()
            },
            abandon,
        };
        client.rows("SELECT 1", None, None).map_err(|error| {
            let message = match &error {
                HttpError::Http {
                    status: 401 | 403, ..
                } => format!("authentication failed for user `{}`", client.user),
                other => format!("{other} ({})", client.base),
            };
            BackendError::with_code("connect.failed", message)
        })?;
        Ok(client)
    }

    /// The flag [`Inflight`] raises to end the statement in flight.
    pub(crate) fn abandon_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.abandon)
    }

    fn agent(&self, plane: Plane) -> &Agent {
        match plane {
            Plane::Query => &self.query_agent,
            Plane::Meta => &self.meta_agent,
        }
    }

    fn read(response: ureq::http::Response<ureq::Body>) -> Response {
        let status = response.status().as_u16();
        let trino = response
            .headers()
            .iter()
            .filter(|(name, _)| name.as_str().starts_with("x-trino-"))
            .filter_map(|(name, value)| {
                Some((name.as_str().to_owned(), value.to_str().ok()?.to_owned()))
            })
            .collect();
        Response {
            status,
            trino,
            body: response.into_body(),
        }
    }

    fn post(
        &self,
        plane: Plane,
        sql: &str,
        state: &SessionState,
    ) -> Result<Response, HttpError> {
        let mut request = self
            .agent(plane)
            .post(format!("{}/v1/statement", self.base))
            .header("X-Trino-User", &self.user)
            .header("X-Trino-Source", "tablex")
            .header("X-Trino-Time-Zone", &self.time_zone)
            // Without it the server reports every `timestamp(p)` as `timestamp(3)` and cuts the value.
            .header("X-Trino-Client-Capabilities", "PARAMETRIC_DATETIME")
            .header("Content-Type", "text/plain; charset=utf-8");
        if let Some(authorization) = &self.authorization {
            request = request.header("Authorization", authorization);
        }
        for (name, value) in state.headers() {
            request = request.header(name, value);
        }
        request.send(sql).map(Self::read).map_err(transport_error)
    }

    fn get(&self, plane: Plane, uri: &str) -> Result<Response, HttpError> {
        let mut tries = 0;
        loop {
            let mut request = self
                .agent(plane)
                .get(uri)
                .header("X-Trino-User", &self.user);
            if let Some(authorization) = &self.authorization {
                request = request.header("Authorization", authorization);
            }
            let response = request.call().map(Self::read).map_err(transport_error)?;
            if TRANSIENT.contains(&response.status) && tries < RETRIES {
                tries += 1;
                std::thread::sleep(Duration::from_millis(50 * 2_u64.pow(tries)));
                continue;
            }
            return Ok(response);
        }
    }

    /// Whether `uri`, a `nextUri` of the server, is on the origin the client connected to. The
    /// driver sends the credentials to every `nextUri`, so a uri anywhere else (behind a
    /// TLS-terminating proxy the server may name itself `http://`, with no password protection on
    /// the way) is never followed.
    fn check_origin(&self, uri: &str) -> Result<(), HttpError> {
        let origin = |text: &str| {
            let url = url::Url::parse(text).ok()?;
            Some((
                url.scheme().to_owned(),
                url.host_str()?.to_ascii_lowercase(),
                url.port_or_known_default()?,
            ))
        };
        match (origin(&self.base), origin(uri)) {
            (Some(ours), Some(theirs)) if ours == theirs => Ok(()),
            (_, theirs) => Err(HttpError::Protocol(format!(
                "the server named a continuation address on another origin ({}) than the one \
                 connected to ({}); it is not followed, so no credentials are sent there. Behind a \
                 TLS-terminating proxy or load balancer, set http-server.process-forwarded=true on \
                 the Trino coordinator",
                theirs.map_or("an unreadable address".to_owned(), |(scheme, host, port)| format!(
                    "{scheme}://{host}:{port}"
                )),
                self.base
            ))),
        }
    }

    /// The path (and query) of `uri` on the origin the client connected to: where the server we talk to answers for a `nextUri`
    /// that named another origin (a proxy's view of it). `None` for text that is no address.
    fn on_own_origin(&self, uri: &str) -> Option<String> {
        let url = url::Url::parse(uri).ok()?;
        let query = url.query().map_or(String::new(), |query| format!("?{query}"));
        Some(format!("{}{}{query}", self.base.trim_end_matches('/'), url.path()))
    }

    /// Cancels the query `uri` belongs to. A query the server no longer has is as good as
    /// cancelled.
    pub(crate) fn delete(&self, uri: &str) -> Result<(), HttpError> {
        let mut tries = 0;
        loop {
            let mut request = self.cancel_agent.delete(uri).header("X-Trino-User", &self.user);
            if let Some(authorization) = &self.authorization {
                request = request.header("Authorization", authorization);
            }
            let response = request
                .call()
                .map_err(|error| HttpError::Connect(error.to_string()))?;
            let status = response.status().as_u16();
            if TRANSIENT.contains(&status) && tries < 2 {
                tries += 1;
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            // 204 cancelled, 404 gone already; anything else is the server's own business.
            return Ok(());
        }
    }

    /// A catalog query: the rows as JSON values, run in `catalog` / `schema` outside the user's
    /// session and on the catalog pool.
    pub(crate) fn rows(
        &self,
        sql: &str,
        catalog: Option<&str>,
        schema: Option<&str>,
    ) -> Result<Vec<Vec<Value>>, HttpError> {
        let state = SessionState::at(catalog, schema);
        let mut cursor = Cursor::start(self, Plane::Meta, sql, &state, None, None)?;
        let mut rows = Vec::new();
        loop {
            if let Some(data) = cursor.data() {
                let page: Vec<Vec<Value>> = serde_json::from_str(data)
                    .map_err(|error| HttpError::Protocol(format!("unreadable catalog row: {error}")))?;
                rows.extend(page);
            }
            if !cursor.advance()? {
                return Ok(rows);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------
// One statement's replies.
// ---------------------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page<'a> {
    next_uri: Option<String>,
    columns: Option<Vec<WireColumn>>,
    #[serde(borrow)]
    data: Option<&'a RawValue>,
    error: Option<WireError>,
    update_type: Option<String>,
    update_count: Option<i64>,
}

#[derive(Deserialize, Debug, Clone, PartialEq, Eq)]
pub(crate) struct WireColumn {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireError {
    message: Option<String>,
    error_name: Option<String>,
    error_type: Option<String>,
}

impl From<WireError> for QueryError {
    fn from(error: WireError) -> Self {
        QueryError {
            message: error.message.unwrap_or_else(|| "the query failed".into()),
            name: error.error_name,
            kind: error.error_type,
        }
    }
}

/// What a write statement reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Update {
    /// `INSERT`, `CREATE TABLE`, `SET SESSION` ...
    pub kind: String,
    /// Rows changed, when the connector says.
    pub count: Option<u64>,
}

/// The replies of one statement, read one at a time. The `data` of the reply just read is
/// in [`Cursor::data`]; [`Cursor::advance`] fetches the next one.
pub(crate) struct Cursor<'a> {
    client: &'a Client,
    plane: Plane,
    /// Where the replies' headers are folded in (the user's session), if anywhere.
    session: Option<&'a RefCell<SessionState>>,
    inflight: Option<&'a Inflight>,
    next: Option<String>,
    buffer: String,
    data: Option<Range<usize>>,
    columns: Option<Vec<WireColumn>>,
    update: Option<Update>,
    deadline: Option<Instant>,
    /// A reply named a `nextUri`: the server has the statement, and may run it whatever
    /// later replies say.
    accepted: bool,
}

/// Reads at most [`MAX_PAGE_BYTES`] of `body` into `buffer`.
fn read_body(body: &mut ureq::Body, buffer: &mut String, limit: u64) -> Result<(), HttpError> {
    buffer.clear();
    body.as_reader()
        .take(limit + 1)
        .read_to_string(buffer)
        .map_err(|error| HttpError::Stream(error.to_string()))?;
    if buffer.len() as u64 > limit {
        return Err(HttpError::TooLarge);
    }
    Ok(())
}

impl<'a> Cursor<'a> {
    /// Sends `sql` and reads the first reply. `session` receives the headers of every reply;
    /// `inflight` learns each `nextUri` for the cancel.
    pub(crate) fn start(
        client: &'a Client,
        plane: Plane,
        sql: &str,
        state: &SessionState,
        session: Option<&'a RefCell<SessionState>>,
        inflight: Option<&'a Inflight>,
    ) -> Result<Self, HttpError> {
        let mut cursor = Self {
            client,
            plane,
            session,
            inflight,
            next: None,
            buffer: String::new(),
            data: None,
            columns: None,
            update: None,
            deadline: (plane == Plane::Meta).then(|| Instant::now() + META_DEADLINE),
            accepted: false,
        };
        let response = client.post(plane, sql, state)?;
        cursor.take(response)?;
        Ok(cursor)
    }

    /// The `data` (a JSON array of rows) of the reply just read.
    pub(crate) fn data(&self) -> Option<&str> {
        self.data.clone().map(|range| &self.buffer[range])
    }

    /// The columns, once a reply has named them.
    pub(crate) fn columns(&self) -> Option<&[WireColumn]> {
        self.columns.as_deref()
    }

    /// What the statement reported, once it has.
    pub(crate) fn update(&self) -> Option<&Update> {
        self.update.as_ref()
    }

    /// Whether another reply is to be fetched.
    #[cfg(test)]
    pub(crate) fn has_more(&self) -> bool {
        self.next.is_some()
    }

    /// Fetches the next reply; `false` when the last one has been read.
    pub(crate) fn advance(&mut self) -> Result<bool, HttpError> {
        let Some(uri) = self.next.clone() else {
            return Ok(false);
        };
        if self.deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            self.cancel();
            return Err(HttpError::Connect(format!(
                "no answer within {} s",
                META_DEADLINE.as_secs()
            )));
        }
        let started = Instant::now();
        let had_data = self.data.is_some();
        let response = match self.client.get(self.plane, &uri) {
            Ok(response) => response,
            Err(error) => {
                self.cancel();
                return Err(error);
            }
        };
        self.take(response)?;
        // A server that answers at once with nothing new is polled gently.
        if self.next.is_some()
            && self.data.is_none()
            && !had_data
            && started.elapsed() < Duration::from_millis(20)
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(true)
    }

    /// Stops the query on the server (a best effort): nothing more is wanted of it.
    pub(crate) fn cancel(&mut self) {
        if let Some(uri) = self.next.take() {
            let _ = self.client.delete(&uri);
            if let Some(inflight) = self.inflight {
                inflight.set_uri(None);
            }
        }
    }

    fn take(&mut self, mut response: Response) -> Result<(), HttpError> {
        if let Some(session) = self.session {
            let mut state = session.borrow_mut();
            for (name, value) in &response.trino {
                state.apply(name, value);
            }
        }
        self.data = None;
        let limit = if response.status >= 400 {
            MAX_ERROR_BYTES
        } else {
            MAX_PAGE_BYTES
        };
        let read = read_body(&mut response.body, &mut self.buffer, limit);
        if response.status >= 400 {
            if response.status == 404 {
                self.next = None;
                if let Some(inflight) = self.inflight {
                    inflight.set_uri(None);
                }
                return Err(HttpError::Gone);
            }
            // Nothing more is read of this query, but the server may still be running it: stop it
            // (a best effort) before the uri is forgotten.
            self.cancel();
            if let Some(inflight) = self.inflight {
                inflight.set_uri(None);
            }
            let mut error = http_error(response.status, &self.buffer, read.err());
            if let HttpError::Http { accepted, .. } = &mut error {
                *accepted = self.accepted;
            }
            return Err(error);
        }
        read?;
        let page: Page<'_> = serde_json::from_str(&self.buffer).map_err(|error| {
            HttpError::Protocol(format!("the reply is not a Trino statement result: {error}"))
        })?;
        let data = page.data.map(|raw| {
            let start = raw.get().as_ptr() as usize - self.buffer.as_ptr() as usize;
            start..start + raw.get().len()
        });
        let error = page.error;
        let next = page.next_uri;
        let columns = page.columns;
        let update_type = page.update_type;
        let update_count = page.update_count;
        self.accepted |= next.is_some();
        if let (Some(uri), None) = (&next, &error) {
            if let Err(refused) = self.client.check_origin(uri) {
                // The uri before this one is on our origin (it was checked): stop the query there. The first reply has none, so
                // the refused address's path is taken to our own origin: the server has the query, and nothing else would stop it.
                if self.next.is_none() {
                    self.next = self.client.on_own_origin(uri);
                }
                self.cancel();
                return Err(refused);
            }
        }
        self.next = next;
        if let Some(inflight) = self.inflight {
            inflight.set_uri(self.next.as_deref());
        }
        if let Some(error) = error {
            self.next = None;
            if let Some(inflight) = self.inflight {
                inflight.set_uri(None);
            }
            let error = QueryError::from(error);
            // The server dropped the transaction (it idled out): there is nothing to carry on in.
            if error.name.as_deref() == Some(name::TRANSACTION_NOT_FOUND) {
                if let Some(session) = self.session {
                    session.borrow_mut().transaction = None;
                }
            }
            return Err(HttpError::Query(error));
        }
        if response.trino.iter().any(|(name, _)| {
            matches!(
                name.as_str(),
                "x-trino-set-authorization-user" | "x-trino-reset-authorization-user"
            )
        }) {
            // The next statements would run as the wrong user.
            self.cancel();
            return Err(HttpError::Protocol(
                "the statement changed the session's authorization user (SET SESSION AUTHORIZATION), \
                 which this driver cannot follow"
                    .into(),
            ));
        }
        self.data = data;
        if self.columns.is_none() {
            self.columns = columns.filter(|columns| !columns.is_empty());
        }
        if let Some(kind) = update_type {
            self.update = Some(Update {
                kind,
                count: update_count.and_then(|count| u64::try_from(count).ok()),
            });
        }
        Ok(())
    }
}

impl Drop for Cursor<'_> {
    /// A statement left unfinished (an error, a page that is full) is stopped on the server.
    fn drop(&mut self) {
        self.cancel();
    }
}

/// The error of an HTTP reply that has no statement result in it.
fn http_error(status: u16, body: &str, read: Option<HttpError>) -> HttpError {
    // A failed reply may still be a statement result with an `error` in it.
    if let Ok(page) = serde_json::from_str::<Page<'_>>(body) {
        if let Some(error) = page.error {
            return HttpError::Query(error.into());
        }
    }
    let text: String = body.trim().chars().take(300).collect();
    let message = match (status, text.is_empty(), read) {
        (401, ..) => format!("the server refused the credentials (HTTP 401){}", suffix(&text)),
        (403, ..) => format!("access refused (HTTP 403){}", suffix(&text)),
        (_, false, _) => format!("HTTP {status}: {text}"),
        (_, true, Some(error)) => format!("HTTP {status}: {error}"),
        (_, true, None) => format!("HTTP {status}"),
    };
    HttpError::Http {
        status,
        message,
        accepted: false,
    }
}

fn suffix(text: &str) -> String {
    if text.is_empty() {
        String::new()
    } else {
        format!(": {text}")
    }
}

#[cfg(test)]
pub(crate) fn test_client() -> Client {
    let abandon = Arc::new(AtomicBool::new(false));
    Client {
        query_agent: agent(None, CONNECT_TIMEOUT, None, Some(&abandon), None),
        meta_agent: agent(None, CONNECT_TIMEOUT, Some(META_TIMEOUT), None, None),
        cancel_agent: agent(None, CANCEL_TIMEOUT, Some(CANCEL_TIMEOUT), None, None),
        base: String::new(),
        user: "tablex".into(),
        authorization: None,
        time_zone: "UTC".into(),
        initial: SessionState::default(),
        abandon,
    }
}

/// A client for the server at `base` (see [`serve`]).
#[cfg(test)]
pub(crate) fn test_client_at(base: &str) -> Client {
    let mut client = test_client();
    client.base = base.to_owned();
    client
}

/// A one-request-at-a-time server that answers each request with the next canned reply.
#[cfg(test)]
pub(crate) fn serve(replies: Vec<String>) -> (String, std::thread::JoinHandle<Vec<String>>) {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let own_base = base.clone();
    listener.set_nonblocking(true).unwrap();
    let handle = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for reply in replies {
            // The canned replies name the server they come from.
            let reply = reply.replace("BASE", &own_base);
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
            // `STATUS:503:` in front of a reply is the status it is sent with.
            // `HEADER:Name: value:` in front of a reply is one more header it is sent with.
            let (extra, reply) = match reply.strip_prefix("HEADER:").and_then(|rest| rest.split_once(":{")) {
                Some((header, rest)) => (format!("{header}\r\n"), format!("{{{rest}")),
                None => (String::new(), reply),
            };
            let (status, reply) = match reply.strip_prefix("STATUS:").and_then(|rest| rest.split_once(':')) {
                Some((status, rest)) => (status.to_owned(), rest.to_owned()),
                None => ("200".to_owned(), reply),
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status} Whatever\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\nX-Trino-Set-Schema: other\r\n{extra}\r\n{reply}",
                reply.len()
            );
        }
        requests
    });
    (base, handle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn apply(state: &mut SessionState, headers: &[(&str, &str)]) {
        for (name, value) in headers {
            state.apply(name, value);
        }
    }

    #[test]
    fn replies_change_the_session() {
        let mut state = SessionState::at(Some("hive"), Some("web"));
        apply(
            &mut state,
            &[
                ("x-trino-set-catalog", "memory"),
                ("x-trino-set-schema", "default"),
                ("x-trino-set-session", "query_max_run_time=5m"),
                ("x-trino-set-session", "spill_enabled=tr%75e"),
                ("x-trino-added-prepare", "stmt1=SELECT+*+FROM+t+WHERE+a+%3D+%3F"),
                ("x-trino-started-transaction-id", "tx-42"),
            ],
        );
        assert_eq!(state.catalog.as_deref(), Some("memory"));
        assert_eq!(state.schema.as_deref(), Some("default"));
        assert_eq!(
            state.properties,
            [
                ("query_max_run_time".to_owned(), "5m".to_owned()),
                ("spill_enabled".to_owned(), "true".to_owned())
            ]
        );
        assert_eq!(
            state.prepared,
            [("stmt1".to_owned(), "SELECT * FROM t WHERE a = ?".to_owned())]
        );
        assert_eq!(state.transaction.as_deref(), Some("tx-42"));
        // A property set again is replaced in place, not repeated.
        apply(&mut state, &[("x-trino-set-session", "query_max_run_time=1m")]);
        assert_eq!(state.properties[0].1, "1m");
        assert_eq!(state.properties.len(), 2);
        apply(
            &mut state,
            &[
                ("x-trino-clear-session", "spill_enabled"),
                ("x-trino-deallocated-prepare", "stmt1"),
                ("x-trino-clear-transaction-id", "true"),
                ("x-trino-something-else", "ignored"),
            ],
        );
        assert_eq!(state.properties.len(), 1);
        assert!(state.prepared.is_empty());
        assert_eq!(state.transaction, None);
    }

    #[test]
    fn a_path_and_roles_are_sent_back_as_the_server_wrote_them() {
        let mut state = SessionState::at(Some("hive"), None);
        apply(
            &mut state,
            &[
                ("x-trino-set-path", "hive.web, system.builtin"),
                ("x-trino-set-role", "hive=ROLE%7Badmin%7D"),
                ("x-trino-set-role", "tpch=ALL"),
            ],
        );
        // A role set again for the same catalog is replaced.
        apply(&mut state, &[("x-trino-set-role", "tpch=NONE")]);
        let headers = state.headers();
        let find = |name: &str| headers.iter().filter(|(n, _)| *n == name).map(|(_, v)| v.as_str()).collect::<Vec<_>>();
        assert_eq!(find("X-Trino-Path"), ["hive.web, system.builtin"]);
        assert_eq!(find("X-Trino-Role"), ["hive=ROLE%7Badmin%7D", "tpch=NONE"]);
        // Nothing set, nothing sent.
        let plain = SessionState::default().headers();
        assert!(plain.iter().all(|(name, _)| *name != "X-Trino-Path" && *name != "X-Trino-Role"));
    }

    #[test]
    fn the_session_is_sent_back_with_the_next_statement() {
        let mut state = SessionState::at(Some("hive"), Some("web"));
        state.properties.push(("query_max_run_time".into(), "5 m".into()));
        state.prepared.push(("s".into(), "SELECT 1 WHERE 'a' = 'b'".into()));
        let headers = state.headers();
        let find = |name: &str| headers.iter().filter(|(n, _)| *n == name).map(|(_, v)| v.as_str()).collect::<Vec<_>>();
        assert_eq!(find("X-Trino-Catalog"), ["hive"]);
        assert_eq!(find("X-Trino-Schema"), ["web"]);
        assert_eq!(find("X-Trino-Session"), ["query_max_run_time=5%20m"]);
        assert_eq!(find("X-Trino-Prepared-Statement"), ["s=SELECT%201%20WHERE%20%27a%27%20%3D%20%27b%27"]);
        assert_eq!(find("X-Trino-Transaction-Id"), ["NONE"]);
        state.transaction = Some("tx-1".into());
        assert!(state.headers().iter().any(|(n, v)| *n == "X-Trino-Transaction-Id" && v == "tx-1"));
        // What the server encodes (`+` for a space) and what we encode read back the same.
        assert_eq!(url_decode(&url_encode("a b+c/é")), "a b+c/é");
        assert_eq!(url_decode("a+b%2Bc"), "a b+c");
    }

    #[test]
    fn server_errors_name_the_failure_and_pick_the_wire_code() {
        let query = |name: &str, kind: &str| {
            HttpError::Query(QueryError {
                message: "line 1:8: boom".into(),
                name: Some(name.into()),
                kind: Some(kind.into()),
            })
        };
        let error = query("SYNTAX_ERROR", "USER_ERROR").into_backend(Area::Query, false);
        assert_eq!(error.code.as_deref(), Some("query.failed"));
        assert_eq!(error.message, "line 1:8: boom (SYNTAX_ERROR)");
        assert!(!error.retryable);
        // A cancel the host asked for, and one nobody asked for.
        let cancelled = query("USER_CANCELED", "USER_ERROR").into_backend(Area::Query, true);
        assert_eq!(cancelled.code.as_deref(), Some("query.cancelled"));
        let killed = query("USER_CANCELED", "USER_ERROR").into_backend(Area::Query, false);
        assert_eq!(killed.code.as_deref(), Some("query.interrupted"));
        assert!(killed.retryable);
        let mutation = query("ADMINISTRATIVELY_KILLED", "USER_ERROR").into_backend(Area::Mutation, false);
        assert_eq!(mutation.code.as_deref(), Some("mutation.interrupted"));
        // A connector that cannot write.
        let refused = query("NOT_SUPPORTED", "USER_ERROR").into_backend(Area::Mutation, false);
        assert_eq!(refused.code.as_deref(), Some("mutation.unsupported"));
        // The catalog has no cancel: an interruption is a plain failure.
        let nav = query("USER_CANCELED", "USER_ERROR").into_backend(Area::Navigator, false);
        assert_eq!(nav.code.as_deref(), Some("navigator.failed"));
        let unreachable = HttpError::Connect("refused".into()).into_backend(Area::Query, false);
        assert_eq!(unreachable.code.as_deref(), Some("query.failed"));
        assert!(unreachable.retryable);
        let broken = HttpError::Stream("reset".into()).into_backend(Area::Query, false);
        assert_eq!(broken.code.as_deref(), Some("query.interrupted"));
        let large = HttpError::TooLarge.into_backend(Area::Query, false);
        assert_eq!(large.code.as_deref(), Some("query.reply_too_large"));
        assert!(HttpError::Connect("x".into()).outcome_unknown());
        assert!(!query("SYNTAX_ERROR", "USER_ERROR").outcome_unknown());
        assert!(query("GENERIC_INTERNAL_ERROR", "INTERNAL_ERROR").outcome_unknown());
        assert!(query("TABLE_NOT_FOUND", "USER_ERROR").is_not_found());
    }

    #[test]
    fn http_errors_without_a_result_keep_the_servers_words() {
        let error = http_error(401, "", None);
        assert!(error.to_string().contains("refused the credentials"), "{error}");
        let error = http_error(503, "Trino server is still initializing", None);
        assert_eq!(error.to_string(), "HTTP 503: Trino server is still initializing");
        let error = http_error(500, "", None);
        assert_eq!(error.to_string(), "HTTP 500");
        // A failed reply that is a statement result still names the query error.
        let error = http_error(500, r#"{"error":{"message":"bad","errorName":"X","errorType":"USER_ERROR"}}"#, None);
        assert!(matches!(error, HttpError::Query(_)), "{error:?}");
    }

    #[test]
    fn a_statement_is_followed_through_its_next_uris() {
        let (base, server) = serve(vec![
            r#"{"id":"q1","nextUri":"BASE/v1/statement/executing/q1/x/1","stats":{"state":"QUEUED"}}"#.into(),
            r#"{"id":"q1","nextUri":"BASE/v1/statement/executing/q1/x/2","columns":[{"name":"n","type":"integer","typeSignature":{"rawType":"integer","arguments":[]}}],"data":[[1],[2]]}"#.into(),
            r#"{"id":"q1","columns":[{"name":"n","type":"integer"}],"data":[[3]],"updateType":"SELECT","updateCount":3}"#.into(),
        ]);
        let mut client = test_client();
        client.base = base;
        let session = RefCell::new(SessionState::at(Some("memory"), Some("default")));
        let inflight = Inflight::default();
        let _mark = inflight.begin(OperationId(7));
        let state = session.borrow().clone();
        let mut cursor =
            Cursor::start(&client, Plane::Query, "SELECT n FROM t", &state, Some(&session), Some(&inflight)).unwrap();
        assert!(cursor.has_more() && cursor.data().is_none() && cursor.columns().is_none());
        assert_eq!(inflight.target(OperationId(7)).unwrap().1.as_deref(), cursor.next.as_deref());
        assert_eq!(inflight.target(OperationId(8)), None);
        assert!(cursor.advance().unwrap());
        assert_eq!(cursor.data(), Some("[[1],[2]]"));
        assert_eq!(cursor.columns().unwrap()[0].name, "n");
        assert!(cursor.advance().unwrap());
        assert_eq!(cursor.data(), Some("[[3]]"));
        assert_eq!(cursor.update(), Some(&Update { kind: "SELECT".into(), count: Some(3) }));
        assert!(!cursor.has_more() && !cursor.advance().unwrap());
        // The header of every reply reached the session.
        assert_eq!(session.borrow().schema.as_deref(), Some("other"));
        drop(cursor);
        let requests = server.join().unwrap();
        assert!(requests[0].starts_with("POST /v1/statement HTTP/1.1"), "{}", requests[0]);
        assert!(requests[0].contains("x-trino-catalog: memory") && requests[0].contains("x-trino-user: tablex"), "{}", requests[0]);
        assert!(requests[0].contains("x-trino-source: tablex") && requests[0].contains("SELECT n FROM t"), "{}", requests[0]);
        assert!(requests[1].starts_with("GET /v1/statement/executing/q1/x/1"), "{}", requests[1]);
    }

    #[test]
    fn a_busy_server_is_asked_again_and_credentials_travel_in_a_header() {
        let (base, server) = serve(vec![
            r#"{"id":"q","nextUri":"BASE/v1/statement/executing/q/x/1"}"#.into(),
            "STATUS:503:Trino is busy".into(),
            "STATUS:502:bad gateway".into(),
            r#"{"id":"q","columns":[{"name":"n","type":"integer"}],"data":[[1]]}"#.into(),
        ]);
        let mut client = test_client();
        client.base = base;
        client.authorization = Some("Basic YWxpY2U6cHc=".into());
        let mut cursor = Cursor::start(&client, Plane::Query, "SELECT 1", &SessionState::default(), None, None).unwrap();
        assert!(cursor.advance().unwrap());
        assert_eq!(cursor.data(), Some("[[1]]"));
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 4);
        for request in &requests {
            assert!(request.contains("authorization: Basic YWxpY2U6cHc="), "{request}");
        }
        // A server that keeps saying 503 ends in the error it gave, with the status.
        let (base, server) = serve(
            std::iter::once(r#"{"id":"q","nextUri":"BASE/v1/statement/executing/q/x/1"}"#.to_owned())
                .chain((0..=RETRIES).map(|_| "STATUS:503:still busy".to_owned()))
                .collect(),
        );
        let mut patient = test_client();
        patient.base = base;
        let mut cursor = Cursor::start(&patient, Plane::Query, "SELECT 1", &SessionState::default(), None, None).unwrap();
        let error = cursor.advance().unwrap_err();
        assert!(matches!(error, HttpError::Http { status: 503, .. }), "{error:?}");
        assert!(error.to_string().contains("still busy"), "{error}");
        drop(cursor);
        drop(server);
    }

    fn cursor<'a>(client: &'a Client, sql: &str) -> Result<Cursor<'a>, HttpError> {
        Cursor::start(client, Plane::Query, sql, &SessionState::default(), None, None)
    }

    fn client_at(base: &str) -> Client {
        test_client_at(base)
    }

    #[test]
    fn a_next_uri_on_another_origin_is_never_followed() {
        // Behind a TLS-terminating proxy the server may name itself `http://`.
        let mut client = client_at("https://trino.example.com:8443");
        client.authorization = Some("Basic YWxpY2U6cHc=".into());
        for (uri, ok) in [
            ("https://trino.example.com:8443/v1/statement/executing/q/x/1", true),
            ("https://TRINO.example.com:8443/v1/statement/executing/q/x/1", true),
            ("http://trino.example.com:8443/v1/statement/executing/q/x/1", false),
            ("http://trino.example.com/v1/statement/executing/q/x/1", false),
            ("https://trino.example.com/v1/statement/executing/q/x/1", false),
            ("https://trino.example.com:9443/v1/statement/executing/q/x/1", false),
            ("https://other.example.com:8443/v1/statement/executing/q/x/1", false),
            ("https://trino.example.com.evil.test:8443/x", false),
            ("/v1/statement/executing/q/x/1", false),
            ("not a uri", false),
        ] {
            assert_eq!(client.check_origin(uri).is_ok(), ok, "{uri}");
        }
        let error = client.check_origin("http://trino.example.com:8443/x").unwrap_err();
        assert!(matches!(error, HttpError::Protocol(_)));
        let message = error.to_string();
        assert!(message.contains("http-server.process-forwarded=true"), "{message}");
        assert!(message.contains("http://trino.example.com:8443"), "{message}");
        // The default port of the scheme is the same port.
        let client = client_at("https://h:443");
        assert!(client.check_origin("https://h/x").is_ok());
        assert!(client_at("http://127.0.0.1:8080").check_origin("http://127.0.0.1:8080/x").is_ok());
        assert!(client_at("http://[::1]:8080").check_origin("http://[::1]:8080/x").is_ok());
    }

    #[test]
    fn a_statement_whose_next_uri_leaves_the_origin_stops_and_sends_nothing_there() {
        // The first reply names another origin: the one request is the POST, and the failure
        // says the server may have the statement.
        // The query is then stopped on our own origin (its path, our address), with the credentials sent there only.
        let (base, server) = serve(vec![
            r#"{"id":"q","nextUri":"http://127.0.0.1:1/v1/statement/executing/q/slug/1?a=b"}"#.into(),
            "STATUS:204:".into(),
        ]);
        let mut client = client_at(&base);
        client.authorization = Some("Basic YWxpY2U6cHc=".into());
        let error = cursor(&client, "INSERT INTO t VALUES (1)").err().expect("refused");
        assert!(matches!(error, HttpError::Protocol(_)), "{error:?}");
        assert!(error.to_string().contains("process-forwarded"), "{error}");
        assert!(error.outcome_unknown());
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2, "{requests:?}");
        assert!(requests[0].starts_with("POST /v1/statement"), "{}", requests[0]);
        assert!(requests[1].starts_with("DELETE /v1/statement/executing/q/slug/1?a=b"), "{}", requests[1]);
        assert!(requests[1].contains("Basic YWxpY2U6cHc="), "{}", requests[1]);
        // A later reply that names another origin: the previous uri (ours) is deleted, the new one
        // is not touched.
        let (base, server) = serve(vec![
            r#"{"id":"q","nextUri":"BASE/v1/statement/executing/q/x/1"}"#.into(),
            r#"{"id":"q","nextUri":"http://127.0.0.1:1/v1/statement/executing/q/x/2"}"#.into(),
            "STATUS:204:".into(),
        ]);
        let client = client_at(&base);
        let mut cursor = cursor(&client, "SELECT 1").unwrap();
        let error = cursor.advance().unwrap_err();
        assert!(matches!(error, HttpError::Protocol(_)), "{error:?}");
        assert!(!cursor.has_more());
        drop(cursor);
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests[2].starts_with("DELETE /v1/statement/executing/q/x/1"), "{}", requests[2]);
    }

    #[test]
    fn a_reply_that_follows_the_acceptance_but_cannot_be_used_leaves_the_outcome_unknown() {
        // The statement was accepted (a nextUri), then the next uri answers with a plain error.
        let (base, server) = serve(vec![
            r#"{"id":"q","nextUri":"BASE/v1/statement/executing/q/x/1"}"#.into(),
            "STATUS:500:boom".into(),
            "STATUS:204:".into(),
        ]);
        let client = client_at(&base);
        let mut running = cursor(&client, "DELETE FROM t WHERE a = 1").unwrap();
        let error = running.advance().unwrap_err();
        assert!(matches!(error, HttpError::Http { status: 500, accepted: true, .. }), "{error:?}");
        assert!(error.outcome_unknown());
        // The query is stopped on the server (a failed GET is not the end of the query).
        drop(running);
        let requests = server.join().unwrap();
        assert!(requests[2].starts_with("DELETE /v1/statement/executing/q/x/1"), "{}", requests[2]);
        // A reply that is not a statement result.
        let (base, server) = serve(vec![
            r#"{"id":"q","nextUri":"BASE/v1/statement/executing/q/x/1"}"#.into(),
            "<html>proxy</html>".into(),
            "STATUS:204:".into(),
        ]);
        let client = client_at(&base);
        let mut running = cursor(&client, "DELETE FROM t WHERE a = 1").unwrap();
        let error = running.advance().unwrap_err();
        assert!(matches!(error, HttpError::Protocol(_)) && error.outcome_unknown(), "{error:?}");
        drop(running);
        drop(server);
        // The POST itself refused with an HTTP error: nothing was accepted, so nothing was applied.
        let (base, server) = serve(vec!["STATUS:403:no".into()]);
        let client = client_at(&base);
        let error = cursor(&client, "DELETE FROM t WHERE a = 1").err().expect("refused");
        assert!(matches!(error, HttpError::Http { status: 403, accepted: false, .. }), "{error:?}");
        assert!(!error.outcome_unknown());
        server.join().unwrap();
        // A server's own query error stays definite, and a gone query stays unknown.
        assert!(!HttpError::Query(QueryError { message: "x".into(), name: Some("SYNTAX_ERROR".into()), kind: Some("USER_ERROR".into()) }).outcome_unknown());
        assert!(HttpError::Gone.outcome_unknown());
    }

    #[test]
    fn a_post_that_gets_503_is_never_sent_again() {
        // Only the `nextUri` GETs are retried: a statement posted twice could run twice.
        let (base, server) = serve(vec!["STATUS:503:busy".into()]);
        let client = client_at(&base);
        let error = cursor(&client, "INSERT INTO t VALUES (1)").err().expect("503");
        assert!(matches!(error, HttpError::Http { status: 503, .. }), "{error:?}");
        // The retry would have been the second request.
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn an_unfinished_cursor_stops_its_query_when_it_is_dropped() {
        let (base, server) = serve(vec![
            r#"{"id":"q","nextUri":"BASE/v1/statement/executing/q/x/1"}"#.into(),
            r#"{"id":"q","nextUri":"BASE/v1/statement/executing/q/x/2","columns":[{"name":"n","type":"integer"}],"data":[[1]]}"#.into(),
            "STATUS:204:".into(),
        ]);
        let client = client_at(&base);
        let mut running = cursor(&client, "SELECT n FROM t").unwrap();
        assert!(running.advance().unwrap());
        assert!(running.has_more());
        drop(running);
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 3);
        // The newest uri is the one stopped.
        assert!(requests[2].starts_with("DELETE /v1/statement/executing/q/x/2"), "{}", requests[2]);
    }

    #[test]
    fn a_session_user_switch_is_not_carried_on_silently() {
        let (base, server) = serve(vec![
            r#"{"id":"q","nextUri":"BASE/v1/statement/executing/q/x/1"}"#.into(),
            "HEADER:X-Trino-Set-Authorization-User: bob:{\"id\":\"q\",\"nextUri\":\"BASE/v1/statement/executing/q/x/2\"}".into(),
            "STATUS:204:".into(),
        ]);
        let client = client_at(&base);
        let mut running = cursor(&client, "SET SESSION AUTHORIZATION bob").unwrap();
        let error = running.advance().unwrap_err();
        assert!(error.to_string().contains("SET SESSION AUTHORIZATION"), "{error}");
        drop(running);
        let requests = server.join().unwrap();
        assert!(requests[2].starts_with("DELETE /v1/statement/executing/q/x/2"), "{}", requests[2]);
    }

    #[test]
    fn a_server_that_stops_answering_ends_the_request_with_an_interruption() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // Accepts the request and never answers (a dead peer behind a proxy).
        let silent = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            std::thread::sleep(Duration::from_secs(2));
            drop(stream);
        });
        let abandon = Arc::new(AtomicBool::new(false));
        let mut client = client_at(&format!("http://127.0.0.1:{port}"));
        client.query_agent = agent(
            None,
            CONNECT_TIMEOUT,
            None,
            Some(&abandon),
            Some((Duration::from_millis(300), Duration::from_millis(300))),
        );
        let started = Instant::now();
        let error = cursor(&client, "SELECT 1").err().expect("timed out");
        assert!(matches!(error, HttpError::Stream(_)), "{error:?}");
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_millis(300) && elapsed < Duration::from_secs(2), "{elapsed:?}");
        // An interrupted statement the user did not cancel is retryable `query.interrupted`.
        let wire = error.into_backend(Area::Query, false);
        assert_eq!(wire.code.as_deref(), Some("query.interrupted"));
        assert!(wire.retryable);
        silent.join().unwrap();
    }

    #[test]
    fn a_ca_certificate_that_cannot_be_read_fails_the_connect_with_its_path() {
        let dir = std::env::temp_dir().join(format!("tablex-trino-ca-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("missing.pem");
        let error = tls_config(&missing).expect_err("no such file");
        assert_eq!(error.code.as_deref(), Some("connect.bad_request"));
        assert!(error.message.contains("missing.pem"), "{}", error.message);
        let empty = dir.join("empty.pem");
        std::fs::write(&empty, "not a certificate\n").unwrap();
        let error = tls_config(&empty).expect_err("no certificate");
        assert!(error.message.contains("no certificate"), "{}", error.message);
        let torn = dir.join("torn.pem");
        std::fs::write(&torn, "-----BEGIN CERTIFICATE-----\nAAAA\n").unwrap();
        let error = tls_config(&torn).expect_err("no END line");
        assert!(error.message.contains("no END line"), "{}", error.message);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reply_with_an_error_ends_the_statement() {
        let (base, server) = serve(vec![
            r#"{"id":"q","nextUri":"BASE/x","error":{"message":"line 1:15: Table 'memory.default.nope' does not exist","errorName":"TABLE_NOT_FOUND","errorType":"USER_ERROR","errorLocation":{"lineNumber":1,"columnNumber":15}}}"#.into(),
        ]);
        let mut client = test_client();
        client.base = base;
        let result = Cursor::start(&client, Plane::Query, "SELECT * FROM nope", &SessionState::default(), None, None);
        let Err(HttpError::Query(error)) = result else {
            panic!("expected the server's error")
        };
        assert_eq!(error.name.as_deref(), Some("TABLE_NOT_FOUND"));
        assert!(error.message.contains("does not exist"));
        server.join().unwrap();
    }

    #[test]
    fn a_statement_on_a_server_that_never_answers_ends_when_it_is_abandoned() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // Accepts and reads the request, never answers (a paused server behind a port forward).
        let silent = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            std::thread::sleep(Duration::from_secs(5));
            drop(stream);
        });
        let abandon = Arc::new(AtomicBool::new(false));
        let query = agent(None, CONNECT_TIMEOUT, None, Some(&abandon), None);
        let (sender, receiver) = std::sync::mpsc::channel();
        let started = Instant::now();
        std::thread::spawn(move || {
            let result = query
                .post(format!("http://127.0.0.1:{port}/v1/statement"))
                .send("SELECT 1")
                .map(|_| ())
                .map_err(|error| error.to_string());
            let _ = sender.send((started.elapsed(), result));
        });
        // Nobody asked to stop it: it waits (the user's long statements are not cut off).
        assert!(receiver.recv_timeout(Duration::from_millis(700)).is_err());
        abandon.store(true, Ordering::Release);
        let (elapsed, result) = receiver
            .recv_timeout(Duration::from_secs(3))
            .expect("the blocked request ends once it is abandoned");
        let error = result.expect_err("the request failed");
        assert!(error.contains("did not react to the cancel"), "{error}");
        assert!(elapsed >= Duration::from_millis(700) && elapsed < Duration::from_secs(3), "{elapsed:?}");
        silent.join().unwrap();
    }

    #[test]
    fn the_inflight_slot_belongs_to_one_statement_at_a_time() {
        let flag = Arc::new(AtomicBool::new(false));
        let inflight = Inflight::with_abandon_flag(Arc::clone(&flag));
        let mark = inflight.begin(OperationId(1));
        let (first, uri) = inflight.target(OperationId(1)).unwrap();
        assert_eq!(uri, None);
        inflight.set_uri(Some("http://h/v1/statement/executing/q/x/1"));
        assert_eq!(inflight.target(OperationId(1)).unwrap().1.as_deref(), Some("http://h/v1/statement/executing/q/x/1"));
        // Another statement's generation is not abandoned by a late grace period.
        inflight.abandon(first + 1);
        assert!(!inflight.abandoned());
        inflight.abandon(first);
        assert!(inflight.abandoned() && flag.load(Ordering::Acquire));
        // The next statement does not start abandoned.
        drop(mark);
        let _next = inflight.begin(OperationId(2));
        assert!(!inflight.abandoned());
        // The statement that ended before the grace period is never abandoned.
        inflight.abandon(first);
        assert!(!inflight.abandoned());
    }
}
