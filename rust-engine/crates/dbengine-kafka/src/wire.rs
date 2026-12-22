//! One connection to one broker: TCP (or TLS), the framing of the protocol, `ApiVersions`, SASL and
//! the request/response round trip. The messages are `kafka-protocol`'s; everything around them
//! is here.
//!
//! The socket has a short read timeout and every wait loops over it, looking at the deadline of
//! the request and at the cancel flag of the operation (`Control`): a cancel or a dead broker
//! never holds the thread for longer than a poll.

use crate::config::{Config, Mechanism};
use crate::sasl::{self, Scram};
use bytes::{Bytes, BytesMut};
use engine_driver_kit::BackendError;
use kafka_protocol::error::ParseResponseErrorCode;
use kafka_protocol::messages::{
    ApiVersionsRequest, ApiVersionsResponse, RequestHeader, ResponseHeader, SaslAuthenticateRequest,
    SaslAuthenticateResponse, SaslHandshakeRequest,
};
use kafka_protocol::protocol::{Decodable, Encodable, HeaderVersion, Request, StrBytes};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection};
use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How often a blocked read looks at the deadline and the cancel flag.
const POLL: Duration = Duration::from_millis(100);
/// How long a write waits for the peer to make room before it tries, and looks, again.
const WRITE_PAUSE: Duration = Duration::from_millis(1);
/// No frame is larger than this (a fetch reply is bounded by what the request asks for).
const MAX_FRAME: usize = 256 * 1024 * 1024;

pub(crate) fn cancelled() -> BackendError {
    BackendError::with_code(engine_driver_kit::api::sql::codes::QUERY_CANCELLED, "operation cancelled")
}

/// What stops a wait: the cancel of the operation and the deadline of the request.
pub(crate) struct Control<'a> {
    pub cancelled: &'a dyn Fn() -> bool,
    pub timeout: Duration,
}

impl Control<'_> {
    pub(crate) fn check(&self) -> Result<(), BackendError> {
        if (self.cancelled)() {
            return Err(cancelled());
        }
        Ok(())
    }
}

/// The socket under a TLS session, which answers nothing more once the operation is cancelled or past its deadline: rustls reads and
/// writes in loops of its own, which a peer that trickles bytes would otherwise never leave.
struct Guard<'a> {
    socket: &'a mut TcpStream,
    cancelled: &'a dyn Fn() -> bool,
    deadline: Instant,
}

impl Guard<'_> {
    fn open(&self) -> std::io::Result<()> {
        // `WouldBlock`, which rustls hands back to its caller; `Interrupted` it would try again.
        if (self.cancelled)() || Instant::now() >= self.deadline {
            return Err(ErrorKind::WouldBlock.into());
        }
        Ok(())
    }
}

impl Read for Guard<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.open()?;
        self.socket.read(buf)
    }
}

impl Write for Guard<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.open()?;
        self.socket.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.socket.flush()
    }
}

enum Stream {
    Plain(TcpStream),
    Tls(Box<(ClientConnection, TcpStream)>),
}

impl Stream {
    fn read(&mut self, buf: &mut [u8], cancelled: &dyn Fn() -> bool, deadline: Instant) -> std::io::Result<usize> {
        match self {
            Self::Plain(socket) => socket.read(buf),
            Self::Tls(tls) => {
                let (session, socket) = &mut **tls;
                rustls::Stream::new(session, &mut Guard { socket, cancelled, deadline }).read(buf)
            }
        }
    }

    fn socket(&self) -> &TcpStream {
        match self {
            Self::Plain(socket) => socket,
            Self::Tls(tls) => &tls.1,
        }
    }

    /// Sends all of `bytes`, looking at the cancel and the deadline between the writes. The socket does not block meanwhile, so a
    /// peer that stops reading is seen: a send that ran into a send timeout would leave a Windows socket in a state nobody can tell
    /// (how much of it went out), and one that returns at once says exactly what it took.
    fn write_all(&mut self, bytes: &[u8], cancelled: &dyn Fn() -> bool, deadline: Instant) -> std::io::Result<()> {
        self.socket().set_nonblocking(true)?;
        let sent = self.send(bytes, cancelled, deadline);
        // Reads poll with their timeout, on a socket that blocks.
        let restored = self.socket().set_nonblocking(false);
        sent.and(restored)
    }

    fn send(&mut self, bytes: &[u8], cancelled: &dyn Fn() -> bool, deadline: Instant) -> std::io::Result<()> {
        let mut sent = 0;
        loop {
            if cancelled() || Instant::now() >= deadline {
                return Err(ErrorKind::TimedOut.into());
            }
            let written = match self {
                Self::Plain(socket) if sent == bytes.len() => return socket.flush(),
                Self::Plain(socket) => socket.write(&bytes[sent..]).and_then(|count| match count {
                    0 => Err(ErrorKind::WriteZero.into()),
                    count => {
                        sent += count;
                        Ok(())
                    }
                }),
                Self::Tls(tls) => {
                    let (session, socket) = &mut **tls;
                    // The session takes what its buffer has room for, and the socket what it can of that.
                    sent += session.writer().write(&bytes[sent..])?;
                    if sent == bytes.len() && !session.wants_write() {
                        return socket.flush();
                    }
                    session.write_tls(socket).map(|_| ())
                }
            };
            match written {
                Ok(()) => {}
                // The peer has not made room yet.
                Err(error) if error.kind() == ErrorKind::WouldBlock => std::thread::sleep(WRITE_PAUSE),
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }
}

/// The text of a protocol error code, `None` for 0.
pub(crate) fn error_name(code: i16) -> Option<String> {
    code.err().map(|error| error.to_string())
}

/// `Err` for a non-zero error code, naming what the request was for.
pub(crate) fn check(code: i16, what: &str, detail: Option<&str>) -> Result<(), BackendError> {
    match code.err() {
        None => Ok(()),
        Some(error) => {
            let mut error = BackendError::with_code(
                format!("kafka.{}", snake(&error.to_string())),
                match detail.filter(|detail| !detail.is_empty()) {
                    Some(detail) => format!("{what}: {error}: {detail}"),
                    None => format!("{what}: {error}"),
                },
            );
            if code.err().is_some_and(|error| error.is_retriable()) {
                error = error.retryable();
            }
            Err(error)
        }
    }
}

/// `UnknownTopicOrPartition` -> `unknown_topic_or_partition`.
fn snake(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    for (index, ch) in name.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if index > 0 {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else if ch.is_ascii_alphanumeric() {
            out.push(ch);
        }
    }
    out
}

const MAYBE_APPLIED: &str = "; the change may have been applied: check before sending it again";

/// A change that was cancelled after it went out. Not `query.cancelled`: a host shows nothing of a cancel, and this one has to be
/// read.
pub(crate) const CHANGE_UNCONFIRMED: &str = "kafka.change_unconfirmed";

/// The error of a change whose outcome nobody can tell (it went out and no answer came back, or the answer says it may have been
/// done): not one to try again blindly.
pub(crate) fn outcome_unknown(mut error: BackendError) -> BackendError {
    if is_outcome_unknown(&error) {
        return error;
    }
    if error.code == cancelled().code {
        error.code = Some(CHANGE_UNCONFIRMED.into());
    }
    error.retryable = false;
    error.message.push_str(MAYBE_APPLIED);
    error
}

pub(crate) fn is_outcome_unknown(error: &BackendError) -> bool {
    error.message.ends_with(MAYBE_APPLIED)
}

/// [`check`] for the answer to a change: an unknown server error, a timeout, a network error, a coordinator that is not available (it
/// says so for a write of its own that did not finish) and too few replicas after the append leave it open whether it was done.
pub(crate) fn check_change(code: i16, what: &str, detail: Option<&str>) -> Result<(), BackendError> {
    // UNKNOWN_SERVER_ERROR, REQUEST_TIMED_OUT, NETWORK_EXCEPTION, COORDINATOR_NOT_AVAILABLE, NOT_ENOUGH_REPLICAS_AFTER_APPEND.
    check(code, what, detail).map_err(|error| if matches!(code, -1 | 7 | 13 | 15 | 20) { outcome_unknown(error) } else { error })
}

/// [`check_change`] for a produce: with `acks=all` the leader appends and then waits for the replicas, so one that lost the leadership
/// or its disk meanwhile answers with that after the record is in its log.
pub(crate) fn check_produce(code: i16, what: &str, detail: Option<&str>) -> Result<(), BackendError> {
    // NOT_LEADER_OR_FOLLOWER, KAFKA_STORAGE_ERROR.
    check_change(code, what, detail).map_err(|error| if matches!(code, 6 | 56) { outcome_unknown(error) } else { error })
}

/// Whether a request changes something in the cluster: it is never sent twice.
pub(crate) fn mutates(api_key: i16) -> bool {
    use kafka_protocol::messages::ApiKey as Key;
    [Key::Produce, Key::OffsetCommit, Key::CreateTopics, Key::DeleteTopics, Key::CreatePartitions, Key::DeleteGroups, Key::IncrementalAlterConfigs]
        .iter()
        .any(|key| *key as i16 == api_key)
}

/// Whether the error of a read or a write says the peer is gone, not that it is slow or wrong.
fn is_closed(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted | ErrorKind::BrokenPipe | ErrorKind::UnexpectedEof | ErrorKind::NotConnected
    )
}

fn io_failed(what: &str, error: &std::io::Error) -> BackendError {
    BackendError::with_code("connect.io", format!("{what}: {error}")).retryable()
}

pub(crate) struct Conn {
    stream: Stream,
    correlation: i32,
    client_id: StrBytes,
    versions: HashMap<i16, (i16, i16)>,
    pub(crate) host: String,
    pub(crate) port: u16,
    /// Set once a request failed half way: the stream may hold the rest of a reply.
    pub(crate) broken: bool,
    /// The broker closed the connection.
    gone: bool,
    /// Something of the reply of the last request arrived.
    answered: bool,
}

impl Conn {
    /// Connects to `host:port` as a broker advertises it (the config's routes decide where the
    /// socket really goes), negotiates the versions and authenticates.
    pub(crate) fn open(
        config: &Config,
        tls: Option<&Arc<ClientConfig>>,
        host: &str,
        port: u16,
        control: &Control<'_>,
    ) -> Result<Self, BackendError> {
        let (dial_host, dial_port) = config.dial(host, port);
        let started = Instant::now();
        let addresses: Vec<_> = (dial_host.as_str(), dial_port)
            .to_socket_addrs()
            .map_err(|error| io_failed(&format!("cannot resolve {dial_host}"), &error))?
            .collect();
        let mut last = None;
        let mut socket = None;
        for address in addresses {
            control.check()?;
            let left = config.connect_timeout.saturating_sub(started.elapsed()).max(Duration::from_millis(200));
            match TcpStream::connect_timeout(&address, left) {
                Ok(stream) => {
                    socket = Some(stream);
                    break;
                }
                Err(error) => last = Some(error),
            }
        }
        let socket = socket.ok_or_else(|| match last {
            Some(error) => io_failed(&format!("cannot connect to {dial_host}:{dial_port}"), &error),
            None => BackendError::with_code("connect.io", format!("{dial_host} has no address")),
        })?;
        let _ = socket.set_nodelay(true);
        socket
            .set_read_timeout(Some(POLL))
            .and_then(|()| socket.set_write_timeout(Some(config.request_timeout)))
            .map_err(|error| io_failed("cannot set the socket timeouts", &error))?;
        let stream = match tls {
            None => Stream::Plain(socket),
            Some(client) => {
                // The certificate is checked for the name the broker advertises, not for the
                // address of a route.
                let name = ServerName::try_from(host.to_owned())
                    .map_err(|_| BackendError::with_code("connect.tls_config", format!("`{host}` is not a valid TLS server name")))?;
                let connection = ClientConnection::new(Arc::clone(client), name)
                    .map_err(|error| BackendError::with_code("connect.tls", error.to_string()))?;
                Stream::Tls(Box::new((connection, socket)))
            }
        };
        let mut conn = Self {
            stream,
            correlation: 0,
            client_id: StrBytes::from_string(config.client_id.clone()),
            versions: HashMap::new(),
            host: host.to_owned(),
            port,
            broken: false,
            gone: false,
            answered: false,
        };
        let deadline = Control { cancelled: control.cancelled, timeout: config.connect_timeout };
        conn.finish_tls(&deadline)?;
        conn.negotiate(&deadline)?;
        if let Some(sasl) = &config.sasl {
            conn.authenticate(sasl.mechanism, &sasl.user, &sasl.password, control)?;
        }
        Ok(conn)
    }

    /// Completes the TLS handshake (the first read or write would too, but a failure belongs to
    /// the connect, with the certificate's complaint in it).
    fn finish_tls(&mut self, control: &Control<'_>) -> Result<(), BackendError> {
        let Stream::Tls(tls) = &mut self.stream else { return Ok(()) };
        let (session, socket) = &mut **tls;
        let deadline = Instant::now() + control.timeout;
        while session.is_handshaking() {
            control.check()?;
            if Instant::now() >= deadline {
                return Err(BackendError::with_code("connect.tls", "the TLS handshake timed out").retryable());
            }
            match session.complete_io(&mut Guard { socket: &mut *socket, cancelled: control.cancelled, deadline }) {
                Ok(_) => {}
                Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {}
                Err(error) => {
                    let text = error.to_string();
                    return Err(BackendError::with_code("connect.tls", format!("the TLS handshake failed: {text}")));
                }
            }
        }
        Ok(())
    }

    fn write_all(&mut self, bytes: &[u8], control: &Control<'_>) -> Result<(), BackendError> {
        let deadline = Instant::now() + control.timeout;
        let result = self.stream.write_all(bytes, control.cancelled, deadline);
        result.map_err(|error| {
            self.broken = true;
            self.gone |= is_closed(&error);
            control.check().err().unwrap_or_else(|| {
                if Instant::now() >= deadline {
                    BackendError::with_code("query.timeout", "the broker did not take the request in time").retryable()
                } else {
                    io_failed("cannot send to the broker", &error)
                }
            })
        })
    }

    fn read_exact(&mut self, buf: &mut [u8], deadline: Instant, control: &Control<'_>) -> Result<(), BackendError> {
        let mut filled = 0;
        while filled < buf.len() {
            // Looked at on every turn: a peer that keeps sending a little never lets a read time out.
            if (control.cancelled)() {
                self.broken = true;
                return Err(cancelled());
            }
            if Instant::now() >= deadline {
                self.broken = true;
                return Err(BackendError::with_code("query.timeout", "the broker did not answer in time").retryable());
            }
            match self.stream.read(&mut buf[filled..], control.cancelled, deadline) {
                Ok(0) => {
                    self.broken = true;
                    self.gone = true;
                    return Err(BackendError::with_code("connect.io", "the broker closed the connection").retryable());
                }
                Ok(count) => {
                    filled += count;
                    self.answered = true;
                }
                Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {}
                Err(error) => {
                    self.broken = true;
                    self.gone |= is_closed(&error);
                    return Err(io_failed("cannot read from the broker", &error));
                }
            }
        }
        Ok(())
    }

    /// One frame: `size`, then the bytes that follow.
    fn read_frame(&mut self, control: &Control<'_>) -> Result<Bytes, BackendError> {
        let deadline = Instant::now() + control.timeout;
        let mut size = [0u8; 4];
        self.read_exact(&mut size, deadline, control)?;
        let size = i32::from_be_bytes(size);
        let size = usize::try_from(size)
            .ok()
            .filter(|size| *size <= MAX_FRAME)
            .ok_or_else(|| {
                self.broken = true;
                BackendError::with_code("connect.protocol", format!("the broker sent a frame of {size} bytes (is it a Kafka broker, and is TLS on when it should be?)"))
            })?;
        // The frame is read in chunks: a size that a peer made up costs what it sent, not what it said.
        let mut body = Vec::with_capacity(size.min(1 << 20));
        while body.len() < size {
            let start = body.len();
            body.resize(start + (size - start).min(64 * 1024), 0);
            self.read_exact(&mut body[start..], deadline, control)?;
        }
        Ok(Bytes::from(body))
    }

    /// The frame of `request` and the number its reply will carry.
    fn encode<R: Request>(&mut self, request: &R, version: i16) -> Result<(i32, BytesMut), BackendError> {
        self.correlation = self.correlation.wrapping_add(1);
        let header = RequestHeader::default()
            .with_request_api_key(R::KEY)
            .with_request_api_version(version)
            .with_correlation_id(self.correlation)
            .with_client_id(Some(self.client_id.clone()));
        let mut frame = BytesMut::with_capacity(256);
        frame.extend_from_slice(&[0; 4]);
        header
            .encode(&mut frame, R::header_version(version))
            .and_then(|()| request.encode(&mut frame, version))
            .map_err(|error| BackendError::with_code("kafka.encode", format!("cannot encode a request: {error}")))?;
        let size = i32::try_from(frame.len() - 4)
            .map_err(|_| BackendError::with_code("kafka.encode", "the request is too large"))?;
        frame[..4].copy_from_slice(&size.to_be_bytes());
        Ok((self.correlation, frame))
    }

    fn send(&mut self, frame: &[u8], control: &Control<'_>) -> Result<(), BackendError> {
        self.answered = false;
        self.write_all(frame, control)
    }

    /// The reply of the request `correlation` as bytes after the response header.
    fn receive<R: Request>(&mut self, correlation: i32, version: i16, control: &Control<'_>) -> Result<Bytes, BackendError> {
        let mut frame = self.read_frame(control)?;
        let header = ResponseHeader::decode(&mut frame, <R::Response as HeaderVersion>::header_version(version))
            .map_err(|error| BackendError::with_code("connect.protocol", format!("cannot read a response header: {error}")))?;
        if header.correlation_id != correlation {
            self.broken = true;
            return Err(BackendError::with_code(
                "connect.protocol",
                format!("the broker answered request {} to request {correlation}", header.correlation_id),
            ));
        }
        Ok(frame)
    }

    /// The version to speak for `R`: the highest one both sides know, up to `cap`.
    fn version_of<R: Request>(&self, cap: i16) -> Result<i16, BackendError> {
        let (low, high) = self.versions.get(&R::KEY).copied().ok_or_else(|| {
            BackendError::with_code(
                "kafka.unsupported",
                format!("the broker {}:{} does not support this request (API key {})", self.host, self.port, R::KEY),
            )
        })?;
        let version = cap.min(high).min(R::VERSIONS.max);
        if version < low.max(R::VERSIONS.min) {
            return Err(BackendError::with_code(
                "kafka.unsupported",
                format!("the broker {}:{} speaks versions {low} to {high} of API {}, which this client does not", self.host, self.port, R::KEY),
            ));
        }
        Ok(version)
    }

    /// Sends `request` and waits for its reply. `cap` is the newest version this call uses.
    pub(crate) fn call<R: Request>(&mut self, request: &R, cap: i16, control: &Control<'_>) -> Result<R::Response, BackendError> {
        control.check()?;
        let version = self.version_of::<R>(cap)?;
        let (correlation, frame) = self.encode(request, version)?;
        let answer = self.send(&frame, control).and_then(|()| self.receive::<R>(correlation, version, control)).and_then(|mut body| {
            <R::Response as Decodable>::decode(&mut body, version)
                .map_err(|error| BackendError::with_code("connect.protocol", format!("cannot read a response: {error}")))
        });
        // From the first byte sent, a change may have been carried out whatever went wrong after.
        if mutates(R::KEY) {
            answer.map_err(outcome_unknown)
        } else {
            answer
        }
    }

    /// `ApiVersions`: a broker that does not know v3 answers in the v0 format with error 35, and
    /// is asked again in it.
    fn negotiate(&mut self, control: &Control<'_>) -> Result<(), BackendError> {
        let mut request = ApiVersionsRequest::default();
        request.client_software_name = StrBytes::from_static_str("tablex");
        request.client_software_version = StrBytes::from_static_str(env!("CARGO_PKG_VERSION"));
        let mut version = 3;
        loop {
            let (correlation, frame) = self.encode(&request, version)?;
            self.send(&frame, control)?;
            let mut body = self.receive::<ApiVersionsRequest>(correlation, version, control)?;
            let answer = body.clone();
            let response = ApiVersionsResponse::decode(&mut body, version);
            let unsupported = match &response {
                Ok(response) => response.error_code == 35,
                // An unsupported version answers in the v0 format: its error code is the first field.
                Err(_) => answer.len() >= 2 && i16::from_be_bytes([answer[0], answer[1]]) == 35,
            };
            if unsupported && version > 0 {
                version = 0;
                continue;
            }
            let response = response.map_err(|error| {
                BackendError::with_code("connect.protocol", format!("cannot read the API versions: {error}"))
            })?;
            check(response.error_code, "ApiVersions", None)?;
            self.versions = response
                .api_keys
                .iter()
                .map(|api| (api.api_key, (api.min_version, api.max_version)))
                .collect();
            return Ok(());
        }
    }

    /// The broker closed the connection and sent nothing of a reply to the last request. It does so to an idle one, and to one whose
    /// sign-in expired; a read that found that out can be asked again on a new connection.
    pub(crate) fn closed_before_reply(&self) -> bool {
        self.gone && !self.answered
    }

    /// Asks the cheapest thing, so a connection the broker closed is found before a change is sent on it.
    pub(crate) fn ping(&mut self, control: &Control<'_>) -> Result<(), BackendError> {
        self.negotiate(control)
    }

    /// The version range the broker speaks for an API, for the cluster summary.
    pub(crate) fn supports(&self, key: i16) -> bool {
        self.versions.contains_key(&key)
    }

    /// The highest version of an API the broker has.
    pub(crate) fn max_version(&self, key: i16) -> Option<i16> {
        self.versions.get(&key).map(|(_, high)| *high)
    }

    fn authenticate(&mut self, mechanism: Mechanism, user: &str, password: &str, control: &Control<'_>) -> Result<(), BackendError> {
        let handshake = self.call(
            &SaslHandshakeRequest::default().with_mechanism(StrBytes::from_static_str(mechanism.wire_name())),
            1,
            control,
        )?;
        if handshake.error_code != 0 {
            let offered: Vec<&str> = handshake.mechanisms.iter().map(|name| name.as_str()).collect();
            return Err(BackendError::with_code(
                "connect.auth_failed",
                format!("the broker does not offer {} (it offers {})", mechanism.wire_name(), offered.join(", ")),
            ));
        }
        let round = |conn: &mut Self, bytes: Vec<u8>| -> Result<Bytes, BackendError> {
            let reply: SaslAuthenticateResponse =
                conn.call(&SaslAuthenticateRequest::default().with_auth_bytes(Bytes::from(bytes)), 2, control)?;
            if reply.error_code != 0 {
                let message = reply.error_message.as_ref().map(|message| message.as_str().to_owned()).unwrap_or_default();
                return Err(BackendError::with_code(
                    "connect.auth_failed",
                    format!("authentication failed ({}){}", error_name(reply.error_code).unwrap_or_default(), if message.is_empty() { String::new() } else { format!(": {message}") }),
                ));
            }
            Ok(reply.auth_bytes)
        };
        match mechanism {
            Mechanism::Plain => {
                round(self, sasl::plain(user, password))?;
            }
            Mechanism::Scram256 | Mechanism::Scram512 => {
                let mut nonce = [0u8; 18];
                rustls::crypto::ring::default_provider()
                    .secure_random
                    .fill(&mut nonce)
                    .map_err(|_| BackendError::with_code("connect.auth_failed", "no random numbers for the SCRAM nonce"))?;
                let nonce = {
                    use base64::Engine;
                    base64::engine::general_purpose::STANDARD_NO_PAD.encode(nonce).replace(['+', '/'], "x")
                };
                let mut scram = Scram::new(mechanism, user, password, nonce);
                let server_first = round(self, scram.first())?;
                let client_final = scram.respond(&server_first)?;
                let server_final = round(self, client_final)?;
                scram.verify(&server_final)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_codes_become_named_codes_that_say_whether_to_retry() {
        let error = check(3, "Fetch orders", None).unwrap_err();
        assert_eq!(error.code.as_deref(), Some("kafka.unknown_topic_or_partition"));
        assert!(error.retryable && error.message.starts_with("Fetch orders: UnknownTopicOrPartition"), "{}", error.message);
        let error = check(36, "CreateTopics a", Some("already there")).unwrap_err();
        assert_eq!(error.code.as_deref(), Some("kafka.topic_already_exists"));
        assert!(!error.retryable && error.message.ends_with("already there"));
        assert!(check(0, "x", None).is_ok());
        assert_eq!(error_name(0), None);
    }

    /// Opens a connection to a broker that answers `ApiVersions` with `body`.
    fn open_with(body: &'static [u8]) -> Result<(), BackendError> {
        let fake = crate::fake::serve(move |_, _| crate::fake::Answer::Reply(BytesMut::from(body)));
        let config = Config::parse(&format!("kafka://127.0.0.1:{}", fake.port)).unwrap();
        let never = || false;
        let control = Control { cancelled: &never, timeout: Duration::from_secs(5) };
        Conn::open(&config, None, "127.0.0.1", fake.port, &control).map(|_| ())
    }

    #[test]
    fn a_reply_that_claims_more_than_it_holds_is_an_error_not_an_allocation() {
        // ApiVersions v3: error code 0, then a compact array of 4 294 967 294 entries, none of which follow.
        let error = open_with(&[0, 0, 0xff, 0xff, 0xff, 0xff, 0x0f]).unwrap_err();
        assert_eq!(error.code.as_deref(), Some("connect.protocol"), "{}", error.message);
        // One entry, then a tagged field that claims 4 GiB.
        let error = open_with(&[0, 0, 2, 0, 18, 0, 0, 0, 3, 1, 0, 0xff, 0xff, 0xff, 0xff, 0x0f]).unwrap_err();
        assert_eq!(error.code.as_deref(), Some("connect.protocol"), "{}", error.message);
    }

    #[test]
    fn a_reply_that_trickles_in_is_ended_by_the_deadline_and_by_a_cancel() {
        use crate::fake::{api_versions, serve, Answer};
        use kafka_protocol::messages::{ApiKey, MetadataRequest};
        let fake = serve(|seen, _| match seen.api {
            ApiKey::ApiVersions => Answer::Reply(api_versions(seen.version)),
            _ => Answer::Trickle,
        });
        let config = Config::parse(&format!("kafka://127.0.0.1:{}", fake.port)).unwrap();
        let ask = |control: &Control<'_>| {
            let never = || false;
            let mut conn = Conn::open(&config, None, "127.0.0.1", fake.port, &Control { cancelled: &never, timeout: Duration::from_secs(5) }).unwrap();
            conn.call(&MetadataRequest::default(), 9, control).unwrap_err()
        };
        let never = || false;
        let started = Instant::now();
        let error = ask(&Control { cancelled: &never, timeout: Duration::from_millis(300) });
        assert_eq!(error.code.as_deref(), Some("query.timeout"), "{}", error.message);
        let later = Instant::now() + Duration::from_millis(300);
        let cancel = move || Instant::now() >= later;
        let error = ask(&Control { cancelled: &cancel, timeout: Duration::from_secs(60) });
        assert_eq!(error.code.as_deref(), Some(engine_driver_kit::api::sql::codes::QUERY_CANCELLED), "{}", error.message);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Slow {
        /// The first handshake record comes a byte at a time, so it never completes.
        Handshake,
        /// After `ApiVersions`, the reply to the next request does the same.
        Reply,
        /// After `ApiVersions`, nothing more is read.
        Deaf,
    }

    /// A TLS broker on a local port that is slow in the way `slow` says.
    fn slow_tls(slow: Slow) -> u16 {
        use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
        use std::net::TcpListener;
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der()));
        let server = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certified.cert.der().clone()], key)
            .unwrap();
        let server = Arc::new(server);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let trickle = |socket: &mut TcpStream, bytes: &mut dyn Iterator<Item = u8>| {
            for byte in bytes {
                if socket.write_all(&[byte]).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        std::thread::spawn(move || {
            for mut socket in listener.incoming().flatten() {
                let server = Arc::clone(&server);
                std::thread::spawn(move || {
                    if slow == Slow::Handshake {
                        // A handshake record that says it is 16 KiB long.
                        let _ = socket.write_all(&[0x16, 0x03, 0x03, 0x40, 0x00]);
                        return trickle(&mut socket, &mut std::iter::repeat(0));
                    }
                    let mut session = rustls::ServerConnection::new(server).unwrap();
                    let request = |session: &mut rustls::ServerConnection, socket: &mut TcpStream| {
                        let mut stream = rustls::Stream::new(session, socket);
                        let mut size = [0u8; 4];
                        stream.read_exact(&mut size).ok()?;
                        let mut body = vec![0; u32::from_be_bytes(size) as usize];
                        stream.read_exact(&mut body).ok()?;
                        Some(i32::from_be_bytes(body[4..8].try_into().ok()?))
                    };
                    let Some(correlation) = request(&mut session, &mut socket) else { return };
                    let body = crate::fake::api_versions(3);
                    let mut reply = ((body.len() + 4) as i32).to_be_bytes().to_vec();
                    reply.extend_from_slice(&correlation.to_be_bytes());
                    reply.extend_from_slice(&body);
                    session.writer().write_all(&reply).unwrap();
                    if session.complete_io(&mut socket).is_err() {
                        return;
                    }
                    if slow == Slow::Deaf {
                        return std::thread::sleep(Duration::from_secs(60));
                    }
                    if request(&mut session, &mut socket).is_none() {
                        return;
                    }
                    // The next reply as TLS records, fed to the socket slowly.
                    session.writer().write_all(&[0; 8 * 1024]).unwrap();
                    let mut sealed = Vec::new();
                    while session.wants_write() {
                        session.write_tls(&mut sealed).unwrap();
                    }
                    trickle(&mut socket, &mut sealed.into_iter());
                });
            }
        });
        port
    }

    #[test]
    fn trickled_tls_records_are_ended_by_the_deadline_and_by_a_cancel_too() {
        use kafka_protocol::messages::MetadataRequest;
        let never = || false;
        for in_handshake in [false, true] {
            let port = slow_tls(if in_handshake { Slow::Handshake } else { Slow::Reply });
            let config = Config::parse(&format!("kafka://127.0.0.1:{port}?tls=true&tls_verify=none&connect_timeout=1")).unwrap();
            let tls = config.tls.as_ref().map(crate::tls::client_config).transpose().unwrap();
            let ask = |control: &Control<'_>| {
                let started = Instant::now();
                let error = match Conn::open(&config, tls.as_ref(), "127.0.0.1", port, &Control { cancelled: control.cancelled, timeout: control.timeout }) {
                    Ok(mut conn) => conn.call(&MetadataRequest::default(), 9, control).unwrap_err(),
                    Err(error) => error,
                };
                assert!(started.elapsed() < Duration::from_secs(5), "handshake {in_handshake}: {:?}", started.elapsed());
                error
            };
            let error = ask(&Control { cancelled: &never, timeout: Duration::from_millis(400) });
            let expected = if in_handshake { "connect.tls" } else { "query.timeout" };
            assert_eq!(error.code.as_deref(), Some(expected), "{}", error.message);
            let later = Instant::now() + Duration::from_millis(300);
            let cancel = move || Instant::now() >= later;
            let error = ask(&Control { cancelled: &cancel, timeout: Duration::from_secs(60) });
            assert_eq!(error.code.as_deref(), Some(engine_driver_kit::api::sql::codes::QUERY_CANCELLED), "{}", error.message);
        }
    }

    #[test]
    fn a_blocked_tls_write_is_ended_by_a_cancel_and_by_the_deadline() {
        use kafka_protocol::messages::produce_request::{PartitionProduceData, TopicProduceData};
        use kafka_protocol::messages::ProduceRequest;
        let port = slow_tls(Slow::Deaf);
        let config = Config::parse(&format!("kafka://127.0.0.1:{port}?tls=true&tls_verify=none")).unwrap();
        let tls = config.tls.as_ref().map(crate::tls::client_config).transpose().unwrap();
        // Far more than the socket buffers hold.
        let data = PartitionProduceData::default().with_records(Some(Bytes::from(vec![0; 64 << 20])));
        let request = ProduceRequest::default().with_topic_data(vec![TopicProduceData::default().with_partition_data(vec![data])]);
        let never = || false;
        let send = |control: &Control<'_>| {
            let mut conn = Conn::open(&config, tls.as_ref(), "127.0.0.1", port, &Control { cancelled: &never, timeout: Duration::from_secs(5) }).unwrap();
            let started = Instant::now();
            let error = conn.call(&request, 7, control).unwrap_err();
            assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
            error
        };
        let later = Instant::now() + Duration::from_millis(500);
        let cancel = move || Instant::now() >= later;
        let error = send(&Control { cancelled: &cancel, timeout: Duration::from_secs(60) });
        assert_eq!(error.code.as_deref(), Some(CHANGE_UNCONFIRMED), "{}", error.message);
        let error = send(&Control { cancelled: &never, timeout: Duration::from_millis(400) });
        assert_eq!(error.code.as_deref(), Some("query.timeout"), "{}", error.message);
        assert!(!error.retryable && is_outcome_unknown(&error), "{}", error.message);
    }

    /// Answers `ApiVersions`, then takes the next request a little at a time, hands its records over and answers it as a produce.
    fn sip(mut stream: impl Read + Write, records: &std::sync::mpsc::Sender<Bytes>) {
        use kafka_protocol::messages::{ProduceRequest, ProduceResponse};
        use kafka_protocol::protocol::Encodable;
        let request = |stream: &mut dyn Read, pause: Duration| {
            let mut size = [0u8; 4];
            stream.read_exact(&mut size).ok()?;
            let mut body = vec![0; u32::from_be_bytes(size) as usize];
            for piece in body.chunks_mut(32 * 1024) {
                stream.read_exact(piece).ok()?;
                std::thread::sleep(pause);
            }
            Some(body)
        };
        let answer = |stream: &mut dyn Write, correlation: &[u8], body: &[u8]| {
            let mut reply = ((body.len() + 4) as i32).to_be_bytes().to_vec();
            reply.extend_from_slice(correlation);
            reply.extend_from_slice(body);
            stream.write_all(&reply).and_then(|()| stream.flush()).ok()
        };
        let Some(versions) = request(&mut stream, Duration::ZERO) else { return };
        if answer(&mut stream, &versions[4..8], &crate::fake::api_versions(3)).is_none() {
            return;
        }
        let Some(frame) = request(&mut stream, Duration::from_millis(1)) else { return };
        let mut frame = Bytes::from(frame);
        let correlation = frame.slice(4..8);
        RequestHeader::decode(&mut frame, ProduceRequest::header_version(7)).unwrap();
        let mut asked = ProduceRequest::decode(&mut frame, 7).unwrap();
        assert!(frame.is_empty(), "{} bytes past the request", frame.len());
        records.send(asked.topic_data.remove(0).partition_data.remove(0).records.unwrap()).unwrap();
        let mut body = BytesMut::new();
        ProduceResponse::default().encode(&mut body, 7).unwrap();
        answer(&mut stream, &correlation, &body);
    }

    #[test]
    fn a_peer_that_reads_slowly_gets_a_large_request_byte_for_byte() {
        use kafka_protocol::messages::produce_request::{PartitionProduceData, TopicProduceData};
        use kafka_protocol::messages::ProduceRequest;
        use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
        // No four bytes repeat, so a piece sent twice or left out shows.
        let sent = Bytes::from((0..4u32 << 20).flat_map(u32::to_le_bytes).collect::<Vec<u8>>());
        let data = PartitionProduceData::default().with_records(Some(sent.clone()));
        let request = ProduceRequest::default().with_topic_data(vec![TopicProduceData::default().with_partition_data(vec![data])]);
        for encrypted in [false, true] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let (records, received) = std::sync::mpsc::channel();
            let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
            let key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der()));
            let server = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![certified.cert.der().clone()], key)
                .unwrap();
            std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                if encrypted {
                    let mut session = rustls::ServerConnection::new(Arc::new(server)).unwrap();
                    sip(rustls::Stream::new(&mut session, &mut socket), &records);
                } else {
                    sip(socket, &records);
                }
            });
            let options = if encrypted { "?tls=true&tls_verify=none" } else { "" };
            let config = Config::parse(&format!("kafka://127.0.0.1:{port}{options}")).unwrap();
            let tls = config.tls.as_ref().map(crate::tls::client_config).transpose().unwrap();
            let never = || false;
            let control = Control { cancelled: &never, timeout: Duration::from_secs(30) };
            let mut conn = Conn::open(&config, tls.as_ref(), "127.0.0.1", port, &control).unwrap();
            conn.call(&request, 7, &control).unwrap_or_else(|error| panic!("tls {encrypted}: {}", error.message));
            assert!(received.recv().unwrap() == sent, "tls {encrypted}");
        }
    }

    #[test]
    fn camel_case_becomes_snake_case() {
        assert_eq!(snake("NotLeaderOrFollower"), "not_leader_or_follower");
        assert!(snake("Unknown error code: 1000").starts_with("unknown"));
    }
}
