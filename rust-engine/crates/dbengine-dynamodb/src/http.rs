//! DynamoDB's JSON protocol over `ureq` (rustls): signed requests, errors, retries and cancel.
//!
//! * Every request is `POST /` with `X-Amz-Target` naming the operation, signed with Signature
//!   Version 4 (`sign`). A redirect is never followed.
//! * **Cancel** ends the wait at once: a request runs on a thread of its own, which the caller stops
//!   waiting for, and that thread closes its socket (see [`Guarded`]) and ends, sending nothing more.
//!   A request that is still connecting ends when the connect does ([`CONNECT_TIMEOUT`] at most).
//!   DynamoDB has nothing to cancel on the server, so what it already received runs there.
//! * **Retry**: reads only, on throttling and 5xx, with exponential backoff and jitter. A call with
//!   its retries ends within [`REQUEST_TIMEOUT`]: each attempt has what is left of it, and is ended
//!   like a cancelled one when that runs out. A write is sent once.
//! * The timeout is kept out of the request's own settings: `ureq` builds the TLS setup anew for
//!   every connection of such a request, and no session would be resumed.
//! * No error text holds the secret key or the session token.

use crate::config::{Config, Credentials};
use crate::sign;
use arrow_array::temporal_conversions::timestamp_s_to_datetime;
use engine_driver_kit::BackendError;
use serde_json::Value;
use std::cell::RefCell;
use std::fmt;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use ureq::tls::TlsConfig;
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{Buffers, Connector, DefaultConnector, NextTimeout, Transport};
use ureq::Agent;

/// A reply of DynamoDB is at most 1 MiB of items (16 MiB for a batch), so this is only a guard.
const MAX_REPLY_BYTES: u64 = 64 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// One request with its retries.
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// How often a waiting caller looks for a cancel.
const POLL: Duration = Duration::from_millis(20);
const ATTEMPTS: u32 = 8;
const FIRST_BACKOFF: Duration = Duration::from_millis(50);
const MAX_BACKOFF: Duration = Duration::from_secs(3);
/// What `shutdown` waits for the requests nobody waits for.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const TARGET: &str = "DynamoDB_20120810.";
const CONTENT_TYPE: &str = "application/x-amz-json-1.0";

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum DdbError {
    /// The server answered with an error.
    Service {
        status: u16,
        /// `ConditionalCheckFailedException` ...
        code: String,
        message: String,
        body: Value,
    },
    /// Nothing reached the server.
    NotSent(String),
    /// The request was sent, no whole reply came.
    NoReply(String),
    /// A reply that is not what the API says.
    Protocol(String),
    Cancelled {
        sent: bool,
    },
}

impl fmt::Display for DdbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Service { code, message, .. } if message.is_empty() => f.write_str(code),
            Self::Service { code, message, .. } => write!(f, "{message} ({code})"),
            Self::NotSent(reason) => write!(f, "cannot reach DynamoDB: {reason}"),
            Self::NoReply(reason) => write!(f, "no reply from DynamoDB: {reason}"),
            Self::Protocol(reason) => f.write_str(reason),
            Self::Cancelled { .. } => f.write_str("operation cancelled"),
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
    pub(crate) fn code(self, what: &str) -> String {
        let area = match self {
            Self::Query => "query",
            Self::Mutation => "mutation",
            Self::Navigator => "navigator",
            Self::Describe => "describe",
        };
        format!("{area}.{what}")
    }

    pub(crate) fn error(self, what: &str, message: impl Into<String>) -> BackendError {
        BackendError::with_code(self.code(what), message)
    }
}

impl DdbError {
    pub(crate) fn code(&self) -> &str {
        match self {
            Self::Service { code, .. } => code,
            _ => "",
        }
    }

    fn is_throttling(&self) -> bool {
        matches!(
            self.code(),
            "ProvisionedThroughputExceededException" | "ThrottlingException" | "RequestLimitExceeded"
        )
    }

    fn is_server_fault(&self) -> bool {
        matches!(self, Self::Service { status, .. } if *status >= 500)
    }

    /// A write that failed this way may or may not have been applied.
    pub(crate) fn outcome_unknown(&self) -> bool {
        match self {
            Self::NoReply(_) | Self::Protocol(_) => true,
            Self::Cancelled { sent } => *sent,
            _ => self.is_server_fault() || self.code() == "TransactionInProgressException",
        }
    }

    /// The wire error of a read.
    pub(crate) fn into_backend(self, area: Area) -> BackendError {
        if matches!(self, Self::Cancelled { .. }) {
            return area.error("cancelled", "operation cancelled");
        }
        let retryable = matches!(self, Self::NotSent(_) | Self::NoReply(_)) || self.is_throttling() || self.is_server_fault();
        let error = area.error("failed", self.to_string());
        if retryable {
            error.retryable()
        } else {
            error
        }
    }
}

/// A successful reply and its size.
#[derive(Debug)]
pub(crate) struct Reply {
    pub value: Value,
    pub bytes: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Retry {
    Read,
    Never,
}

/// Threads of requests; those a cancel left behind stay until their request ends.
static WORKERS: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

fn track(worker: JoinHandle<()>) {
    let mut workers = WORKERS.lock().unwrap_or_else(PoisonError::into_inner);
    workers.retain(|worker| !worker.is_finished());
    workers.push(worker);
}

/// Waits (bounded) for the requests still running: the host may unload the library afterwards.
pub(crate) fn join_workers() {
    let workers = std::mem::take(&mut *WORKERS.lock().unwrap_or_else(PoisonError::into_inner));
    let deadline = Instant::now() + SHUTDOWN_GRACE;
    for worker in workers {
        while !worker.is_finished() && Instant::now() < deadline {
            std::thread::sleep(POLL);
        }
        if worker.is_finished() {
            let _ = worker.join();
        }
    }
}

thread_local! {
    /// Raised to end the request this thread runs.
    static ABORT: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
}

fn aborted() -> Result<(), ureq::Error> {
    let raised = ABORT.with(|abort| abort.borrow().as_ref().is_some_and(|flag| flag.load(Ordering::Acquire)));
    if raised {
        return Err(ureq::Error::Io(io::Error::new(io::ErrorKind::ConnectionAborted, "the operation was cancelled")));
    }
    Ok(())
}

/// Puts [`Guarded`] around every connection of the agent.
#[derive(Debug)]
struct Guard;

impl Connector<Box<dyn Transport>> for Guard {
    type Out = Guarded;

    fn connect(
        &self,
        _details: &ureq::unversioned::transport::ConnectionDetails,
        chained: Option<Box<dyn Transport>>,
    ) -> Result<Option<Guarded>, ureq::Error> {
        Ok(chained.map(Guarded))
    }
}

/// A connection that fails as soon as the request on it is cancelled, which makes `ureq` drop it and
/// so close its socket: a thread nobody waits for does not stay until a silent server answers.
#[derive(Debug)]
struct Guarded(Box<dyn Transport>);

impl Transport for Guarded {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.0.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        // A cancel while the connection was being made: the request is not sent after all.
        aborted()?;
        self.0.transmit_output(amount, timeout)
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        let started = Instant::now();
        loop {
            aborted()?;
            let remaining = (!timeout.after.is_not_happening()).then(|| (*timeout.after).saturating_sub(started.elapsed()));
            if remaining == Some(Duration::ZERO) {
                return Err(ureq::Error::Timeout(timeout.reason));
            }
            let slice = remaining.map_or(POLL, |remaining| remaining.min(POLL));
            match self.0.await_input(NextTimeout { after: slice.into(), reason: timeout.reason }) {
                Err(ureq::Error::Timeout(_)) => {}
                other => return other,
            }
        }
    }

    fn is_open(&mut self) -> bool {
        self.0.is_open()
    }

    fn is_tls(&self) -> bool {
        self.0.is_tls()
    }
}

/// The wait before retry number `attempt` (from 1): half of an exponential step, and a random share
/// of the other half, so that callers throttled together spread out.
fn backoff(attempt: u32) -> Duration {
    let step = MAX_BACKOFF.min(FIRST_BACKOFF * 2_u32.saturating_pow(attempt.saturating_sub(1)));
    step / 2 + Duration::from_nanos(random() % (step.as_nanos() as u64 / 2 + 1))
}

fn sleep(pause: Duration, cancelled: &dyn Fn() -> bool) -> Result<(), DdbError> {
    let until = Instant::now() + pause;
    while Instant::now() < until {
        if cancelled() {
            return Err(DdbError::Cancelled { sent: false });
        }
        std::thread::sleep(POLL.min(until.saturating_duration_since(Instant::now())));
    }
    Ok(())
}

/// Waits as long as before retry number `attempt`, for a caller that has a reply to ask again.
pub(crate) fn pause(attempt: u32, cancelled: &dyn Fn() -> bool) -> Result<(), DdbError> {
    sleep(backoff(attempt), cancelled)
}

/// A number no two calls share: for the jitter of a backoff and the token of a transaction.
pub(crate) fn random() -> u64 {
    // `RandomState` is seeded by the system once per process and differs for every new one.
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_nanos()));
    hasher.finish()
}

pub(crate) struct Client {
    agent: Agent,
    url: String,
    host: String,
    region: String,
    credentials: Credentials,
    /// What one call may take, its retries included.
    limit: Duration,
}

impl Client {
    pub(crate) fn new(config: Config) -> Self {
        Self::with_tls(config, TlsConfig::default())
    }

    /// [`new`](Self::new) trusting what `tls` says (a test's own certificate).
    fn with_tls(config: Config, tls: TlsConfig) -> Self {
        let settings = Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_connect(Some(CONNECT_TIMEOUT))
            // Behind the deadline each attempt keeps: no request thread stays longer.
            .timeout_global(Some(REQUEST_TIMEOUT))
            .tls_config(tls)
            .user_agent("tablex-dynamodb-driver")
            .build();
        let agent = Agent::with_parts(settings, DefaultConnector::new().chain(Guard), DefaultResolver::default());
        Self {
            agent,
            url: config.url,
            host: config.host,
            region: config.region,
            credentials: config.credentials,
            limit: REQUEST_TIMEOUT,
        }
    }

    pub(crate) fn region(&self) -> &str {
        &self.region
    }

    /// Where this client reads from: its region and endpoint.
    pub(crate) fn scope(&self) -> String {
        format!("{}\n{}", self.region, self.url)
    }

    /// Runs `operation` (`Scan`, `PutItem` ...) with `body`.
    pub(crate) fn call(&self, operation: &str, body: &Value, retry: Retry, cancelled: &dyn Fn() -> bool) -> Result<Reply, DdbError> {
        let body = body.to_string();
        let deadline = Instant::now() + self.limit;
        let mut attempt = 0;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let error = match self.send(operation, &body, left, cancelled) {
                Ok(reply) => return Ok(reply),
                Err(error) => error,
            };
            attempt += 1;
            if retry == Retry::Never || attempt >= ATTEMPTS || !(error.is_throttling() || error.is_server_fault()) {
                return Err(error);
            }
            let pause = backoff(attempt);
            if Instant::now() + pause >= deadline {
                return Err(error);
            }
            sleep(pause, cancelled)?;
        }
    }

    /// The signed request of one attempt.
    fn request(&self, operation: &str, body: &str, now: u64) -> Result<ureq::http::Request<String>, DdbError> {
        let date = i64::try_from(now)
            .ok()
            .and_then(timestamp_s_to_datetime)
            .map(|time| time.format("%Y%m%dT%H%M%SZ").to_string())
            .ok_or_else(|| DdbError::NotSent("the system clock is out of range".into()))?;
        let target = format!("{TARGET}{operation}");
        let mut headers = vec![("content-type", CONTENT_TYPE), ("host", self.host.as_str()), ("x-amz-date", date.as_str())];
        if let Some(token) = &self.credentials.session_token {
            headers.push(("x-amz-security-token", token));
        }
        headers.push(("x-amz-target", &target));
        let authorization = sign::authorization(
            &sign::Request {
                method: "POST",
                path: "/",
                query: "",
                headers: &headers,
                body: body.as_bytes(),
                date: &date,
                region: &self.region,
                service: "dynamodb",
            },
            &self.credentials.access_key,
            &self.credentials.secret_key,
        );
        let mut request = ureq::http::Request::post(&self.url).header("authorization", authorization);
        for (name, value) in headers {
            request = request.header(name, value);
        }
        // The builder's own message could echo a header value.
        request
            .body(body.to_owned())
            .map_err(|_| DdbError::NotSent("a credential or the address holds a character HTTP cannot carry".into()))
    }

    /// One attempt, which has `left` to end in.
    fn send(&self, operation: &str, body: &str, left: Duration, cancelled: &dyn Fn() -> bool) -> Result<Reply, DdbError> {
        if cancelled() {
            return Err(DdbError::Cancelled { sent: false });
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs());
        let request = self.request(operation, body, now)?;
        let deadline = Instant::now() + left;
        let agent = self.agent.clone();
        let abort = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&abort);
        let (sender, receiver) = sync_channel(1);
        let worker = std::thread::Builder::new()
            .name("dbengine-dynamodb".into())
            .spawn(move || {
                ABORT.with(|abort| *abort.borrow_mut() = Some(flag));
                let _ = sender.send(exchange(&agent, request));
            })
            .map_err(|error| DdbError::NotSent(format!("cannot start a request thread: {error}")))?;
        track(worker);
        loop {
            match receiver.recv_timeout(POLL) {
                Ok(result) => return result.map_err(|error| self.scrub(error)),
                Err(RecvTimeoutError::Timeout) => {
                    let cancel = cancelled();
                    if cancel || Instant::now() >= deadline {
                        abort.store(true, Ordering::Release);
                        return Err(if cancel {
                            DdbError::Cancelled { sent: true }
                        } else {
                            DdbError::NoReply("timed out".into())
                        });
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return Err(DdbError::NoReply("the request failed".into())),
            }
        }
    }

    /// An error text without the credentials: a refused signature quotes the signed headers, the
    /// session token among them, and a proxy's error page may quote anything.
    fn scrub(&self, mut error: DdbError) -> DdbError {
        let secrets = [Some(&self.credentials.secret_key), self.credentials.session_token.as_ref()];
        let clean = |text: &mut String| {
            for secret in secrets.into_iter().flatten().filter(|secret| !secret.is_empty()) {
                if text.contains(secret.as_str()) {
                    *text = text.replace(secret.as_str(), "***");
                }
            }
        };
        match &mut error {
            DdbError::Service { code, message, body, .. } => {
                if code == "InvalidSignatureException" || code == "SignatureDoesNotMatch" {
                    if message.contains("Canonical") {
                        *message = "the request signature does not match: check the secret access key".into();
                    }
                    *body = Value::Null;
                }
                clean(message);
                clean(code);
                if secrets.into_iter().flatten().any(|secret| !secret.is_empty() && body.to_string().contains(secret.as_str())) {
                    *body = Value::Null;
                }
            }
            DdbError::NotSent(reason) | DdbError::NoReply(reason) | DdbError::Protocol(reason) => clean(reason),
            DdbError::Cancelled { .. } => {}
        }
        error
    }
}

/// A failure to get a reply: whether anything can have reached the server.
fn transport_error(error: ureq::Error) -> DdbError {
    use ureq::{Error, Timeout};
    let reason = error.to_string();
    let not_sent = match &error {
        Error::HostNotFound | Error::ConnectionFailed | Error::BadUri(_) | Error::Tls(_) | Error::ConnectProxyFailed(_) => true,
        Error::Timeout(Timeout::Resolve | Timeout::Connect) => true,
        Error::Io(io) => io.kind() == io::ErrorKind::ConnectionRefused,
        _ => false,
    };
    if not_sent {
        DdbError::NotSent(reason)
    } else {
        DdbError::NoReply(reason)
    }
}

fn exchange(agent: &Agent, request: ureq::http::Request<String>) -> Result<Reply, DdbError> {
    let mut response = agent.run(request).map_err(transport_error)?;
    let status = response.status().as_u16();
    if (300..400).contains(&status) {
        return Err(DdbError::Protocol(format!(
            "the server redirected the request (HTTP {status}); redirects are not followed, connect to that address instead"
        )));
    }
    let mut body = Vec::new();
    response
        .body_mut()
        .as_reader()
        .take(MAX_REPLY_BYTES + 1)
        .read_to_end(&mut body)
        .map_err(|error| DdbError::NoReply(format!("the reply was interrupted: {error}")))?;
    if body.len() as u64 > MAX_REPLY_BYTES {
        return Err(DdbError::Protocol("the reply is larger than 64 MiB".into()));
    }
    let value: Result<Value, _> = serde_json::from_slice(&body);
    if !(200..300).contains(&status) {
        return Err(service_error(status, value.unwrap_or(Value::Null)));
    }
    let value = value.map_err(|error| DdbError::Protocol(format!("the reply is not JSON: {error}")))?;
    Ok(Reply { value, bytes: body.len() })
}

/// `{"__type": "com.amazonaws.dynamodb.v20120810#ResourceNotFoundException", "message": ".."}`.
fn service_error(status: u16, body: Value) -> DdbError {
    let code = body["__type"]
        .as_str()
        .map(|kind| kind.rsplit('#').next().unwrap_or(kind).to_owned())
        .unwrap_or_else(|| format!("HTTP {status}"));
    let message = body["message"].as_str().or_else(|| body["Message"].as_str()).unwrap_or_default().to_owned();
    DdbError::Service { status, code, message, body }
}

#[cfg(test)]
pub(crate) mod test_server {
    //! A server that answers each request with the next canned reply, and keeps what it was asked.

    use crate::config::{Config, Credentials};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::time::{Duration, Instant};

    pub(crate) struct Asked {
        /// The request line and headers, names in lower case.
        pub head: String,
        pub body: serde_json::Value,
    }

    impl Asked {
        pub(crate) fn operation(&self) -> &str {
            self.header("x-amz-target").and_then(|target| target.rsplit('.').next()).unwrap_or_default()
        }

        pub(crate) fn header(&self, name: &str) -> Option<&str> {
            self.head.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
        }
    }

    pub(crate) fn config(address: &str) -> Config {
        Config {
            region: "us-east-1".into(),
            url: format!("http://{address}/"),
            host: address.to_owned(),
            credentials: Credentials { access_key: "AKID".into(), secret_key: "topsecret".into(), session_token: None },
        }
    }

    fn accept(listener: &TcpListener) -> Option<TcpStream> {
        let started = Instant::now();
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).ok()?;
                    return Some(stream);
                }
                // A request that never comes ends the server after a while instead of hanging the test.
                Err(_) if started.elapsed() < Duration::from_secs(3) => std::thread::sleep(Duration::from_millis(5)),
                Err(_) => return None,
            }
        }
    }

    /// `(status, body)` for each request; a status of 0 reads the request and never answers.
    pub(crate) fn serve(replies: Vec<(u16, String)>) -> (String, std::thread::JoinHandle<Vec<Asked>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        listener.set_nonblocking(true).unwrap();
        let handle = std::thread::spawn(move || {
            let mut asked = Vec::new();
            let mut silent = Vec::new();
            for (status, reply) in replies {
                let Some(mut stream) = accept(&listener) else { break };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut head, mut length) = (String::new(), 0);
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    let line = match line.trim_end().split_once(": ") {
                        Some((name, value)) => format!("{}: {value}", name.to_ascii_lowercase()),
                        None => line.trim_end().to_owned(),
                    };
                    if let Some(value) = line.strip_prefix("content-length: ") {
                        length = value.parse().unwrap();
                    }
                    head.push_str(&line);
                    head.push('\n');
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                asked.push(Asked { head, body: serde_json::from_slice(&body).unwrap() });
                if status == 0 {
                    // The connection stays open while the caller waits.
                    silent.push(stream);
                    continue;
                }
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\ncontent-type: application/x-amz-json-1.0\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{reply}",
                    reply.len()
                );
            }
            if !silent.is_empty() {
                std::thread::sleep(Duration::from_secs(3));
            }
            asked
        });
        (address, handle)
    }
}

#[cfg(test)]
mod tests {
    use super::test_server::{config, serve};
    use super::*;
    use serde_json::json;

    fn throttled() -> (u16, String) {
        (400, json!({"__type": "com.amazonaws.dynamodb.v20120810#ProvisionedThroughputExceededException", "message": "slow down"}).to_string())
    }

    #[test]
    fn a_request_is_signed_over_exactly_what_it_sends() {
        let (address, server) = serve(vec![(200, "{}".into())]);
        let mut settings = config(&address);
        settings.credentials.session_token = Some("the-token".into());
        let client = Client::new(settings);
        client.call("ListTables", &json!({"Limit": 1}), Retry::Never, &|| false).unwrap();
        let asked = server.join().unwrap();
        let request = &asked[0];
        assert!(request.head.starts_with("POST / HTTP/1.1\n"), "{}", request.head);
        assert_eq!(request.operation(), "ListTables");
        assert_eq!(request.header("host"), Some(address.as_str()));
        assert_eq!(request.head.matches("\nhost: ").count(), 1, "{}", request.head);
        assert_eq!(request.header("content-type"), Some(CONTENT_TYPE));
        assert_eq!(request.header("x-amz-security-token"), Some("the-token"));
        // The signature over the headers as received is the one sent.
        let date = request.header("x-amz-date").unwrap();
        let headers: Vec<(&str, &str)> = ["content-type", "host", "x-amz-date", "x-amz-security-token", "x-amz-target"]
            .into_iter()
            .map(|name| (name, request.header(name).unwrap()))
            .collect();
        let expected = sign::authorization(
            &sign::Request {
                method: "POST",
                path: "/",
                query: "",
                headers: &headers,
                body: request.body.to_string().as_bytes(),
                date,
                region: "us-east-1",
                service: "dynamodb",
            },
            "AKID",
            "topsecret",
        );
        assert_eq!(request.header("authorization"), Some(expected.as_str()));
        assert!(!request.head.contains("topsecret"));
    }

    #[test]
    fn a_second_connection_resumes_the_tls_session_of_the_first() {
        use rustls::pki_types::PrivateKeyDer;
        use std::io::{Read, Write};
        use ureq::tls::{Certificate, RootCerts};

        let signed = rcgen::generate_simple_self_signed(["127.0.0.1".to_owned()]).unwrap();
        let certificate = signed.cert.der().clone();
        let key = PrivateKeyDer::try_from(signed.signing_key.serialize_der()).unwrap();
        let server = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate.clone()], key)
            .map(Arc::new)
            .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let served = std::thread::spawn(move || {
            (0..2)
                .map(|_| {
                    let (mut socket, _) = listener.accept().unwrap();
                    let mut connection = rustls::ServerConnection::new(Arc::clone(&server)).unwrap();
                    let mut stream = rustls::Stream::new(&mut connection, &mut socket);
                    let (mut request, mut buffer) = (Vec::new(), [0_u8; 4096]);
                    // The body of the request is `{}`.
                    while !request.ends_with(b"\r\n\r\n{}") {
                        let read = stream.read(&mut buffer).unwrap();
                        assert!(read > 0, "the request was cut off");
                        request.extend_from_slice(&buffer[..read]);
                    }
                    stream.write_all(b"HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: 2\r\n\r\n{}").unwrap();
                    stream.flush().unwrap();
                    connection.send_close_notify();
                    let _ = connection.complete_io(&mut socket);
                    connection.handshake_kind()
                })
                .collect::<Vec<_>>()
        });
        let mut settings = config(&address);
        settings.url = format!("https://{address}/");
        let trusted = RootCerts::new_with_certs(&[Certificate::from_der(&certificate).to_owned()]);
        let client = Client::with_tls(settings, TlsConfig::builder().root_certs(trusted).build());
        for _ in 0..2 {
            client.call("ListTables", &json!({}), Retry::Never, &|| false).unwrap();
        }
        assert_eq!(served.join().unwrap(), [Some(rustls::HandshakeKind::Full), Some(rustls::HandshakeKind::Resumed)]);
    }

    #[test]
    fn a_read_is_asked_again_when_throttled_and_a_write_is_not() {
        let (address, server) = serve(vec![throttled(), (500, String::new()), (200, r#"{"ok":1}"#.into())]);
        let client = Client::new(config(&address));
        let reply = client.call("Scan", &json!({}), Retry::Read, &|| false).unwrap();
        assert_eq!((reply.value, reply.bytes), (json!({"ok": 1}), 8));
        assert_eq!(server.join().unwrap().len(), 3);

        let (address, server) = serve(vec![throttled(), (200, "{}".into())]);
        let client = Client::new(config(&address));
        let error = client.call("PutItem", &json!({}), Retry::Never, &|| false).unwrap_err();
        assert_eq!(error.code(), "ProvisionedThroughputExceededException");
        assert!(!error.outcome_unknown());
        let error = error.into_backend(Area::Mutation);
        assert!(error.retryable);
        assert_eq!(error.code.as_deref(), Some("mutation.failed"));
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn a_refusal_is_not_retried() {
        let body = json!({"__type": "x#ValidationException", "message": "bad expression"}).to_string();
        let (address, server) = serve(vec![(400, body), (200, "{}".into())]);
        let error = Client::new(config(&address)).call("Query", &json!({}), Retry::Read, &|| false).unwrap_err();
        assert_eq!(error.to_string(), "bad expression (ValidationException)");
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn a_cancel_ends_the_wait_for_a_silent_server_at_once() {
        let (address, server) = serve(vec![(0, String::new())]);
        let client = Client::new(config(&address));
        let started = Instant::now();
        let error = client
            .call("Scan", &json!({}), Retry::Read, &|| started.elapsed() > Duration::from_millis(200))
            .unwrap_err();
        assert_eq!(error, DdbError::Cancelled { sent: true });
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        assert!(error.outcome_unknown());
        assert_eq!(error.into_backend(Area::Query).code.as_deref(), Some("query.cancelled"));
        drop(server);
    }

    #[test]
    fn a_cancel_closes_the_socket_and_leaves_no_thread() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let started = Instant::now();
            let mut buffer = [0_u8; 4096];
            // The request, then nothing more until the client closes.
            loop {
                match stream.read(&mut buffer) {
                    Ok(0) => break Some(started.elapsed()),
                    Ok(_) => {}
                    Err(_) => {
                        let _ = stream.flush();
                        break None;
                    }
                }
            }
        });
        let client = Client::new(config(&address));
        let started = Instant::now();
        let error = client
            .call("Scan", &json!({}), Retry::Read, &|| started.elapsed() > Duration::from_millis(200))
            .unwrap_err();
        assert_eq!(error, DdbError::Cancelled { sent: true });
        let closed = server.join().unwrap().expect("the socket was not closed");
        assert!(closed < Duration::from_secs(2), "{closed:?}");
    }

    #[test]
    fn a_call_ends_within_its_limit_whatever_its_attempts() {
        let (address, server) = serve(vec![throttled(), (0, String::new())]);
        let mut client = Client::new(config(&address));
        client.limit = Duration::from_millis(700);
        let started = Instant::now();
        let error = client.call("Scan", &json!({}), Retry::Read, &|| false).unwrap_err();
        assert!(matches!(error, DdbError::NoReply(_)), "{error:?}");
        assert!(started.elapsed() < Duration::from_millis(1500), "{:?}", started.elapsed());
        drop(server);
    }

    #[test]
    fn a_cancel_before_the_send_sends_nothing() {
        let client = Client::new(config("127.0.0.1:9"));
        let error = client.call("PutItem", &json!({}), Retry::Never, &|| true).unwrap_err();
        assert_eq!(error, DdbError::Cancelled { sent: false });
        assert!(!error.outcome_unknown());
    }

    #[test]
    fn an_unreachable_server_is_told_apart_from_a_lost_reply() {
        // Nothing listens on the discard port.
        let error = Client::new(config("127.0.0.1:9")).call("PutItem", &json!({}), Retry::Never, &|| false).unwrap_err();
        assert!(matches!(error, DdbError::NotSent(_)), "{error:?}");
        assert!(!error.outcome_unknown());
    }

    #[test]
    fn no_error_holds_the_secret_or_the_token() {
        let body = json!({"__type": "x#InvalidSignatureException", "message": "The Canonical String for this request should have been 'x-amz-security-token:the-token'"});
        let other = json!({"__type": "x#AccessDeniedException", "message": "topsecret the-token"});
        let (address, server) = serve(vec![(400, body.to_string()), (400, other.to_string())]);
        let mut settings = config(&address);
        settings.credentials.session_token = Some("the-token".into());
        let client = Client::new(settings);
        for _ in 0..2 {
            let error = client.call("Scan", &json!({}), Retry::Never, &|| false).unwrap_err();
            let shown = format!("{error:?} {error}");
            assert!(!shown.contains("the-token") && !shown.contains("topsecret"), "{shown}");
        }
        server.join().unwrap();
    }
}
