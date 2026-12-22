//! `FirebirdConnection` implementation for the pure rust firebird client

use bytes::{BufMut, Bytes, BytesMut};
use std::{
    collections::VecDeque,
    env,
    io::{Read, Write},
    net::{IpAddr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Duration, Instant},
};

use crate::{
    wirecrypt::*,
    blr,
    consts::{AuthPluginType, ProtocolVersion, WireOp},
    events::*,
    raw::RawValue,
    srp::*,
    util::*,
    wire::*,
    xsqlda::{
        parse_xsqlda_with_charset, xsqlda_to_blr, PrepareInfo, XSqlVar, XSQLDA_DESCRIBE_VARS,
    },
};
use rsfbclient_core::*;

#[path = "array_wire.rs"]
mod array_wire;

type RustDbHandle = DbHandle;
type RustTrHandle = TrHandle;
type RustStmtHandle = StmtHandle;

/// How many rows to request per op_fetch (round-trip); the crate originally used 1.
///
/// The server may end a batch earlier than requested (it stops after
/// MAX_PACKETS_PER_BATCH = 16 of its send buffers once at least 10 rows went
/// out), so a bigger value is a ceiling, not a promise: the rows of the whole
/// batch are buffered in memory (their blobs are not, see [`PrefetchedRow`]).
fn fetch_batch_size() -> u32 {
    200
}

/// Highest wire protocol version offered to the server (10..=19).
fn max_protocol() -> u16 {
    19
}

/// Largest blob (data + 2-byte segment framing) the server may inline with a
/// row at protocol 19+. Defaults to the protocol maximum, 65535 - the same
/// default as fbclient's `MaxInlineBlobSize`.
fn inline_blob_size() -> u32 {
    BLOB_SEGMENT_BUFFER
}

/// Blobs opened per pipelined round in `resolve_blobs`. Each open blob holds
/// a server-side segment buffer of up to `BLOB_SEGMENT_BUFFER` bytes, so this
/// bounds server memory to ~2 MiB per connection while still amortising one
/// round trip over 32 blobs.
const BLOB_OPEN_WINDOW: usize = 32;

/// Max `op_get_segment` requests in flight in one round of `resolve_blobs`
/// (~2 MiB of responses). Same depth as fast-firebird's segment pipeline.
const BLOB_SEGMENT_WINDOW: usize = 32;

/// Size of the scratch buffer for a single socket read. Batch fetch pulls many
/// rows per op_fetch, so a bigger read cuts read syscalls and, more importantly,
/// keeps rows from being split mid-response and re-parsed on the
/// incomplete-response retry path of `read_with` (wasted CPU that scales with
/// the column count).
const READ_BUFFER_LEN: usize = 64 * 1024;

/// Result of parsing ONE op_fetch_response. `T` is the decoded row: statements
/// with blob columns use `Vec<ParsedColumn>`, since fetching a blob costs extra
/// round-trips that must not be interleaved with the responses of the running
/// batch (see `fetch_batch`); blob-free statements decode straight into
/// `Vec<Column>`.
enum FetchOne<T> {
    /// A row (status=0, messages=1).
    Row(T),
    /// End of THIS batch (status=0, messages=0): the server ended the op_fetch
    /// without exhausting the cursor. Re-issuing op_fetch fetches the rest.
    BatchEnd,
    /// End of cursor (status=100). Nothing more to read.
    End,
    /// A fully consumed SQL error, after any completed rows.
    Error(FbError),
}

/// What one op_fetch_response is, decided from its framing alone (op code,
/// status and message count) before any column is decoded.
enum Framed {
    /// A row is present; `resp` is left at the start of the response body.
    Row,
    /// End of this batch: the response was consumed, no row.
    BatchEnd,
    /// End of cursor: the response was consumed, nothing more to read.
    End,
    /// A fully consumed SQL error, after any completed rows.
    Error(FbError),
}

/// Limits of what the blobs of a result may cost; `usize::MAX` is no limit.
#[derive(Debug, Clone, Copy)]
struct BlobLimits {
    /// The largest blob.
    cell: usize,
    /// All the blobs read for one executed statement.
    statement: usize,
}

impl Default for BlobLimits {
    fn default() -> Self {
        Self {
            cell: usize::MAX,
            statement: usize::MAX,
        }
    }
}

/// A blob cell waiting for its data.
struct PendingBlob {
    row: usize,
    col: usize,
    binary: bool,
    id: BlobId,
    name: Arc<str>,
}

/// A row read ahead of its caller.
enum PrefetchedRow {
    Ready(Vec<Column>),
    /// A row with blobs not read yet: only the rows a caller asks for need them, so a row that is
    /// skipped never costs its blobs.
    Parsed(Vec<ParsedColumn>),
}

/// Firebird client implemented in pure rust
pub struct RustFbClient {
    conn: Option<FirebirdWireConnection>,
    charset: Charset,
}

/// What the client asks of wire encryption (`WireCrypt` of the Firebird configuration, client side):
/// the server answers by its own setting, and refuses a pair that cannot agree (`Required` against a
/// server with `Disabled`, and the other way round).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum WireCrypt {
    /// No encryption, even if the server offers it.
    Disabled = 0,
    /// Encrypt when the server does (the default).
    #[default]
    Enabled = 1,
    /// Refuse a server that does not encrypt.
    Required = 2,
}

/// Required configuration for an attachment with the pure rust client
#[derive(Default, Clone)]
pub struct RustFbClientAttachmentConfig {
    pub host: String,
    pub port: u16,
    pub db_name: String,
    pub user: String,
    pub pass: String,
    pub role_name: Option<String>,
    /// How long the connect and the login may take (default [`CONNECT_TIMEOUT`]): the TCP connect
    /// to each address, then every read and write until the attachment is made.
    pub connect_timeout: Option<Duration>,
    /// The client's wire encryption setting (default [`WireCrypt::Enabled`]).
    pub wire_crypt: WireCrypt,
}

/// A Connection to a firebird server
pub struct FirebirdWireConnection {
    /// Connection socket
    socket: FbStream,

    /// Wire protocol version
    pub(crate) version: ProtocolVersion,

    /// Scratch buffer for a single socket read
    buff: Box<[u8]>,

    /// Bytes received from the socket but not consumed yet.
    ///
    /// The wire protocol is a byte stream with no packet framing, so one read()
    /// can return half a response or several responses at once. Whatever is left
    /// over after parsing has to survive until the next read — dropping it (as
    /// the old per-call buffer did) desynchronises the stream and every later
    /// operation reads garbage as its op code.
    pending: Bytes,

    /// Lazy responses to read
    lazy_count: u32,

    /// A reply could not be read to its end (see [`read_with`]): the stream is at an unknown place
    /// and the owner closes the connection.
    desynced: bool,

    /// What reading blobs may cost (see [`FirebirdClientSqlOps::set_blob_limits`]).
    blob_limits: BlobLimits,
    /// Bytes of blobs the statement being fetched may still read.
    blob_budget: usize,

    /// Max blob size the server may inline with rows (protocol 19+), as sent
    /// in every op_execute. 0 when the protocol or the user turned it off.
    inline_blob_size: u32,

    pub(crate) charset: Charset,

    /// AuthPlugin data for use on attach when WireCrypt = Disabled
    pub(crate) auth_plugin: Option<AuthPlugin>,
    /// Key for the srp auth
    pub(crate) srp_key: [u8; 32],

    /// Auxiliary connection the server pushes the event notifications on.
    /// Opened on the first wait, and reused afterwards: firebird keeps a single
    /// auxiliary port per attachment
    event_channel: Option<EventChannel>,

    /// Id to use for the next event registration
    next_event_id: u32,
}

/// Data to keep track about a prepared statement
pub struct StmtHandleData {
    /// Statement handle
    handle: RustStmtHandle,
    /// Output xsqlda
    xsqlda: Vec<XSqlVar>,
    /// Blr representation of the above
    blr: Bytes,
    /// Number of parameters
    param_count: usize,
    /// Rows already fetched in a batch but not yet delivered (batch fetch).
    prefetched: VecDeque<PrefetchedRow>,
    /// Cursor exhausted on the server (do not request more batches).
    cursor_eof: bool,
    fetch_error: Option<FbError>,
    /// Any output column is a blob. Blobs need a deferred round-trip to fetch, so
    /// they go through the two-phase `ParsedColumn` path. When false (the common
    /// case) fetch decodes rows straight into `Vec<Column>`, skipping the second
    /// buffer and the per-column move loop.
    has_blob: bool,
    /// How many rows' blobs the next read of blobs may cover: 1 at first, doubling up to the window
    /// of a pipelined read, so that a caller that wants a row or two (the look-ahead row of a page)
    /// does not pay the blobs of thirty more.
    blob_rows: usize,
}

impl RustFbClient {
    ///Construct a new instance of the pure rust client
    pub fn new(charset: Charset) -> Self {
        Self {
            conn: None,
            charset,
        }
    }
    /// A row read that fails with anything but an error the server reported (`FbError::Sql`: a
    /// whole reply, read to its end) leaves the stream at an unknown place: the rest of a row, or of
    /// a reply that was cut or not the one expected, is still to come, and the next call would read
    /// it as its own reply. The connection is dropped then, so that every later call fails
    /// (`err_client_not_connected`) instead of misreading the stream.
    fn drop_if_out_of_step<T>(&mut self, result: Result<T, FbError>) -> Result<T, FbError> {
        match result {
            // `with_conn` closed it already, with the same note.
            Err(error) if self.conn.is_none() => Err(error),
            // Refused after every reply was read to its end: the stream is in step.
            Err(error @ FbError::Refused(_)) => Err(error),
            Err(error) if !matches!(error, FbError::Sql { .. }) => {
                self.conn = None;
                Err(FbError::Other(format!(
                    "{error} (the connection was closed: its reply could not be read to the end)"
                )))
            }
            other => other,
        }
    }

    /// Runs `call` on the connection. A call that left the stream out of step (a reply cut, timed out
    /// or not the one expected: see [`read_with`]) closes the client, whichever operation it was, so
    /// that every later call fails with "not connected" instead of reading the rest of that reply as
    /// its own.
    fn with_conn<T>(
        &mut self,
        call: impl FnOnce(&mut FirebirdWireConnection) -> Result<T, FbError>,
    ) -> Result<T, FbError> {
        let Some(conn) = self.conn.as_mut() else {
            return err_client_not_connected();
        };
        let result = call(conn);
        self.close_if_desynced(result)
    }

    /// See [`Self::with_conn`].
    fn close_if_desynced<T>(&mut self, result: Result<T, FbError>) -> Result<T, FbError> {
        if !self.conn.as_ref().is_some_and(|conn| conn.desynced) {
            return result;
        }
        self.conn = None;
        result.map_err(|error| {
            FbError::Other(format!(
                "{error} (the connection was closed: its reply could not be read to the end)"
            ))
        })
    }

    /// Bound every read and write on the attachment's socket. See
    /// [`FirebirdClientDbOps::set_io_timeout`].
    fn bound_io(&self, timeout: Option<Duration>) -> Result<bool, FbError> {
        let Some(connection) = self.conn.as_ref() else {
            return Ok(false);
        };
        // On the stream that reads and writes, not on a clone: Windows does not carry a timeout over
        // from a duplicated handle.
        let socket = match &connection.socket {
            FbStream::Plain(socket, _) => socket,
            FbStream::Crypt(socket) => socket.socket(),
        };
        socket.set_read_timeout(timeout)?;
        socket.set_write_timeout(timeout)?;
        Ok(true)
    }

    /// The client still has its attachment: it is not before `attach_database`, and not after a
    /// reply that could not be read to the end closed it (see [`Self::drop_if_out_of_step`]).
    pub fn is_attached(&self) -> bool {
        self.conn.is_some()
    }

    /// Clone the transport handle for shutting down a disposable connection.
    pub fn clone_socket(&self) -> Result<TcpStream, FbError> {
        let connection = self.conn.as_ref().ok_or("Firebird is not attached")?;
        Ok(match &connection.socket {
            FbStream::Plain(socket, _) => socket.try_clone()?,
            FbStream::Crypt(socket) => socket.clone_socket()?,
        })
    }

    pub fn probe_attachment(&mut self, handle: &mut RustDbHandle) -> Result<(), FbError> {
        let request = info_request(
            WireOp::InfoDatabase,
            handle.0,
            &[ibase::db_info_types_isc_info_reads as u8],
        );
        self.with_conn(|connection| {
            connection.socket.write_all(&request)?;
            connection.socket.flush()?;
            connection.read_response()?;
            Ok(())
        })
    }

    /// Send Firebird's asynchronous cancellation packet without closing the attachment.
    pub fn statement_interrupt(
        &self,
    ) -> Result<Box<dyn Fn() -> Result<(), FbError> + Send>, FbError> {
        let connection = self.conn.as_ref().ok_or("Firebird is not attached")?;
        if matches!(
            connection.version,
            ProtocolVersion::V10 | ProtocolVersion::V11
        ) {
            return Err(
                "The Firebird wire protocol does not support statement cancellation".into(),
            );
        }
        let mut packet = [0; 8];
        packet[..4].copy_from_slice(&(WireOp::Cancel as u32).to_be_bytes());
        packet[4..].copy_from_slice(&ibase::fb_cancel_raise.to_be_bytes());
        Ok(match &connection.socket {
            FbStream::Plain(socket, gate) => {
                let socket = socket.try_clone()?;
                let gate = gate.clone();
                Box::new(move || {
                    // A write that is stuck holds the gate: do not wait for it for ever (the caller
                    // has the monitoring tables or the socket to cut as a way out).
                    let _guard = lock_within(&gate, WRITER_LOCK_WAIT)?;
                    (&socket).write_all(&packet)?;
                    Ok(())
                })
            }
            FbStream::Crypt(socket) => {
                let send = socket.cancellation_sender(packet)?;
                Box::new(move || Ok(send()?))
            }
        })
    }
}

impl FirebirdClientDbOps for RustFbClient {
    type DbHandle = RustDbHandle;
    type AttachmentConfig = RustFbClientAttachmentConfig;

    fn set_io_timeout(&mut self, timeout: Option<Duration>) -> Result<bool, FbError> {
        self.bound_io(timeout)
    }

    fn attach_database(
        &mut self,
        config: &Self::AttachmentConfig,
        dialect: Dialect,
        no_db_triggers: bool,
    ) -> Result<RustDbHandle, FbError> {
        let host = config.host.as_str();
        let port = config.port;
        let db_name = config.db_name.as_str();
        let user = config.user.as_str();
        let pass = config.pass.as_str();
        let role = match &config.role_name {
            Some(ro) => Some(ro.as_str()),
            None => None,
        };

        // Take the existing connection, or connects
        let mut pending_login = None;
        let mut conn = match self.conn.take() {
            Some(conn) => conn,
            None => {
                let (conn, login) = FirebirdWireConnection::connect(
                    host,
                    port,
                    db_name,
                    user,
                    pass,
                    self.charset.clone(),
                    config.connect_timeout.unwrap_or(CONNECT_TIMEOUT),
                    config.wire_crypt,
                )?;
                pending_login = Some(login);
                conn
            }
        };

        let attach_result =
            conn.attach_database(db_name, user, pass, role, dialect, no_db_triggers);
        let attach_result = match pending_login {
            Some(login) => login.finish(attach_result),
            None => attach_result,
        };

        // Put the connection back
        self.conn.replace(conn);
        // Attached (or refused): the login limit ends, later waits are as long as a statement takes.
        let _ = self.bound_io(None);

        self.close_if_desynced(attach_result)
    }

    fn detach_database(&mut self, db_handle: &mut RustDbHandle) -> Result<(), FbError> {
        self.with_conn(|conn| conn.detach_database(db_handle))
    }

    fn drop_database(&mut self, db_handle: &mut RustDbHandle) -> Result<(), FbError> {
        self.with_conn(|conn| conn.drop_database(db_handle))
    }

    fn create_database(
        &mut self,
        config: &Self::AttachmentConfig,
        page_size: Option<u32>,
        dialect: Dialect,
    ) -> Result<RustDbHandle, FbError> {
        let host = config.host.as_str();
        let port = config.port;
        let db_name = config.db_name.as_str();
        let user = config.user.as_str();
        let pass = config.pass.as_str();
        let role = match &config.role_name {
            Some(ro) => Some(ro.as_str()),
            None => None,
        };

        // Take the existing connection, or connects
        let mut pending_login = None;
        let mut conn = match self.conn.take() {
            Some(conn) => conn,
            None => {
                let (conn, login) = FirebirdWireConnection::connect(
                    host,
                    port,
                    db_name,
                    user,
                    pass,
                    self.charset.clone(),
                    config.connect_timeout.unwrap_or(CONNECT_TIMEOUT),
                    config.wire_crypt,
                )?;
                pending_login = Some(login);
                conn
            }
        };

        let attach_result = conn.create_database(db_name, user, pass, page_size, role, dialect);
        let attach_result = match pending_login {
            Some(login) => login.finish(attach_result),
            None => attach_result,
        };

        // Put the connection back
        self.conn.replace(conn);
        // Attached (or refused): the login limit ends, later waits are as long as a statement takes.
        let _ = self.bound_io(None);

        self.close_if_desynced(attach_result)
    }
}

impl FirebirdClientSqlOps for RustFbClient {
    type DbHandle = RustDbHandle;
    type TrHandle = RustTrHandle;
    type StmtHandle = StmtHandleData;

    fn read_array(
        &mut self,
        _db: &mut Self::DbHandle,
        tr: &mut Self::TrHandle,
        id: ArrayId,
        slice: &ArraySlice,
    ) -> Result<Vec<u8>, FbError> {
        let packet = array_wire::request(WireOp::GetSlice, tr.0, id, slice, &[])?;
        self.with_conn(|conn| {
            conn.socket.write_all(&packet)?;
            conn.socket.flush()?;
            read_with(
                &mut conn.socket,
                &mut conn.buff,
                &mut conn.pending,
                &mut conn.lazy_count,
                &mut conn.desynced,
                |resp, lazy| array_wire::response(resp, lazy, slice),
            )
        })
    }

    fn put_array(
        &mut self,
        _db: &mut Self::DbHandle,
        tr: &mut Self::TrHandle,
        temporary: ArrayId,
        slice: &ArraySlice,
        values: &[u8],
    ) -> Result<ArrayId, FbError> {
        slice.validate(values)?;
        let packet = array_wire::request(WireOp::PutSlice, tr.0, temporary, slice, values)?;
        self.with_conn(|conn| {
            conn.socket.write_all(&packet)?;
            conn.socket.flush()?;
            conn.read_response()
                .map(|response| ArrayId::from_u64(response.object_id))
        })
    }

    fn read_integer_array(
        &mut self,
        _db: &mut Self::DbHandle,
        tr: &mut Self::TrHandle,
        id: ArrayId,
        slice: &IntegerArraySlice,
    ) -> Result<Vec<i32>, FbError> {
        let packet = integer_slice_request(WireOp::GetSlice, tr.0, id, slice, &[]);
        // An invalid payload has no safe frame boundary for subsequent commands: `with_conn` closes.
        self.with_conn(|conn| {
            conn.socket.write_all(&packet)?;
            conn.socket.flush()?;
            read_with(
                &mut conn.socket,
                &mut conn.buff,
                &mut conn.pending,
                &mut conn.lazy_count,
                &mut conn.desynced,
                |resp, lazy| parse_integer_slice_response(resp, lazy, slice),
            )
        })
    }

    fn put_integer_array(
        &mut self,
        _db: &mut Self::DbHandle,
        tr: &mut Self::TrHandle,
        temporary: ArrayId,
        slice: &IntegerArraySlice,
        values: &[i32],
    ) -> Result<ArrayId, FbError> {
        if values.len() != slice.count() {
            return Err("The INTEGER array element count does not match its bounds".into());
        }
        let packet = integer_slice_request(WireOp::PutSlice, tr.0, temporary, slice, values);
        self.with_conn(|conn| {
            conn.socket.write_all(&packet)?;
            conn.socket.flush()?;
            conn.read_response()
                .map(|response| ArrayId::from_u64(response.object_id))
        })
    }

    fn begin_transaction(
        &mut self,
        db_handle: &mut Self::DbHandle,
        confs: TransactionConfiguration,
    ) -> Result<Self::TrHandle, FbError> {
        self.with_conn(|conn| conn.begin_transaction(db_handle, confs))
    }

    fn transaction_operation(
        &mut self,
        tr_handle: &mut Self::TrHandle,
        op: TrOp,
    ) -> Result<(), FbError> {
        self.with_conn(|conn| conn.transaction_operation(tr_handle, op))
    }

    fn exec_immediate(
        &mut self,
        _db_handle: &mut Self::DbHandle,
        tr_handle: &mut Self::TrHandle,
        dialect: Dialect,
        sql: &str,
    ) -> Result<(), FbError> {
        self.with_conn(|conn| conn.exec_immediate(tr_handle, dialect, sql))
    }

    fn prepare_statement(
        &mut self,
        db_handle: &mut Self::DbHandle,
        tr_handle: &mut Self::TrHandle,
        dialect: Dialect,
        sql: &str,
    ) -> Result<(StmtType, Self::StmtHandle), FbError> {
        self.with_conn(|conn| conn.prepare_statement(db_handle, tr_handle, dialect, sql))
    }

    fn output_column_names(&self, stmt_handle: &Self::StmtHandle) -> Vec<String> {
        stmt_handle
            .xsqlda
            .iter()
            .map(|column| column.alias_name.to_string())
            .collect()
    }

    fn encode_text(&self, value: &str) -> Result<Vec<u8>, FbError> {
        self.conn
            .as_ref()
            .ok_or_else(|| FbError::from("Client not connected"))?
            .charset
            .encode(value)
            .map(|v| v.into_owned())
    }

    fn statement_descriptors(
        &mut self,
        statement: &mut Self::StmtHandle,
    ) -> Result<
        (
            Vec<rsfbclient_core::ParameterDesc>,
            Vec<rsfbclient_core::ColumnDesc>,
        ),
        FbError,
    > {
        self.with_conn(|conn| {
            let charset = conn.charset.clone();
            rsfbclient_core::read_statement_descriptors(&charset, |request| {
                conn.socket
                    .write_all(&info_sql(statement.handle.0, request))?;
                conn.socket.flush()?;
                Ok(conn.read_response()?.data.to_vec())
            })
        })
    }

    fn info_sql(&mut self, statement: &mut Self::StmtHandle, items: &[u8]) -> Result<Vec<u8>, FbError> {
        self.with_conn(|conn| {
            conn.socket.write_all(&info_sql(statement.handle.0, items))?;
            conn.socket.flush()?;
            Ok(conn.read_response()?.data.to_vec())
        })
    }

    fn free_statement(
        &mut self,
        stmt_handle: &mut Self::StmtHandle,
        op: FreeStmtOp,
    ) -> Result<(), FbError> {
        self.with_conn(|conn| conn.free_statement(stmt_handle, op))
    }

    fn execute(
        &mut self,
        _db_handle: &mut Self::DbHandle,
        tr_handle: &mut Self::TrHandle,
        stmt_handle: &mut Self::StmtHandle,
        params: Vec<SqlType>,
    ) -> Result<usize, FbError> {
        self.with_conn(|conn| conn.execute(tr_handle, stmt_handle, &params))
    }

    fn execute_cursor(
        &mut self,
        _db_handle: &mut Self::DbHandle,
        tr_handle: &mut Self::TrHandle,
        stmt_handle: &mut Self::StmtHandle,
        params: Vec<SqlType>,
    ) -> Result<(), FbError> {
        self.with_conn(|conn| conn.execute_cursor(tr_handle, stmt_handle, &params))
    }

    fn execute2(
        &mut self,
        _db_handle: &mut Self::DbHandle,
        tr_handle: &mut Self::TrHandle,
        stmt_handle: &mut Self::StmtHandle,
        params: Vec<SqlType>,
    ) -> Result<Vec<Column>, FbError> {
        let result = self.with_conn(|conn| conn.execute2(tr_handle, stmt_handle, &params));
        self.drop_if_out_of_step(result)
    }

    fn fetch(
        &mut self,
        _db_handle: &mut Self::DbHandle,
        tr_handle: &mut Self::TrHandle,
        stmt_handle: &mut Self::StmtHandle,
    ) -> Result<Option<Vec<Column>>, FbError> {
        let result = self.with_conn(|conn| conn.fetch(tr_handle, stmt_handle));
        self.drop_if_out_of_step(result)
    }

    fn skip_rows(
        &mut self,
        _db_handle: &mut Self::DbHandle,
        tr_handle: &mut Self::TrHandle,
        stmt_handle: &mut Self::StmtHandle,
        count: u64,
    ) -> Result<u64, FbError> {
        let result = self.with_conn(|conn| conn.skip_rows(tr_handle, stmt_handle, count));
        self.drop_if_out_of_step(result)
    }

    fn set_blob_limits(&mut self, cell: usize, statement: usize) {
        if let Some(conn) = self.conn.as_mut() {
            conn.blob_limits = BlobLimits { cell, statement };
        }
    }
}

impl FirebirdClientDbEvents for RustFbClient {
    fn wait_for_event(
        &mut self,
        db_handle: &mut Self::DbHandle,
        name: String,
    ) -> Result<(), FbError> {
        self.with_conn(|conn| conn.wait_for_event(db_handle, &name))
    }
}

fn err_client_not_connected<T>() -> Result<T, FbError> {
    Err("Client not connected to the server (not attached yet, or closed after a reply that could not be read): call `attach_database` to connect".into())
}

impl StmtHandleData {
    /// Whether any output column is a blob. Raw streaming
    /// ([`RustFbClient::stream_raw`]) requires this to be false.
    pub fn has_blob(&self) -> bool {
        self.has_blob
    }
}

impl RustFbClient {
    /// Streaming fetch with no per-row allocation: each row is decoded straight
    /// into a reusable `Vec<RawValue>` (text borrows the read buffer, so there is
    /// no `Vec<Column>` and no `String` per row) and handed to `visit`. The
    /// statement must be blob-free (see [`StmtHandleData::has_blob`]).
    pub fn stream_raw<V>(
        &mut self,
        stmt_handle: &mut StmtHandleData,
        visit: V,
    ) -> Result<(), FbError>
    where
        V: FnMut(&[RawValue]) -> Result<(), FbError>,
    {
        let result = self.with_conn(|conn| conn.stream_raw(stmt_handle, visit));
        self.drop_if_out_of_step(result)
    }
}

impl FirebirdWireConnection {
    /// Start a connection to the firebird server
    pub fn connect(
        host: &str,
        port: u16,
        db_name: &str,
        user: &str,
        pass: &str,
        charset: Charset,
        connect_timeout: Duration,
        wire_crypt: WireCrypt,
    ) -> Result<(Self, LoginDeadline), FbError> {
        // One deadline for the lookup of the name, the TCP connect, the login and the attach
        // (`LoginDeadline::finish`): each step gets what the ones before it left.
        let deadline = Instant::now() + connect_timeout;
        let socket = connect_tcp_until(host, port, deadline)?;
        let login = LoginDeadline::start(&socket, deadline)?;
        match Self::log_in(
            socket,
            db_name,
            user,
            pass,
            charset,
            connect_timeout,
            wire_crypt,
        ) {
            Ok(connection) => Ok((connection, login)),
            Err(error) => Err(login.explain(error)),
        }
    }

    /// The login on a connected socket: the protocol, the authentication and the wire encryption.
    fn log_in(
        socket: TcpStream,
        db_name: &str,
        user: &str,
        pass: &str,
        charset: Charset,
        connect_timeout: Duration,
        wire_crypt: WireCrypt,
    ) -> Result<Self, FbError> {
        // The login is bounded too: a server that takes the socket and never answers must not
        // hold the caller. `RustFbClient::attach_database` lifts the limit once attached.
        socket.set_read_timeout(Some(connect_timeout))?;
        socket.set_write_timeout(Some(connect_timeout))?;
        // The wire protocol is request/response with small writes, so Nagle has
        // nothing to coalesce and every statement waits out a delayed ACK
        // (~40ms). Measured against Firebird 2.5: SELECT 1 FROM RDB$DATABASE
        // 44ms -> 0.2ms, a 1000-row select 107ms -> 5.7ms.
        let _ = socket.set_nodelay(true);

        // normalize user
        let user = &normalize_user(user);

        // System username
        let username =
            env::var("USER").unwrap_or_else(|_| env::var("USERNAME").unwrap_or_default());
        let hostname = socket
            .local_addr()
            .map(|addr| addr.to_string())
            .unwrap_or_default();

        let mut socket = FbStream::plain(socket);

        // Random key for the srp
        let mut srp_key = [0u8; 32];
        getrandom::fill(&mut srp_key).map_err(|e| format!("no random bytes for the login: {e}"))?;

        let req = connect(
            db_name,
            user,
            &username,
            &hostname,
            &srp_key,
            max_protocol(),
            wire_crypt,
        );
        socket.write_all(&req)?;
        socket.flush()?;

        let mut buff = vec![0; READ_BUFFER_LEN].into_boxed_slice();
        let mut pending = Bytes::new();

        let ConnectionResponse {
            version,
            mut auth_plugin,
            continue_auth,
        } = read_with(&mut socket, &mut buff, &mut pending, &mut 0, &mut false, |resp, _| {
            parse_accept(resp)
        })?;

        // An `op_accept_data` without the salt and key of the server (Firebird 3 without wire
        // encryption) has no login to continue here: it is run in the reply to the attach, see
        // `read_attach_response` (an `op_cont_auth` now would be refused as unavailable).
        if let Some(auth_plugin) = auth_plugin
            .as_mut()
            .filter(|plugin| continue_auth || plugin.data.is_some())
        {
            loop {
                match auth_plugin.kind {
                    plugin @ AuthPluginType::Srp => {
                        let srp = SrpClient::<sha1::Sha1>::new(&srp_key, &SRP_GROUP);

                        if let Some(data) = auth_plugin.data.clone() {
                            if continue_auth {
                                // Continue autentication if needed
                                socket = srp_auth(
                                    socket,
                                    &mut buff,
                                    &mut pending,
                                    srp,
                                    plugin,
                                    user,
                                    pass,
                                    &data,
                                )?;
                            }

                            // Authentication Ok
                            break;
                        } else {
                            // Server requested a different authentication method than the client specified
                            // in the initial connection

                            socket.write_all(&cont_auth(
                                hex::encode(srp.get_a_pub()).as_bytes(),
                                plugin,
                                AuthPluginType::plugin_list(),
                                &[],
                            ))?;
                            socket.flush()?;

                            *auth_plugin = read_with(
                                &mut socket,
                                &mut buff,
                                &mut pending,
                                &mut 0,
                                &mut false,
                                |resp, _| parse_cont_auth(resp),
                            )?;
                        }
                    }
                    plugin @ AuthPluginType::Srp256 => {
                        let srp = SrpClient::<sha2::Sha256>::new(&srp_key, &SRP_GROUP);

                        if let Some(data) = auth_plugin.data.clone() {
                            if continue_auth {
                                // Continue autentication if needed
                                socket = srp_auth(
                                    socket,
                                    &mut buff,
                                    &mut pending,
                                    srp,
                                    plugin,
                                    user,
                                    pass,
                                    &data,
                                )?;
                            }

                            // Authentication Ok
                            break;
                        } else {
                            // Server requested a different authentication method than the client specified
                            // in the initial connection

                            socket.write_all(&cont_auth(
                                hex::encode(srp.get_a_pub()).as_bytes(),
                                plugin,
                                AuthPluginType::plugin_list(),
                                &[],
                            ))?;
                            socket.flush()?;

                            *auth_plugin = read_with(
                                &mut socket,
                                &mut buff,
                                &mut pending,
                                &mut 0,
                                &mut false,
                                |resp, _| parse_cont_auth(resp),
                            )?;
                        }
                    }
                }
            }
        }

        // `Required` is the client's own demand, not only a hint to the server: a peer that answers
        // `op_accept` or `op_accept_data` (authenticated, or login deferred to the attach) never
        // reaches the encryption switch above, and would otherwise carry the whole session in clear text.
        if wire_crypt == WireCrypt::Required && !matches!(socket, FbStream::Crypt(_)) {
            return Err(FbError::Other(
                "wire encryption is required (wire_crypt=required) but the server did not set it up; \
                 the connection was refused rather than used unencrypted"
                    .into(),
            ));
        }

        // Inline blobs exist from protocol 19 on; an older server would reject
        // the extra op_execute field, so the size is only announced there.
        let inline_blob_size = if version >= ProtocolVersion::V19 {
            inline_blob_size()
        } else {
            0
        };

        Ok(Self {
            socket,
            version,
            buff,
            pending,
            lazy_count: 0,
            desynced: false,
            blob_limits: BlobLimits::default(),
            blob_budget: usize::MAX,
            inline_blob_size,
            charset,
            auth_plugin: if continue_auth {
                // Already authenticated
                None
            } else {
                // Needs to authenticate in attach
                auth_plugin
            },
            srp_key,
            event_channel: None,
            next_event_id: 1,
        })
    }

    /// Create the database and attach, returning a database handle
    pub fn create_database(
        &mut self,
        db_name: &str,
        user: &str,
        pass: &str,
        page_size: Option<u32>,
        role_name: Option<&str>,
        dialect: Dialect,
    ) -> Result<DbHandle, FbError> {
        let user = &normalize_user(user);
        self.socket.write_all(&create(
            db_name,
            user,
            pass,
            self.version,
            self.charset.clone(),
            page_size,
            role_name,
            dialect,
            self.auth_plugin.as_ref(),
            &self.srp_key,
        )?)?;
        self.socket.flush()?;

        let resp = self.read_attach_response(user, pass)?;

        Ok(DbHandle(resp.handle))
    }

    /// Connect to a database, returning a database handle
    pub fn attach_database(
        &mut self,
        db_name: &str,
        user: &str,
        pass: &str,
        role_name: Option<&str>,
        dialect: Dialect,
        no_db_triggers: bool,
    ) -> Result<DbHandle, FbError> {
        let user = &normalize_user(user);
        self.socket.write_all(&attach(
            db_name,
            user,
            pass,
            self.version,
            self.charset.clone(),
            role_name,
            dialect,
            no_db_triggers,
            self.auth_plugin.as_ref(),
            &self.srp_key,
        )?)?;
        self.socket.flush()?;

        let resp = self.read_attach_response(user, pass)?;

        Ok(DbHandle(resp.handle))
    }

    /// Disconnect from the database
    pub fn detach_database(&mut self, db_handle: &mut DbHandle) -> Result<(), FbError> {
        // The server drops the auxiliary port along with the attachment
        self.close_event_channel();

        self.socket.write_all(&detach(db_handle.0))?;
        self.socket.flush()?;

        self.read_response()?;

        Ok(())
    }

    /// Drop the database
    pub fn drop_database(&mut self, db_handle: &mut DbHandle) -> Result<(), FbError> {
        // The server drops the auxiliary port along with the attachment
        self.close_event_channel();

        self.socket.write_all(&drop_database(db_handle.0))?;
        self.socket.flush()?;

        self.read_response()?;

        Ok(())
    }

    /// Wait until `name` is posted on the database.
    ///
    /// Blocks the connection: the notification arrives on the auxiliary
    /// channel, but registering the interest and acknowledging it both happen
    /// on this connection.
    pub fn wait_for_event(&mut self, db_handle: &mut DbHandle, name: &str) -> Result<(), FbError> {
        let name = normalize_event_name(name)?;

        self.open_event_channel(db_handle)?;

        // Firebird considers an interest satisfied as soon as the counter it
        // holds for the event has reached the counter of the registration, so
        // registering with a counter of zero always fires straight away. That
        // first notification carries the current counter and is a
        // synchronization, not an event. The native client has to do the very
        // same thing, hence its two `isc_wait_for_event` calls.
        let event_id = self.new_event_id();
        let counters = self.que_events(db_handle, name, 0, event_id)?;
        let posted = event_count(&counters, name)?;

        // Now that the current counter is known, register again: this time the
        // server only answers once the event is really posted
        let event_id = self.new_event_id();
        self.que_events(db_handle, name, posted, event_id)?;

        Ok(())
    }

    /// Allocate the id of a new event registration.
    ///
    /// Every registration gets its own id, so the notification of a previous
    /// one can never be taken for the one being waited on. Zero is skipped:
    /// firebird uses it to mark a registration as already handled.
    fn new_event_id(&mut self) -> u32 {
        let event_id = self.next_event_id;

        self.next_event_id = self.next_event_id.wrapping_add(1).max(1);

        event_id
    }

    /// Register an interest in `name` and block until the server notifies it.
    ///
    /// Returns the occurrence counters of the notification.
    fn que_events(
        &mut self,
        db_handle: &mut DbHandle,
        name: &str,
        count: u32,
        event_id: u32,
    ) -> Result<Vec<(String, u32)>, FbError> {
        // Encoded with the charset of the connection, like every other string
        // this connection sends
        let epb = event_block(&self.charset, [(name, count)])?;

        self.socket
            .write_all(&que_events(db_handle.0, &epb, event_id))?;
        self.socket.flush()?;

        // The registration is acknowledged here, the notification itself comes
        // later on the auxiliary channel
        self.read_response()?;

        let channel = match self.event_channel.as_mut() {
            Some(channel) => channel,
            None => return Err(FbError::from("The event channel was closed")),
        };

        match channel.recv_event(event_id) {
            Ok(counters) => Ok(counters),

            Err(err) => {
                // The notification will never arrive, so release the
                // registration the server is still holding. Best effort: the
                // whole connection may be gone.
                self.event_channel = None;
                self.cancel_events(db_handle, event_id).ok();

                Err(err)
            }
        }
    }

    /// Cancel a pending event registration
    fn cancel_events(&mut self, db_handle: &mut DbHandle, event_id: u32) -> Result<(), FbError> {
        self.socket
            .write_all(&cancel_events(db_handle.0, event_id))?;
        self.socket.flush()?;

        self.read_response()?;

        Ok(())
    }

    /// Open the auxiliary connection the event notifications are pushed on, if
    /// it is not already open for this database handle
    fn open_event_channel(&mut self, db_handle: &mut DbHandle) -> Result<(), FbError> {
        if matches!(&self.event_channel, Some(channel) if channel.db_handle() == db_handle.0) {
            return Ok(());
        }
        self.event_channel = None;

        self.socket.write_all(&connect_request(db_handle.0))?;
        self.socket.flush()?;

        let resp = self.read_response()?;
        let port = parse_aux_port(&resp.data)?;

        // The server is listening by the time it answered, so connect now: it
        // gives up on the auxiliary port after `ConnectionTimeout` seconds
        let peer = self.socket.peer_addr()?;
        self.event_channel = Some(EventChannel::open(
            db_handle.0,
            self.charset.clone(),
            peer,
            port,
        )?);

        Ok(())
    }

    /// Close the auxiliary event connection, if any
    fn close_event_channel(&mut self) {
        self.event_channel = None;
    }

    /// Start a new transaction, with the specified transaction parameter buffer
    pub fn begin_transaction(
        &mut self,
        db_handle: &mut DbHandle,
        confs: TransactionConfiguration,
    ) -> Result<TrHandle, FbError> {
        let mut tpb = vec![
            ibase::isc_tpb_version3 as u8,
            confs.isolation.into(),
            confs.data_access as u8,
            confs.lock_resolution.into(),
        ];
        if let TrLockResolution::Wait(Some(time)) = confs.lock_resolution {
            tpb.push(ibase::isc_tpb_lock_timeout as u8);
            tpb.push(4 as u8);
            tpb.extend_from_slice(&time.to_le_bytes());
        }

        if let TrIsolationLevel::ReadCommited(rec) = confs.isolation {
            tpb.push(rec as u8);
        }

        self.socket.write_all(&transaction(db_handle.0, &tpb))?;
        self.socket.flush()?;

        let resp = self.read_response()?;

        Ok(TrHandle(resp.handle))
    }

    /// Commit / Rollback a transaction
    pub fn transaction_operation(
        &mut self,
        tr_handle: &mut TrHandle,
        op: TrOp,
    ) -> Result<(), FbError> {
        self.socket
            .write_all(&transaction_operation(tr_handle.0, op))?;
        self.socket.flush()?;

        self.read_response()?;

        Ok(())
    }

    /// Execute a sql immediately, without returning rows
    pub fn exec_immediate(
        &mut self,
        tr_handle: &mut TrHandle,
        dialect: Dialect,
        sql: &str,
    ) -> Result<(), FbError> {
        self.socket.write_all(&exec_immediate(
            tr_handle.0,
            dialect as u32,
            sql,
            &self.charset,
        )?)?;
        self.socket.flush()?;

        self.read_response()?;

        Ok(())
    }

    /// Alloc and prepare a statement
    ///
    /// Returns the statement type, handle and xsqlda describing the columns
    pub fn prepare_statement(
        &mut self,
        db_handle: &mut DbHandle,
        tr_handle: &mut TrHandle,
        dialect: Dialect,
        sql: &str,
    ) -> Result<(StmtType, StmtHandleData), FbError> {
        // Alloc statement
        self.socket.write_all(&allocate_statement(db_handle.0))?;
        // Prepare statement
        self.socket.write_all(&prepare_statement(
            tr_handle.0,
            u32::MAX,
            dialect as u32,
            sql,
            &self.charset,
        )?)?;
        self.socket.flush()?;

        // Both responses (alloc + prepare) come back in one go. The prepare one
        // carries the xsqlda and is easily larger than a single read for a wide
        // table, so it has to be read until it is complete.
        let (stmt_handle, mut prepare_data) = read_with(
            &mut self.socket,
            &mut self.buff,
            &mut self.pending,
            &mut self.lazy_count,
            &mut self.desynced,
            |resp, lazy_count| {
                // Alloc resp
                let op_code = skip_lazy_responses(resp, lazy_count)?;
                if op_code != WireOp::Response as u32 {
                    return err_conn_rejected(op_code);
                }
                let stmt_handle = StmtHandle(parse_response(resp)?.handle);

                // Prepare resp
                let op_code = next_op_code(resp)?;
                if op_code != WireOp::Response as u32 {
                    return err_conn_rejected(op_code);
                }

                Ok((stmt_handle, parse_response(resp)?.data))
            },
        )?;

        // Parsed outside the retry above: `data` is length-delimited inside the
        // response, so it is complete by construction here, and parse_xsqlda
        // appends to `xsqlda` — retrying it would duplicate columns.
        let mut xsqlda = Vec::new();

        let PrepareInfo {
            stmt_type,
            mut param_count,
            mut truncated,
        } = parse_xsqlda_with_charset(&mut prepare_data, &mut xsqlda, &self.charset)?;

        while truncated {
            // Get more info on the types
            let next_index = (xsqlda.len() as u16).to_le_bytes();

            self.socket.write_all(&info_sql(
                stmt_handle.0,
                &[
                    &[
                        ibase::isc_info_sql_sqlda_start as u8, // Describe a xsqlda
                        2,
                        next_index[0], // Index, first byte
                        next_index[1], // Index, second byte
                    ],
                    &XSQLDA_DESCRIBE_VARS[..], // Data to be returned
                ]
                .concat(),
            ))?;
            self.socket.flush()?;

            let mut data = self.read_response()?.data;

            let parse_resp = parse_xsqlda_with_charset(&mut data, &mut xsqlda, &self.charset)?;
            truncated = parse_resp.truncated;
            param_count = parse_resp.param_count;
        }

        // Coerce the output columns and transform to blr
        for var in xsqlda.iter_mut() {
            var.coerce()?;
        }
        let blr = xsqlda_to_blr(&xsqlda)?;
        let has_blob = xsqlda
            .iter()
            .any(|var| var.sqltype as u32 & !1 == ibase::SQL_BLOB);

        Ok((
            stmt_type,
            StmtHandleData {
                handle: stmt_handle,
                xsqlda,
                blr,
                param_count,
                prefetched: VecDeque::new(),
                cursor_eof: false,
                fetch_error: None,
                has_blob,
                blob_rows: 1,
            },
        ))
    }

    /// Closes or drops a statement
    pub fn free_statement(
        &mut self,
        stmt_handle: &mut StmtHandleData,
        op: FreeStmtOp,
    ) -> Result<(), FbError> {
        stmt_handle.prefetched.clear();
        stmt_handle.fetch_error = None;
        stmt_handle.cursor_eof = false;
        self.socket
            .write_all(&free_statement(stmt_handle.handle.0, op))?;
        // Obs.: Lazy response

        self.lazy_count += 1;

        Ok(())
    }

    /// Execute the prepared statement with parameters
    pub fn execute_cursor(
        &mut self,
        tr_handle: &mut TrHandle,
        stmt_handle: &mut StmtHandleData,
        params: &[SqlType],
    ) -> Result<(), FbError> {
        if params.len() != stmt_handle.param_count {
            return Err(format!(
                "Tried to execute a statement that has {} parameters while providing {}",
                stmt_handle.param_count,
                params.len()
            )
            .into());
        }

        // Reopen the cursor: drop prefetched rows and the batch-fetch EOF flag
        // from the previous execution. Without this, re-executing the same
        // statement would inherit cursor_eof=true and fetch nothing.
        self.blob_budget = self.blob_limits.statement;
        stmt_handle.blob_rows = 1;
        stmt_handle.prefetched.clear();
        stmt_handle.fetch_error = None;
        stmt_handle.cursor_eof = false;

        // Execute
        let params = blr::params_to_blr(self, tr_handle, params)?;

        self.socket.write_all(&execute(
            tr_handle.0,
            stmt_handle.handle.0,
            &params.blr,
            &params.values,
            self.version,
            self.inline_blob_size,
        ))?;
        self.socket.flush()?;

        self.read_response()?;

        Ok(())
    }

    /// Execute and request the affected-row count for non-cursor callers.
    pub fn execute(
        &mut self,
        tr_handle: &mut TrHandle,
        stmt_handle: &mut StmtHandleData,
        params: &[SqlType],
    ) -> Result<usize, FbError> {
        self.execute_cursor(tr_handle, stmt_handle, params)?;

        // Get affected rows
        self.socket.write_all(&info_sql(
            stmt_handle.handle.0,
            &[ibase::isc_info_sql_records as u8], // Request affected rows,
        ))?;
        self.socket.flush()?;

        let mut data = self.read_response()?.data;

        parse_info_sql_affected_rows(&mut data)
    }

    /// Execute the prepared statement with parameters, returning data
    pub fn execute2(
        &mut self,
        tr_handle: &mut TrHandle,
        stmt_handle: &mut StmtHandleData,
        params: &[SqlType],
    ) -> Result<Vec<Column>, FbError> {
        if params.len() != stmt_handle.param_count {
            return Err(format!(
                "Tried to execute a statement that has {} parameters while providing {}",
                stmt_handle.param_count,
                params.len()
            )
            .into());
        }

        // Reopen the cursor (same reason as execute): reset the batch-fetch
        // state from the previous execution.
        self.blob_budget = self.blob_limits.statement;
        stmt_handle.blob_rows = 1;
        stmt_handle.prefetched.clear();
        stmt_handle.fetch_error = None;
        stmt_handle.cursor_eof = false;

        let params = blr::params_to_blr(self, tr_handle, params)?;

        self.socket.write_all(&execute2(
            tr_handle.0,
            stmt_handle.handle.0,
            &params.blr,
            &params.values,
            &stmt_handle.blr,
            self.version,
            self.inline_blob_size,
        ))?;
        self.socket.flush()?;

        let version = self.version;
        let charset = self.charset.clone();
        let xsqlda = &stmt_handle.xsqlda;

        let parsed_cols = read_with(
            &mut self.socket,
            &mut self.buff,
            &mut self.pending,
            &mut self.lazy_count,
            &mut self.desynced,
            |resp, lazy_count| parse_execute2_response(resp, lazy_count, xsqlda, version, &charset),
        )?;

        // Only now, with the response above fully consumed, is it safe to run the
        // extra round-trips a blob column needs: issuing them earlier would read
        // the blob replies from behind the still-unparsed bytes of this response.
        let mut rows = self.resolve_blobs(tr_handle, vec![parsed_cols])?;

        Ok(rows.pop().unwrap_or_default())
    }

    /// Fetch ONE row. Served from a buffer filled in batches: when the buffer
    /// empties, a single op_fetch requests `fetch_batch_size()` rows in one
    /// round-trip (it used to be one row per round-trip). Streaming is
    /// preserved - rows come out one at a time, memory bounded to one batch. The blobs of a row
    /// are read when the row is asked for, a window of them at a time.
    pub fn fetch(
        &mut self,
        tr_handle: &mut TrHandle,
        stmt_handle: &mut StmtHandleData,
    ) -> Result<Option<Vec<Column>>, FbError> {
        let count = fetch_batch_size();
        let mut empty_batches = 0u32;
        loop {
            match stmt_handle.prefetched.front() {
                Some(PrefetchedRow::Ready(_)) => {
                    if let Some(PrefetchedRow::Ready(row)) = stmt_handle.prefetched.pop_front() {
                        return Ok(Some(row));
                    }
                }
                Some(PrefetchedRow::Parsed(_)) => {
                    self.resolve_prefetched(tr_handle, stmt_handle)?;
                    continue;
                }
                None => {}
            }
            if let Some(error) = stmt_handle.fetch_error.take() {
                return Err(error);
            }
            if stmt_handle.cursor_eof {
                return Ok(None);
            }
            self.fetch_batch(tr_handle, stmt_handle, count)?;
            empty_batches += 1;
            if empty_batches > 1000 {
                return Err("fetch: too many empty batches without end of cursor".into());
            }
        }
    }

    /// Passes over up to `count` rows without reading their blobs. Returns how many it passed:
    /// fewer than `count` when the cursor ended.
    pub fn skip_rows(
        &mut self,
        tr_handle: &mut TrHandle,
        stmt_handle: &mut StmtHandleData,
        count: u64,
    ) -> Result<u64, FbError> {
        let batch = fetch_batch_size();
        let mut skipped = 0u64;
        let mut empty_batches = 0u32;
        while skipped < count {
            if stmt_handle.prefetched.pop_front().is_some() {
                skipped += 1;
                continue;
            }
            if let Some(error) = stmt_handle.fetch_error.take() {
                return Err(error);
            }
            if stmt_handle.cursor_eof {
                break;
            }
            self.fetch_batch(tr_handle, stmt_handle, batch)?;
            empty_batches += 1;
            if empty_batches > 1000 {
                return Err("fetch: too many empty batches without end of cursor".into());
            }
        }
        Ok(skipped)
    }

    /// Reads the blobs of the rows at the front of the buffer that still need them, about a
    /// window of blobs at a time, and makes those rows ready.
    fn resolve_prefetched(
        &mut self,
        tr_handle: &mut TrHandle,
        stmt_handle: &mut StmtHandleData,
    ) -> Result<(), FbError> {
        let mut rows = Vec::new();
        let mut blobs = 0;
        let wanted = stmt_handle.blob_rows;
        stmt_handle.blob_rows = (wanted * 2).min(BLOB_OPEN_WINDOW);
        while blobs < BLOB_OPEN_WINDOW && rows.len() < wanted {
            match stmt_handle.prefetched.front() {
                Some(PrefetchedRow::Parsed(_)) => {}
                _ => break,
            }
            let Some(PrefetchedRow::Parsed(row)) = stmt_handle.prefetched.pop_front() else {
                break;
            };
            blobs += row
                .iter()
                .filter(|column| matches!(column, ParsedColumn::Blob { .. }))
                .count();
            rows.push(row);
        }
        for row in self.resolve_blobs(tr_handle, rows)?.into_iter().rev() {
            stmt_handle.prefetched.push_front(PrefetchedRow::Ready(row));
        }
        Ok(())
    }

    /// Requests `count` rows in one op_fetch and reads every op_fetch_response
    /// that arrives, filling `stmt_handle.prefetched`.
    fn fetch_batch(
        &mut self,
        _tr_handle: &mut TrHandle,
        stmt_handle: &mut StmtHandleData,
        count: u32,
    ) -> Result<(), FbError> {
        self.socket
            .write_all(&fetch(stmt_handle.handle.0, &stmt_handle.blr, count))?;
        self.socket.flush()?;

        if stmt_handle.has_blob {
            self.read_batch_deferring_blobs(stmt_handle, count)
        } else {
            self.read_batch_columns(stmt_handle, count)
        }
    }

    /// Reads a batch of a blob-free statement, decoding each row straight into
    /// `Vec<Column>`: no `ParsedColumn` buffer, no per-column move loop and no
    /// per-row charset clone (`into_column` is not used, so the charset is only
    /// borrowed).
    fn read_batch_columns(
        &mut self,
        stmt_handle: &mut StmtHandleData,
        count: u32,
    ) -> Result<(), FbError> {
        let version = self.version;
        let charset = self.charset.clone();
        let xsqlda = &stmt_handle.xsqlda;

        let mut rows = Vec::new();
        let mut cursor_eof = false;
        let mut fetch_error = None;
        let mut got = 0u32;

        loop {
            let one = read_with(
                &mut self.socket,
                &mut self.buff,
                &mut self.pending,
                &mut self.lazy_count,
                &mut self.desynced,
                |resp, lazy_count| {
                    parse_one_fetch_response_columns(resp, lazy_count, xsqlda, version, &charset)
                },
            )?;

            match one {
                FetchOne::Row(cols) => {
                    rows.push(cols);
                    got += 1;
                    // Same as in `read_batch_deferring_blobs`: the terminating
                    // op_fetch_response has to be consumed, so don't stop on
                    // got >= count.
                    if got > count {
                        return Err("server sent more rows than requested in op_fetch".into());
                    }
                }
                FetchOne::BatchEnd => break,
                FetchOne::Error(error) => {
                    fetch_error = Some(error);
                    cursor_eof = true;
                    break;
                }
                FetchOne::End => {
                    cursor_eof = true;
                    break;
                }
            }
        }

        stmt_handle.cursor_eof = cursor_eof;
        stmt_handle.fetch_error = fetch_error;
        stmt_handle
            .prefetched
            .extend(rows.into_iter().map(PrefetchedRow::Ready));

        Ok(())
    }

    /// Reads a batch of a statement with blob columns: the rows are parsed first, with their blobs
    /// left to be read (`PrefetchedRow::Parsed`) when a row is asked for.
    fn read_batch_deferring_blobs(
        &mut self,
        stmt_handle: &mut StmtHandleData,
        count: u32,
    ) -> Result<(), FbError> {
        let version = self.version;
        let charset = self.charset.clone();
        let xsqlda = &stmt_handle.xsqlda;

        // Read the whole batch before touching any blob. Resolving a blob costs
        // its own round-trips, and starting one while later rows of this batch
        // are still unparsed would make the blob replies queue up behind them.
        let mut rows: Vec<Vec<ParsedColumn>> = Vec::new();
        let mut cursor_eof = false;
        let mut fetch_error = None;
        let mut got = 0u32;

        loop {
            let one = read_with(
                &mut self.socket,
                &mut self.buff,
                &mut self.pending,
                &mut self.lazy_count,
                &mut self.desynced,
                |resp, lazy_count| {
                    parse_one_fetch_response(resp, lazy_count, xsqlda, version, &charset)
                },
            )?;

            match one {
                FetchOne::Row(cols) => {
                    rows.push(cols);
                    got += 1;
                    // Do NOT stop on got>=count: after the rows, the server always
                    // sends a terminating op_fetch_response (messages=0 = end of
                    // this batch, or status=100 = end of cursor). Let BatchEnd/End
                    // end the loop, so the terminator is consumed. Guard against a
                    // server sending more rows than requested (should not happen).
                    if got > count {
                        return Err("server sent more rows than requested in op_fetch".into());
                    }
                }
                // Server ended this op_fetch without exhausting the cursor.
                // Deliver what arrived; the next fetch() re-issues op_fetch.
                FetchOne::BatchEnd => break,
                FetchOne::Error(error) => {
                    fetch_error = Some(error);
                    cursor_eof = true;
                    break;
                }
                FetchOne::End => {
                    cursor_eof = true;
                    break;
                }
            }
        }

        stmt_handle.cursor_eof = cursor_eof;
        stmt_handle.fetch_error = fetch_error;

        // Their blobs are read later (`resolve_prefetched`), in a few pipelined round trips instead
        // of open + get_segment... + close per blob, and not at all for a row that is skipped.
        stmt_handle
            .prefetched
            .extend(rows.into_iter().map(|row| {
                if row
                    .iter()
                    .any(|column| matches!(column, ParsedColumn::Blob { .. }))
                {
                    PrefetchedRow::Parsed(row)
                } else {
                    PrefetchedRow::Ready(
                        row.into_iter()
                            .filter_map(|column| match column {
                                ParsedColumn::Complete(column) => Some(column),
                                ParsedColumn::Blob { .. } => None,
                            })
                            .collect(),
                    )
                }
            }));

        Ok(())
    }

    /// Completes the blob columns of a batch of parsed rows.
    ///
    /// Serially a blob costs open + N×get_segment + close, each a round trip —
    /// on a remote link that dominated everything else (a metadata scan of a
    /// few thousand objects took minutes). Here the blobs of the whole batch
    /// are driven through a pipeline, `BLOB_OPEN_WINDOW` at a time:
    ///
    /// 1. every `op_open_blob` of the window goes out in one write, then the
    ///    responses are read back in order (1 round trip for 32 blobs);
    /// 2. one `op_get_segment` per open blob, again one write, responses in
    ///    order; blobs that did not reach EOF get a growing share of
    ///    `BLOB_SEGMENT_WINDOW` requests in the next round (1 round trip per
    ///    round, however many blobs it covers). Requests past EOF are safe:
    ///    the server answers them with a clean, empty EOF response;
    /// 3. `op_close_blob` is written for each handle but its response is left
    ///    pending (`lazy_count`): the server replies at once and
    ///    `skip_lazy_responses` consumes it ahead of the next real response,
    ///    so closes ride for free.
    ///
    /// Responses arrive strictly in request order, so a plain FIFO over the
    /// pipelined requests keeps the stream in sync. On a server error every
    /// outstanding response is still read, so the connection stays usable.
    fn resolve_blobs(
        &mut self,
        tr_handle: &mut TrHandle,
        rows: Vec<Vec<ParsedColumn>>,
    ) -> Result<Vec<Vec<Column>>, FbError> {
        let mut pending: Vec<PendingBlob> = Vec::new();
        let mut out: Vec<Vec<Column>> = Vec::with_capacity(rows.len());

        for (row, parsed) in rows.into_iter().enumerate() {
            let mut cols = Vec::with_capacity(parsed.len());
            for (col, pc) in parsed.into_iter().enumerate() {
                match pc {
                    ParsedColumn::Complete(c) => cols.push(c),
                    ParsedColumn::Blob {
                        binary,
                        id,
                        col_name,
                    } => {
                        pending.push(PendingBlob {
                            row,
                            col,
                            binary,
                            id,
                            name: col_name.clone(),
                        });
                        // Placeholder, filled below.
                        cols.push(Column::new(col_name, ibase::SQL_BLOB, SqlType::Null));
                    }
                }
            }
            out.push(cols);
        }

        // Bytes read so far for this call, against what the statement may still read: a blob is
        // refused while its segments arrive, not after the batch is in memory.
        let budget = self.blob_budget;
        let mut used = 0usize;
        let result = self.read_blob_windows(tr_handle, &pending, &mut out, budget, &mut used);
        self.blob_budget = budget.saturating_sub(used);
        result.map(|()| out)
    }

    /// The pipelined reading of [`Self::resolve_blobs`], window by window, into `out`.
    fn read_blob_windows(
        &mut self,
        tr_handle: &mut TrHandle,
        pending: &[PendingBlob],
        out: &mut [Vec<Column>],
        allowed: usize,
        used: &mut usize,
    ) -> Result<(), FbError> {
        for window in pending.chunks(BLOB_OPEN_WINDOW) {
            // 1. Open every blob of the window in one round trip.
            let mut req = BytesMut::with_capacity(16 * window.len());
            for p in window {
                req.put(open_blob(tr_handle.0, p.id.0));
            }
            self.socket.write_all(&req)?;
            self.socket.flush()?;

            let mut first_err: Option<FbError> = None;
            let mut handles: Vec<Option<BlobHandle>> = Vec::with_capacity(window.len());
            for _ in window {
                match self.read_response() {
                    Ok(resp) => handles.push(Some(BlobHandle(resp.handle))),
                    Err(e) => {
                        handles.push(None);
                        first_err.get_or_insert(e);
                    }
                }
            }

            // 2. Segment rounds until every open blob reached EOF.
            let mut data: Vec<Vec<u8>> = vec![Vec::new(); window.len()];
            let mut eof: Vec<bool> = handles.iter().map(|h| h.is_none()).collect();
            // Requests per blob in the next round: 1 for an unknown blob,
            // doubled (up to the window) each time a blob consumes its whole
            // share without hitting EOF — big blobs stream many segments per
            // round trip, small blobs cost no over-reads.
            let mut share: Vec<usize> = vec![1; window.len()];

            loop {
                let mut plan: Vec<usize> = Vec::new(); // blob index per request, in order
                let mut budget = BLOB_SEGMENT_WINDOW;
                for (i, &done) in eof.iter().enumerate() {
                    if done || budget == 0 {
                        continue;
                    }
                    let n = share[i].min(budget);
                    plan.extend(std::iter::repeat(i).take(n));
                    budget -= n;
                }
                if plan.is_empty() {
                    break;
                }

                let mut req = BytesMut::with_capacity(16 * plan.len());
                for &i in &plan {
                    let handle = handles[i].expect("planned segment for an unopened blob");
                    req.put(get_segment(handle.0, BLOB_SEGMENT_BUFFER));
                }
                self.socket.write_all(&req)?;
                self.socket.flush()?;

                let mut got: Vec<usize> = vec![0; window.len()];
                for &i in &plan {
                    match self.read_response() {
                        Ok(resp) => {
                            if eof[i] {
                                // Over-read past EOF: clean empty response, nothing to keep.
                                continue;
                            }
                            // handle == 2 (isc_segstr_eof): no more data after this.
                            let end = resp.handle == 2;
                            match unframe_segments(resp.data) {
                                Ok(segment) => {
                                    *used += segment.len();
                                    if data[i].len() + segment.len() > self.blob_limits.cell {
                                        // Stop reading this blob; the segments already asked
                                        // for still arrive and are read, to stay in step.
                                        eof[i] = true;
                                        data[i] = Vec::new();
                                        first_err.get_or_insert(FbError::Refused(format!(
                                            "the BLOB in column {} is larger than {} MiB, the most one cell reads; select part of it (SUBSTRING)",
                                            window[i].name,
                                            self.blob_limits.cell >> 20
                                        )));
                                        continue;
                                    }
                                    if *used > allowed {
                                        eof[i] = true;
                                        data[i] = Vec::new();
                                        first_err.get_or_insert(FbError::Refused(format!(
                                            "the BLOBs of the rows read so far (column {}) are more than {} MiB; read fewer rows, or select part of the BLOB (SUBSTRING)",
                                            window[i].name,
                                            self.blob_limits.statement >> 20
                                        )));
                                        continue;
                                    }
                                    data[i].extend_from_slice(&segment)
                                }
                                Err(e) => {
                                    eof[i] = true;
                                    first_err.get_or_insert(e);
                                    continue;
                                }
                            }
                            if end {
                                eof[i] = true;
                            } else {
                                got[i] += 1;
                            }
                        }
                        Err(e) => {
                            eof[i] = true;
                            first_err.get_or_insert(e);
                        }
                    }
                }

                for i in 0..window.len() {
                    if !eof[i] && got[i] >= share[i] {
                        share[i] = (share[i] * 2).min(BLOB_SEGMENT_WINDOW);
                    }
                }
            }

            // 3. Close the handles; the responses are consumed lazily.
            for handle in handles.iter().flatten() {
                self.close_blob_lazy(*handle)?;
            }

            if let Some(e) = first_err {
                return Err(e);
            }

            for (k, p) in window.iter().enumerate() {
                let bytes = std::mem::take(&mut data[k]);
                out[p.row][p.col].value = if p.binary {
                    SqlType::Binary(bytes)
                } else {
                    SqlType::Text(self.charset.decode_lossy(bytes))
                };
            }
        }

        Ok(())
    }

    /// Streaming fetch that decodes each row straight into a reusable
    /// `Vec<RawValue>` (text borrows the read buffer; no `Vec<Column>`, no
    /// per-text `String`) and hands it to `visit`. Requires a blob-free statement
    /// and a cursor with no rows buffered by [`Self::fetch`].
    pub fn stream_raw<V>(
        &mut self,
        stmt_handle: &mut StmtHandleData,
        mut visit: V,
    ) -> Result<(), FbError>
    where
        V: FnMut(&[RawValue]) -> Result<(), FbError>,
    {
        if stmt_handle
            .xsqlda
            .iter()
            .any(|column| (column.sqltype as u32 & !1) == ibase::SQL_ARRAY)
        {
            return Err("Raw streaming does not support ARRAY columns".into());
        }

        if stmt_handle.has_blob {
            return Err("stream_raw requires a statement with no blob columns".into());
        }
        if !stmt_handle.prefetched.is_empty() {
            return Err("stream_raw cannot resume a cursor with rows buffered by fetch".into());
        }

        if let Some(error) = stmt_handle.fetch_error.take() {
            return Err(error);
        }

        let count = fetch_batch_size();
        let mut row = Vec::new();
        let mut empty_batches = 0u32;

        while !stmt_handle.cursor_eof {
            let delivered = self.fetch_batch_raw(stmt_handle, count, &mut row, &mut visit)?;

            // Same safety net as `fetch`: a well-behaved server never sends empty
            // batches without exhausting the cursor.
            if delivered == 0 {
                empty_batches += 1;
                if empty_batches > 1000 {
                    return Err("stream_raw: too many empty batches without end of cursor".into());
                }
            } else {
                empty_batches = 0;
            }
        }

        Ok(())
    }

    /// One op_fetch of up to `count` rows, decoded into `row` and delivered to
    /// `visit` as they are parsed. Returns how many rows were delivered.
    fn fetch_batch_raw<V>(
        &mut self,
        stmt_handle: &mut StmtHandleData,
        count: u32,
        row: &mut Vec<RawValue>,
        visit: &mut V,
    ) -> Result<u32, FbError>
    where
        V: FnMut(&[RawValue]) -> Result<(), FbError>,
    {
        self.socket
            .write_all(&fetch(stmt_handle.handle.0, &stmt_handle.blr, count))?;
        self.socket.flush()?;

        let version = self.version;
        let xsqlda = &stmt_handle.xsqlda;
        let mut cursor_eof = false;
        let mut got = 0u32;

        loop {
            let framed = read_with(
                &mut self.socket,
                &mut self.buff,
                &mut self.pending,
                &mut self.lazy_count,
                &mut self.desynced,
                |resp, lazy_count| {
                    parse_one_fetch_response_raw(resp, lazy_count, xsqlda, version, row)
                },
            )?;

            match framed {
                // `row` borrows the read buffer, so it has to be consumed before
                // the next response is read.
                Framed::Row => {
                    visit(row)?;
                    got += 1;
                    if got > count {
                        return Err("server sent more rows than requested in op_fetch".into());
                    }
                }
                Framed::Error(error) => {
                    stmt_handle.cursor_eof = true;
                    return Err(error);
                }
                Framed::BatchEnd => break,
                Framed::End => {
                    cursor_eof = true;
                    break;
                }
            }
        }

        stmt_handle.cursor_eof = cursor_eof;

        Ok(got)
    }

    /// Create a new blob, returning the blob handle and id
    pub fn create_blob(
        &mut self,
        tr_handle: &mut TrHandle,
    ) -> Result<(BlobHandle, BlobId), FbError> {
        self.socket.write_all(&create_blob(tr_handle.0))?;
        self.socket.flush()?;

        let resp = self.read_response()?;

        Ok((BlobHandle(resp.handle), BlobId(resp.object_id)))
    }

    /// Put blob segments
    pub fn put_segments(&mut self, blob_handle: BlobHandle, data: &[u8]) -> Result<(), FbError> {
        for segment in data.chunks(crate::blr::MAX_DATA_LENGTH) {
            self.socket
                .write_all(&put_segment(blob_handle.0, segment))?;
            self.socket.flush()?;

            self.read_response()?;
        }

        Ok(())
    }

    /// Open a blob, returning the blob handle.
    ///
    /// Single-blob reference path; batches go through `resolve_blobs`.
    #[allow(dead_code)]
    pub fn open_blob(
        &mut self,
        tr_handle: &mut TrHandle,
        blob_id: BlobId,
    ) -> Result<BlobHandle, FbError> {
        self.socket.write_all(&open_blob(tr_handle.0, blob_id.0))?;
        self.socket.flush()?;

        let resp = self.read_response()?;

        Ok(BlobHandle(resp.handle))
    }

    /// Get a blob segment, returns the bytes and true if there is more data.
    /// Requests the protocol-maximum 64 KiB per round trip.
    ///
    /// Single-blob reference path; batches go through `resolve_blobs`.
    #[allow(dead_code)]
    pub fn get_segment(&mut self, blob_handle: BlobHandle) -> Result<(Bytes, bool), FbError> {
        self.socket
            .write_all(&get_segment(blob_handle.0, BLOB_SEGMENT_BUFFER))?;
        self.socket.flush()?;

        let resp = self.read_response()?;
        let blob_data = unframe_segments(resp.data)?;

        Ok((blob_data, resp.handle == 2))
    }

    /// Closes a blob handle
    pub fn close_blob(&mut self, blob_handle: BlobHandle) -> Result<(), FbError> {
        self.socket.write_all(&close_blob(blob_handle.0))?;
        self.socket.flush()?;

        self.read_response()?;

        Ok(())
    }

    /// Closes a blob handle without waiting for the answer. The server sends
    /// the op_response for a close immediately (`end_blob` never defers it),
    /// so it is consumed as a lazy response ahead of the next read — same
    /// mechanism as `free_statement`.
    fn close_blob_lazy(&mut self, blob_handle: BlobHandle) -> Result<(), FbError> {
        self.socket.write_all(&close_blob(blob_handle.0))?;
        self.lazy_count += 1;

        Ok(())
    }

    /// Read a server response
    fn read_response(&mut self) -> Result<Response, FbError> {
        read_response(
            &mut self.socket,
            &mut self.buff,
            &mut self.pending,
            &mut self.lazy_count,
            &mut self.desynced,
        )
    }

    /// The reply to an attach or a create. A server that answered the connect without the salt and
    /// key of the login (`op_accept_data`, Firebird 3 without wire encryption) runs the SRP
    /// exchange here, in the reply to the request that carried an empty item of login data: it
    /// asks for the client's public key and then for the proof (`op_cont_auth`), and only then
    /// answers the request.
    fn read_attach_response(&mut self, user: &str, pass: &str) -> Result<Response, FbError> {
        match &self.auth_plugin {
            Some(AuthPlugin {
                kind: kind @ AuthPluginType::Srp,
                data: None,
                ..
            }) => {
                let kind = *kind;
                self.read_srp_attach_response::<sha1::Sha1>(kind, user, pass)
            }
            Some(AuthPlugin {
                kind: kind @ AuthPluginType::Srp256,
                data: None,
                ..
            }) => {
                let kind = *kind;
                self.read_srp_attach_response::<sha2::Sha256>(kind, user, pass)
            }
            _ => self.read_response(),
        }
    }

    fn read_srp_attach_response<D: digest::Digest>(
        &mut self,
        kind: AuthPluginType,
        user: &str,
        pass: &str,
    ) -> Result<Response, FbError> {
        enum Reply {
            Done(Response),
            Login(AuthPlugin),
        }
        // Each answer goes out once: a server cannot keep the exchange going.
        let (mut sent_public, mut sent_proof) = (false, false);
        loop {
            let reply = read_with(
                &mut self.socket,
                &mut self.buff,
                &mut self.pending,
                &mut self.lazy_count,
                &mut self.desynced,
                |resp, lazy_count| {
                    let op_code = skip_lazy_responses(resp, lazy_count)?;
                    if op_code == WireOp::ContAuth as u32 {
                        parse_cont_auth_body(resp).map(Reply::Login)
                    } else if op_code == WireOp::Response as u32 {
                        parse_response(resp).map(Reply::Done)
                    } else {
                        err_conn_rejected(op_code)
                    }
                },
            )?;
            let step = match reply {
                Reply::Done(response) => return Ok(response),
                Reply::Login(step) => step,
            };
            // Another plugin is not followed (it could ask for a weaker login).
            if step.kind.name() != kind.name() {
                return Err(FbError::Other(format!(
                    "the server asked for the {} login, not {}",
                    step.kind.name(),
                    kind.name()
                )));
            }
            let srp = SrpClient::<D>::new(&self.srp_key, &SRP_GROUP);
            let answer = match step.data {
                Some(data) if !sent_proof => {
                    sent_proof = true;
                    hex::encode(srp_verifier(srp, user, pass, &data)?.get_proof())
                }
                None if !sent_public => {
                    sent_public = true;
                    hex::encode(srp.get_a_pub())
                }
                _ => {
                    return Err(FbError::Other(
                        "the server asked for the login again after it was answered".into(),
                    ))
                }
            };
            self.socket.write_all(&cont_auth(
                answer.as_bytes(),
                kind,
                AuthPluginType::plugin_list(),
                &[],
            ))?;
            self.socket.flush()?;
        }
    }
}

/// Reads from `socket` until `parse` succeeds against the accumulated bytes,
/// then keeps the unconsumed tail in `pending` for the next call.
///
/// This is the only correct way to read a Firebird response: the protocol has no
/// packet framing, so a response is complete exactly when it parses. A single
/// read() may return a partial response — the parse then underflows and we read
/// more instead of handing a truncated buffer to the caller — or several
/// responses at once, in which case the surplus stays in `pending` rather than
/// being dropped and leaving the stream misaligned.
///
/// `parse` may consume from `lazy_count`; a failed attempt is rolled back so the
/// retry starts from the same state.
///
/// Any error but the server's own (`FbError::Sql`: a whole reply, read to its end) leaves the stream
/// at an unknown place (a reply that was cut, timed out, or was not the one expected), so it sets
/// `desynced`: the owner of the connection must not use it again.
fn read_with<T>(
    socket: &mut impl Read,
    buff: &mut [u8],
    pending: &mut Bytes,
    lazy_count: &mut u32,
    desynced: &mut bool,
    parse: impl FnMut(&mut Bytes, &mut u32) -> Result<T, FbError>,
) -> Result<T, FbError> {
    let result = read_until_parsed(socket, buff, pending, lazy_count, parse);
    if matches!(&result, Err(error) if !matches!(error, FbError::Sql { .. })) {
        *desynced = true;
    }
    result
}

fn read_until_parsed<T>(
    socket: &mut impl Read,
    buff: &mut [u8],
    pending: &mut Bytes,
    lazy_count: &mut u32,
    mut parse: impl FnMut(&mut Bytes, &mut u32) -> Result<T, FbError>,
) -> Result<T, FbError> {
    loop {
        // O(1): Bytes shares the underlying allocation
        let mut view = pending.clone();
        let saved_lazy = *lazy_count;

        match parse(&mut view, lazy_count) {
            Ok(parsed) => {
                // Commit: `view` is what the parse did not consume.
                *pending = view;
                return Ok(parsed);
            }

            Err(e) if is_incomplete(&e) => {
                // Undo the partial consumption and wait for the rest.
                *lazy_count = saved_lazy;

                let len = socket.read(buff)?;
                if len == 0 {
                    return Err("Connection closed by the server".into());
                }

                let mut next = BytesMut::with_capacity(pending.len() + len);
                next.put_slice(pending);
                next.put_slice(&buff[..len]);
                *pending = next.freeze();
            }

            // A server-reported error is a fully parsed response, so commit it:
            // leaving its bytes in `pending` would make the next operation parse
            // them again.
            Err(e) => {
                *pending = view;
                return Err(e);
            }
        }
    }
}

fn integer_slice_request(
    operation: WireOp,
    transaction: u32,
    id: ArrayId,
    slice: &IntegerArraySlice,
    values: &[i32],
) -> BytesMut {
    let mut packet = BytesMut::new();
    packet.put_u32(operation as u32);
    packet.put_u32(transaction);
    packet.put_u64(id.as_u64());
    packet.put_i32(slice.byte_len());
    packet.put_wire_bytes(slice.sdl());
    packet.put_u32(0); // No SDL parameters; bounds are encoded in the SDL.
    packet.put_u32((values.len() * size_of::<i32>()) as u32);
    for &value in values {
        packet.put_i32(value);
    }
    packet
}

fn parse_integer_slice_response(
    resp: &mut Bytes,
    lazy: &mut u32,
    slice: &IntegerArraySlice,
) -> Result<Vec<i32>, FbError> {
    let operation = skip_lazy_responses(resp, lazy)?;
    if operation == WireOp::Response as u32 {
        parse_response(resp)?;
        return Err("Firebird returned no INTEGER array slice".into());
    }
    if operation != WireOp::Slice as u32 {
        return err_conn_rejected(operation);
    }
    let reported = resp.get_i32()?;
    let encoded = resp.get_i32()?;
    if reported != encoded
        || !(0..=slice.byte_len()).contains(&encoded)
        || encoded % size_of::<i32>() as i32 != 0
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Invalid Firebird INTEGER array slice length",
        )
        .into());
    }
    if resp.len() < encoded as usize {
        return err_invalid_response();
    }
    // The server sends only the stored prefix of a sparse slice. Firebird
    // scalar subscripts return zero for the remaining INTEGER elements.
    let count = encoded as usize / size_of::<i32>();
    let mut values = vec![0; slice.count()];
    for value in &mut values[..count] {
        *value = resp.get_i32()?;
    }
    Ok(values)
}

fn parse_execute2_response(
    resp: &mut Bytes,
    lazy_count: &mut u32,
    xsqlda: &[XSqlVar],
    version: ProtocolVersion,
    charset: &Charset,
) -> Result<Vec<ParsedColumn>, FbError> {
    // Collected per attempt: read_with retries from the start on incomplete data.
    let mut inline = Vec::new();
    let op_code = skip_lazy_responses(resp, lazy_count)?;
    let op_code = read_inline_blobs(resp, op_code, &mut inline)?;
    if op_code == WireOp::Response as u32 {
        parse_response(resp)?;
    }
    if op_code != WireOp::SqlResponse as u32 {
        return err_conn_rejected(op_code);
    }
    // op_execute2 sends zero output messages on failure (and for a void
    // procedure). Its following op_response owns the actual SQL status.
    let mut header = resp.clone();
    let parsed_cols = if header.get_u32()? == 0 {
        *resp = header;
        Vec::new()
    } else {
        parse_sql_response(resp, xsqlda, version, charset, &inline)?
    };
    // SQL output is followed by a complete op_response, including its opcode.
    let final_op = next_op_code(resp)?;
    if final_op != WireOp::Response as u32 {
        return err_conn_rejected(final_op);
    }
    parse_response(resp)?;
    Ok(parsed_cols)
}

/// Reads the next op code, skipping `op_dummy` keepalives.
fn next_op_code(resp: &mut Bytes) -> Result<u32, FbError> {
    loop {
        let op_code = resp.get_u32()?;

        if op_code != WireOp::Dummy as u32 {
            return Ok(op_code);
        }
    }
}

/// Consumes the `op_inline_blob` packets (protocol 19+) the server sends ahead
/// of a row, collecting them into `inline`, and returns the op code of the
/// packet that follows them. `op_code` is the code already read; it is handed
/// back untouched when it is not an inline blob.
fn read_inline_blobs(
    resp: &mut Bytes,
    mut op_code: u32,
    inline: &mut Vec<InlineBlob>,
) -> Result<u32, FbError> {
    while op_code == WireOp::InlineBlob as u32 {
        // `None`: the server's buffer does not match its info, so the blob is
        // read through open/get_segment instead (FirebirdSQL/firebird#9234).
        inline.extend(parse_inline_blob(resp)?);
        op_code = next_op_code(resp)?;
    }

    Ok(op_code)
}

/// Consumes the lazy responses pending before the response we actually want.
fn skip_lazy_responses(resp: &mut Bytes, lazy_count: &mut u32) -> Result<u32, FbError> {
    let mut op_code = next_op_code(resp)?;

    while *lazy_count > 0 {
        if op_code != WireOp::Response as u32 {
            return err_conn_rejected(op_code);
        }
        *lazy_count -= 1;
        parse_response(resp)?;

        op_code = next_op_code(resp)?;
    }

    Ok(op_code)
}

/// Parses ONE op_fetch_response. Blob columns are returned unresolved — see
/// `fetch_batch`.
fn parse_one_fetch_response(
    resp: &mut Bytes,
    lazy_count: &mut u32,
    xsqlda: &[XSqlVar],
    version: ProtocolVersion,
    charset: &Charset,
) -> Result<FetchOne<Vec<ParsedColumn>>, FbError> {
    // Blobs the server inlined ahead of this row (protocol 19+). Fresh per
    // attempt: `read_with` re-runs the parse from the start of the buffer
    // when the response turns out incomplete.
    let mut inline = Vec::new();

    match frame_fetch_response(resp, lazy_count, &mut inline)? {
        Framed::End => return Ok(FetchOne::End),
        Framed::Error(error) => return Ok(FetchOne::Error(error)),
        Framed::BatchEnd => return Ok(FetchOne::BatchEnd),
        Framed::Row => {}
    }

    // Delegate to the crate parser (re-reads status+messages+data).
    match parse_fetch_response(resp, xsqlda, version, charset, &inline)? {
        Some(parsed) => Ok(FetchOne::Row(parsed)),
        None => Ok(FetchOne::End),
    }
}

/// Same as [`parse_one_fetch_response`], for a statement with no blob columns:
/// the row is decoded straight into `Vec<Column>`.
fn parse_one_fetch_response_columns(
    resp: &mut Bytes,
    lazy_count: &mut u32,
    xsqlda: &[XSqlVar],
    version: ProtocolVersion,
    charset: &Charset,
) -> Result<FetchOne<Vec<Column>>, FbError> {
    // Blob-free statement: the server never inlines anything for it.
    match frame_fetch_response(resp, lazy_count, &mut Vec::new())? {
        Framed::End => return Ok(FetchOne::End),
        Framed::Error(error) => return Ok(FetchOne::Error(error)),
        Framed::BatchEnd => return Ok(FetchOne::BatchEnd),
        Framed::Row => {}
    }

    match parse_fetch_response_columns(resp, xsqlda, version, charset)? {
        Some(cols) => Ok(FetchOne::Row(cols)),
        None => Ok(FetchOne::End),
    }
}

/// Same as [`parse_one_fetch_response`], decoding the row into `out` as
/// [`RawValue`] instead of building a `Vec<Column>`.
fn parse_one_fetch_response_raw(
    resp: &mut Bytes,
    lazy_count: &mut u32,
    xsqlda: &[XSqlVar],
    version: ProtocolVersion,
    out: &mut Vec<RawValue>,
) -> Result<Framed, FbError> {
    // Blob-free statement: the server never inlines anything for it.
    match frame_fetch_response(resp, lazy_count, &mut Vec::new())? {
        Framed::End => Ok(Framed::End),
        Framed::Error(error) => Ok(Framed::Error(error)),
        Framed::BatchEnd => Ok(Framed::BatchEnd),
        Framed::Row => {
            if parse_fetch_response_raw(resp, xsqlda, version, out)? {
                Ok(Framed::Row)
            } else {
                Ok(Framed::End)
            }
        }
    }
}

/// Frames ONE op_fetch_response: consumes the response when it carries no row,
/// and leaves `resp` at the start of the body when it does, so the caller can
/// decode the row the way it needs.
fn frame_fetch_response(
    resp: &mut Bytes,
    lazy_count: &mut u32,
    inline: &mut Vec<InlineBlob>,
) -> Result<Framed, FbError> {
    let op_code = skip_lazy_responses(resp, lazy_count)?;
    let op_code = read_inline_blobs(resp, op_code, inline)?;

    if op_code == WireOp::Response as u32 {
        // Error reported by the server
        if let Err(error) = parse_response(resp) {
            return match error {
                error @ FbError::Sql { .. } => Ok(Framed::Error(error)),
                error => Err(error),
            };
        }
    }

    if op_code != WireOp::FetchResponse as u32 {
        return Err(format!("unexpected op_code in fetch (op {})", op_code).into());
    }

    // Body: [status: u32][messages: u32][null_map][columns...]. Peek both
    // without consuming, to tell end-of-cursor (status=100), end-of-batch
    // (messages=0) and a row (messages=1) apart before delegating.
    if resp.remaining() < 8 {
        return err_invalid_response();
    }
    let (status, messages) = {
        let mut peek = resp.clone();
        (peek.get_u32()?, peek.get_u32()?)
    };

    if status == 100 {
        // End of cursor. Consume status AND messages: the server always sends
        // both, but parse_fetch_response stops after the status, which used to
        // leave four bytes in the stream for the next operation to read as its
        // op code (op 0 -> "Connection rejected with code 0").
        resp.advance(8)?;
        return Ok(Framed::End);
    }

    if messages == 0 {
        // End of this batch with no row.
        resp.advance(8)?;
        return Ok(Framed::BatchEnd);
    }

    Ok(Framed::Row)
}

/// Read a server response
fn read_response(
    socket: &mut impl Read,
    buff: &mut [u8],
    pending: &mut Bytes,
    lazy_count: &mut u32,
    desynced: &mut bool,
) -> Result<Response, FbError> {
    read_with(socket, buff, pending, lazy_count, desynced, |resp, lazy_count| {
        let op_code = skip_lazy_responses(resp, lazy_count)?;

        if op_code != WireOp::Response as u32 {
            return err_conn_rejected(op_code);
        }

        parse_response(resp)
    })
}

pub(crate) fn srp_verifier<D>(
    srp: SrpClient<D>,
    user: &str,
    pass: &str,
    data: &SrpAuthData,
) -> Result<SrpClientVerifier<D>, FbError>
where
    D: digest::Digest,
{
    // Generate a private key with the salt received from the server
    let private_key = srp_private_key::<sha1::Sha1>(user.as_bytes(), pass.as_bytes(), &data.salt);

    // Generate a verified with the private key above and the server public key received
    let verifier = srp
        .process_reply(user.as_bytes(), &data.salt, &private_key, &data.pub_key)
        .map_err(|e| FbError::from(format!("Srp error: {}", e)))?;

    // Generate a proof to send to the server so it can verify the password
    Ok(verifier)
}

/// Performs the srp authentication with the server, returning the encrypted stream (with the first
/// cipher of the server's list that `pick_cipher` speaks)
fn srp_auth<D>(
    mut socket: FbStream,
    buff: &mut [u8],
    pending: &mut Bytes,
    srp: SrpClient<D>,
    plugin: AuthPluginType,
    user: &str,
    pass: &str,
    data: &SrpAuthData,
) -> Result<FbStream, FbError>
where
    D: digest::Digest,
{
    let verifier = srp_verifier(srp, user, pass, data)?;

    // Generate a proof to send to the server so it can verify the password
    let proof = hex::encode(verifier.get_proof());

    // Send proof data
    socket.write_all(&cont_auth(
        proof.as_bytes(),
        plugin,
        AuthPluginType::plugin_list(),
        &[],
    ))?;
    socket.flush()?;

    // The reply to the proof lists the server's wire encryption plugins (and their IVs).
    let offer = read_response(&mut socket, buff, pending, &mut 0, &mut false)?.data;
    let (name, cipher) = pick_cipher(&offer, &verifier.get_key())?;

    // Enable wire encryption
    socket.write_all(&crypt(name, "Symmetric"))?;
    socket.flush()?;

    socket = FbStream::Crypt(CryptStream::new(
        match socket {
            FbStream::Plain(s, _) => s,
            _ => unreachable!("Stream was already encrypted!"),
        },
        cipher,
        buff.len(),
    ));

    read_response(&mut socket, buff, pending, &mut 0, &mut false)?;

    Ok(socket)
}

/// Normalizes the username to uppercase, unless it is encased by `"`
fn normalize_user(user: &str) -> String {
    if user.starts_with("\"") && user.ends_with("\"") {
        user.trim_matches('"').to_string()
    } else {
        user.to_uppercase()
    }
}

#[test]
fn test_normalize_user() {
    assert_eq!(normalize_user("Testuser"), "TESTUSER");
    assert_eq!(normalize_user("testuser"), "TESTUSER");
    assert_eq!(normalize_user("\"Testuser\""), "Testuser");
}

#[derive(Debug, Clone, Copy)]
/// A database handle
pub struct DbHandle(u32);

#[derive(Debug, Clone, Copy)]
/// A transaction handle
pub struct TrHandle(u32);

#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
/// A statement handle
pub struct StmtHandle(u32);

#[derive(Debug, Clone, Copy)]
/// A blob handle
pub struct BlobHandle(u32);

#[derive(Debug, Clone, Copy)]
/// A blob Identificator
pub struct BlobId(pub(crate) u64);

/// Firebird tcp stream, may be encrypted
enum FbStream {
    /// Plaintext stream
    Plain(TcpStream, Arc<Mutex<()>>),

    /// Encrypted stream (Arc4, ChaCha or ChaCha64)
    Crypt(CryptStream<TcpStream>),
}

impl FbStream {
    fn plain(socket: TcpStream) -> Self {
        Self::Plain(socket, Arc::new(Mutex::new(())))
    }

    /// Address of the server this stream is connected to
    fn peer_addr(&self) -> std::io::Result<SocketAddr> {
        match self {
            FbStream::Plain(s, _) => s.peer_addr(),
            FbStream::Crypt(s) => s.peer_addr(),
        }
    }
}

/// How long opening the socket may take before the server counts as
/// unreachable. The system's own limit is a minute or more.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Open the socket to `host:port` within `timeout` altogether (the lookup of the name and every
/// address tried), with keep-alive tuned (see [`keep_alive`]).
fn connect_tcp(host: &str, port: u16, timeout: Duration) -> Result<TcpStream, FbError> {
    connect_tcp_until(host, port, Instant::now() + timeout)
}

/// [`connect_tcp`] up to `deadline`. The lookup of a name has no time limit of its own (the
/// system's resolver may take minutes), so it runs on a thread that is left behind when it
/// is too slow; an address that is a number is not looked up. Each address gets an equal share of
/// what is left, so one that never answers does not take the others' turn.
fn connect_tcp_until(host: &str, port: u16, deadline: Instant) -> Result<TcpStream, FbError> {
    let timed_out = || {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("connecting to {host}:{port} timed out"),
        )
    };
    let addresses: Vec<SocketAddr> = match host.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, port)],
        Err(_) => {
            let (send, receive) = mpsc::channel();
            let name = host.to_owned();
            std::thread::Builder::new()
                .name("firebird-resolve".into())
                .spawn(move || {
                    let _ = send.send(
                        (name.as_str(), port)
                            .to_socket_addrs()
                            .map(|found| found.collect::<Vec<_>>()),
                    );
                })?;
            receive
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .map_err(|_| timed_out())??
        }
    };
    let mut last = None;
    for (index, addr) in addresses.iter().enumerate() {
        let left = (addresses.len() - index) as u32;
        let share = deadline.saturating_duration_since(Instant::now()) / left;
        if share.is_zero() {
            last = Some(timed_out());
            break;
        }
        match TcpStream::connect_timeout(addr, share) {
            Ok(socket) => {
                keep_alive(&socket);
                // Windows: a clone made before the system was asked for the peer may believe it is not connected, and
                // its `shutdown` (the login's deadline, a cancel) then fails with WSAENOTCONN.
                let _ = socket.peer_addr();
                return Ok(socket);
            }
            Err(e) => last = Some(e),
        }
    }
    Err(last
        .unwrap_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("{host} resolves to no address"),
            )
        })
        .into())
}

/// The one time limit of a connect: a watchdog that shuts the socket down when `deadline` passes
/// before [`Self::finish`] (called when the attachment is made), so that every read or write the
/// login is blocked in fails at once, however the time was spent.
pub struct LoginDeadline {
    /// Whoever sets it first decides: the watchdog (the connect failed) or `finish` (it did not).
    decided: Arc<AtomicBool>,
    /// Set by the watchdog when it shut the socket down.
    fired: Arc<AtomicBool>,
    timeout: Duration,
    /// Dropping it wakes the watchdog, which ends.
    _stop: mpsc::Sender<()>,
}

impl LoginDeadline {
    fn start(socket: &TcpStream, deadline: Instant) -> Result<Self, FbError> {
        let timer = socket.try_clone()?;
        let (stop, wait) = mpsc::channel::<()>();
        let decided = Arc::new(AtomicBool::new(false));
        let fired = Arc::new(AtomicBool::new(false));
        let (watch_decided, watch_fired) = (decided.clone(), fired.clone());
        let left = deadline.saturating_duration_since(Instant::now());
        std::thread::Builder::new()
            .name("firebird-login".into())
            .spawn(move || {
                if let Err(mpsc::RecvTimeoutError::Timeout) = wait.recv_timeout(left) {
                    if !watch_decided.swap(true, Ordering::SeqCst) {
                        watch_fired.store(true, Ordering::SeqCst);
                        let _ = timer.shutdown(Shutdown::Both);
                    }
                }
            })?;
        Ok(Self {
            decided,
            fired,
            timeout: left,
            _stop: stop,
        })
    }

    /// The error of a step that failed: the time limit when the watchdog cut the socket.
    fn explain(&self, error: FbError) -> FbError {
        if self.fired.load(Ordering::SeqCst) {
            FbError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "the connect and login did not finish within {} s",
                    self.timeout.as_secs().max(1)
                ),
            ))
        } else {
            error
        }
    }

    /// The attachment was made (or refused): the deadline is over. A watchdog that was first has
    /// cut the socket, so the attachment that "succeeded" is not usable: that is the time limit.
    fn finish<T>(self, result: Result<T, FbError>) -> Result<T, FbError> {
        let in_time = !self.decided.swap(true, Ordering::SeqCst);
        match result {
            Ok(value) if in_time => Ok(value),
            Ok(_) => Err(self.explain(FbError::Other("the login timed out".into()))),
            Err(error) => Err(self.explain(error)),
        }
    }
}

impl Drop for LoginDeadline {
    fn drop(&mut self) {
        // A connection that is gone needs no watchdog to cut it.
        self.decided.store(true, Ordering::SeqCst);
    }
}

/// Probe an idle connection after 30 s, every 10 s, three times: a server
/// that vanished without closing the socket (a dropped VPN, an expired NAT
/// entry, a host that went to sleep) is noticed within about a minute while
/// waiting on a long query, instead of after the system's two hours. A live
/// server answers the probes from its TCP stack, so a long query is not cut.
/// Best effort, like Firebird's own `setKeepAlive`.
fn keep_alive(socket: &TcpStream) {
    let ka = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(30))
        .with_interval(Duration::from_secs(10));
    #[cfg(not(any(target_os = "openbsd", target_os = "redox", target_os = "solaris")))]
    let ka = ka.with_retries(3);
    let _ = socket2::SockRef::from(socket).set_tcp_keepalive(&ka);
}

impl Read for FbStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            FbStream::Plain(s, _) => s.read(buf),
            FbStream::Crypt(s) => s.read(buf),
        }
    }
}

impl Write for FbStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            FbStream::Plain(s, _) => s.write(buf),
            FbStream::Crypt(s) => s.write(buf),
        }
    }

    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        match self {
            FbStream::Plain(socket, gate) => {
                let _guard = gate
                    .lock()
                    .map_err(|_| std::io::Error::other("Wire writer lock is unavailable"))?;
                socket.write_all(buf)
            }
            FbStream::Crypt(socket) => socket.write_all(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            FbStream::Plain(s, _) => s.flush(),
            FbStream::Crypt(s) => s.flush(),
        }
    }
}

#[cfg(test)]
mod read_tests {
    use super::*;
    use rsfbclient_core::charset::UTF_8;

    /// A `Read` that hands out at most `chunk` bytes at a time — what a response
    /// split across TCP segments looks like to the client.
    struct Chunked {
        data: Vec<u8>,
        pos: usize,
        chunk: usize,
    }

    impl Read for Chunked {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.chunk.min(buf.len()).min(self.data.len() - self.pos);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    /// One op_response: handle, object_id, empty data, empty status vector.
    fn op_response(handle: u32) -> Vec<u8> {
        let mut b = BytesMut::new();
        b.put_u32(WireOp::Response as u32);
        b.put_u32(handle);
        b.put_u64(0); // object_id
        b.put_wire_bytes(&[]); // data
        b.put_u32(ibase::isc_arg_end); // status vector
        b.to_vec()
    }

    fn read_one(data: Vec<u8>, chunk: usize) -> (Result<Response, FbError>, Bytes) {
        let mut socket = Chunked {
            data,
            pos: 0,
            chunk,
        };
        let mut buff = vec![0u8; 2048];
        let mut pending = Bytes::new();

        let resp = read_response(&mut socket, &mut buff, &mut pending, &mut 0, &mut false);
        (resp, pending)
    }

    #[test]
    fn execute2_zero_output_consumes_server_error_and_preserves_next_packet() {
        check_zero_output_response(true);
    }

    #[test]
    fn execute2_zero_output_success_preserves_next_packet() {
        check_zero_output_response(false);
    }

    fn check_zero_output_response(failed: bool) {
        let mut packet = BytesMut::new();
        packet.put_u32(WireOp::SqlResponse as u32);
        packet.put_u32(0);
        let mut response = op_response(0);
        if failed {
            response.truncate(response.len() - 4);
            let mut status = BytesMut::new();
            status.put_u32(ibase::isc_arg_gds);
            status.put_u32(335544321);
            status.put_u32(ibase::isc_arg_sql_state);
            status.put_wire_bytes(b"22012");
            status.put_u32(ibase::isc_arg_end);
            response.extend_from_slice(&status);
        }
        packet.extend_from_slice(&response);
        packet.extend_from_slice(&op_response(123));
        let packet = packet.to_vec();
        for chunk in [1, 2, 3, 7, packet.len()] {
            let mut socket = Chunked {
                data: packet.clone(),
                pos: 0,
                chunk,
            };
            let mut buffer = [0u8; 2048];
            let mut pending = Bytes::new();
            let mut lazy = 0;
            let result = read_with(
                &mut socket,
                &mut buffer,
                &mut pending,
                &mut lazy,
                &mut false,
                |bytes, lazy| {
                    parse_execute2_response(bytes, lazy, &[], ProtocolVersion::V13, &UTF_8)
                },
            );
            if failed {
                let error = match result {
                    Err(ref error) => error.to_string(),
                    Ok(_) => panic!("Expected native SQL error"),
                };
                assert!(
                    matches!(&result, Err(FbError::Sql { .. })),
                    "chunk {chunk}: {error}"
                );
            } else {
                assert!(result
                    .unwrap_or_else(|error| panic!("chunk {chunk}: {error}"))
                    .is_empty());
            }
            let next = read_response(&mut socket, &mut buffer, &mut pending, &mut lazy, &mut false).unwrap();
            assert_eq!(next.handle, 123, "chunk {chunk}");
            assert!(pending.is_empty());
        }
    }

    #[test]
    fn execute2_consumes_its_final_response_and_preserves_the_next_packet() {
        let columns = [XSqlVar {
            sqltype: ibase::SQL_INT64 as i16,

            data_length: 8,
            alias_name: "V".into(),
            ..Default::default()
        }];
        let mut packet = BytesMut::new();
        packet.put_u32(WireOp::SqlResponse as u32);
        packet.put_u32(1);
        packet.put_u32(0);
        packet.put_i64(21);
        packet.extend_from_slice(&op_response(0));
        packet.extend_from_slice(&op_response(123));
        let packet = packet.to_vec();
        for chunk in [1, 3, 7, packet.len()] {
            let mut socket = Chunked {
                data: packet.clone(),
                pos: 0,
                chunk,
            };
            let mut buffer = [0u8; 2048];
            let mut pending = Bytes::new();
            let mut lazy = 0;
            let parsed = read_with(
                &mut socket,
                &mut buffer,
                &mut pending,
                &mut lazy,
                &mut false,
                |bytes, lazy| {
                    parse_execute2_response(bytes, lazy, &columns, ProtocolVersion::V13, &UTF_8)
                },
            )
            .unwrap();
            assert!(
                matches!(&parsed[0],ParsedColumn::Complete(column) if matches!(&column.value,SqlType::Integer(21)))
            );
            let response = read_response(&mut socket, &mut buffer, &mut pending, &mut lazy, &mut false)
                .unwrap_or_else(|error| panic!("chunk {chunk}: {error}"));
            assert_eq!(response.handle, 123);
            assert!(pending.is_empty());
        }
    }
    #[test]
    fn execute2_preserves_protocol19_inline_blobs_across_fragmented_reads() {
        let columns = [XSqlVar {
            sqltype: ibase::SQL_BLOB as i16,
            sqlsubtype: 1,
            alias_name: "B".into(),
            ..Default::default()
        }];
        let mut packet = BytesMut::new();
        packet.put_u32(WireOp::InlineBlob as u32);
        packet.put_u32(1);
        packet.put_u64(42);
        packet.put_wire_bytes(&[]);
        packet.put_wire_bytes(b"\x04\0memo");
        packet.put_u32(WireOp::SqlResponse as u32);
        packet.put_u32(1);
        packet.put_u32(0);
        packet.put_u64(42);
        packet.extend_from_slice(&op_response(0));
        packet.extend_from_slice(&op_response(123));
        let packet = packet.to_vec();
        for chunk in [1, 3, 7, packet.len()] {
            let mut socket = Chunked {
                data: packet.clone(),
                pos: 0,
                chunk,
            };
            let mut buffer = [0u8; 2048];
            let mut pending = Bytes::new();
            let mut lazy = 0;
            let parsed = read_with(
                &mut socket,
                &mut buffer,
                &mut pending,
                &mut lazy,
                &mut false,
                |bytes, lazy| {
                    parse_execute2_response(bytes, lazy, &columns, ProtocolVersion::V19, &UTF_8)
                },
            )
            .unwrap();
            assert!(matches!(&parsed[0], ParsedColumn::Complete(column)
                if matches!(&column.value, SqlType::Text(value) if value == "memo")));
            assert_eq!(
                read_response(&mut socket, &mut buffer, &mut pending, &mut lazy, &mut false)
                    .unwrap()
                    .handle,
                123
            );
            assert!(pending.is_empty());
        }
    }

    #[test]
    fn execute2_rejects_an_unexpected_final_packet() {
        let columns = [XSqlVar {
            sqltype: ibase::SQL_INT64 as i16,

            data_length: 8,
            alias_name: "V".into(),
            ..Default::default()
        }];
        let mut packet = BytesMut::new();
        packet.put_u32(WireOp::SqlResponse as u32);
        packet.put_u32(1);
        packet.put_u32(0);
        packet.put_i64(21);
        let mut wrong = op_response(0);
        wrong[..4].copy_from_slice(&(WireOp::FetchResponse as u32).to_be_bytes());
        packet.extend_from_slice(&wrong);
        assert!(parse_execute2_response(
            &mut packet.freeze(),
            &mut 0,
            &columns,
            ProtocolVersion::V13,
            &UTF_8
        )
        .is_err());
    }

    /// A response delivered one byte at a time must be reassembled, not
    /// truncated. This is the bug behind "Invalid Xsqlda received from server"
    /// and "Invalid server response, missing bytes".
    #[test]
    fn reassembles_response_split_across_reads() {
        let packet = op_response(42);

        for chunk in [1, 2, 3, 5, 7, 11, packet.len() - 1] {
            let (resp, pending) = read_one(packet.clone(), chunk);
            let resp = resp.unwrap_or_else(|e| panic!("chunk {chunk}: {e}"));

            assert_eq!(resp.handle, 42, "chunk {chunk}");
            assert!(pending.is_empty(), "chunk {chunk}: {} left", pending.len());
        }
    }

    /// Two responses arriving in one read: the second must survive in `pending`.
    /// Dropping it is what desynchronised the stream and made the next operation
    /// read a random u32 as its op code ("Connection rejected with code ...").
    #[test]
    fn keeps_surplus_bytes_for_the_next_read() {
        let mut data = op_response(1);
        data.extend_from_slice(&op_response(2));
        let len = data.len();

        let mut socket = Chunked {
            data,
            pos: 0,
            chunk: len, // both responses in a single read
        };
        let mut buff = vec![0u8; 2048];
        let mut pending = Bytes::new();

        let first = read_response(&mut socket, &mut buff, &mut pending, &mut 0, &mut false).unwrap();
        assert_eq!(first.handle, 1);
        assert!(!pending.is_empty(), "second response was dropped");

        // The second read must be served from `pending` without touching the
        // socket, which is now exhausted.
        let second = read_response(&mut socket, &mut buff, &mut pending, &mut 0, &mut false).unwrap();
        assert_eq!(second.handle, 2);
        assert!(pending.is_empty());
    }

    /// End-of-cursor is `[status=100][count]`; consuming only the status left the
    /// count behind for the next operation to read as its op code.
    #[test]
    fn end_of_cursor_consumes_the_whole_response() {
        let mut b = BytesMut::new();
        b.put_u32(WireOp::FetchResponse as u32);
        b.put_u32(100); // status: end of cursor
        b.put_u32(0); // count — must be consumed too
        let mut resp = b.freeze();

        let one = parse_one_fetch_response(&mut resp, &mut 0, &[], ProtocolVersion::V13, &UTF_8)
            .unwrap_or_else(|e| panic!("{e}"));

        assert!(matches!(one, FetchOne::End));
        assert!(
            resp.is_empty(),
            "{} bytes left for the next operation to trip over",
            resp.len()
        );
    }
}

/// Tests of the batch/blob paths against a scripted, Firebird-shaped peer on a
/// loopback socket (no real server, no database). The peer reproduces what
/// server.cpp does for the ops involved: rows (and, at protocol 19, the
/// op_inline_blob packets ahead of them) in answer to op_fetch; open /
/// get_segment (segments framed `u16le len + bytes`, EOF reported through
/// handle 2 — also for requests past EOF) / close served strictly in request
/// order, each close answered at once. Pipelining falls out of that order.
#[cfg(test)]
mod pipeline_tests {
    use super::*;
    use rsfbclient_core::charset::UTF_8;
    use std::collections::HashMap;
    use std::io::BufReader;
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Debug)]
    enum Cell {
        Int(i64),
        Blob(Option<u64>),
    }

    /// One op_fetch answer: rows, then a terminator (0 = batch end, 100 = cursor end).
    struct Batch {
        rows: Vec<Vec<Cell>>,
        status: u32,
    }

    #[derive(Default, Debug)]
    struct Stats {
        fetches: usize,
        opens: usize,
        segments: usize,
        closes: usize,
        inlined: usize,
        commits: usize,
    }

    struct FakeServer {
        blobs: HashMap<u64, Vec<u8>>,
        batches: Vec<Batch>,
        /// Largest framed blob inlined ahead of a row (0 = never, protocol < 19).
        inline_size: usize,
        /// Inline blobs the way Firebird 5.0.4 inlines a transliterated text
        /// blob: the info carries the filter's estimate (4× the data) and the
        /// buffer, sized by it, holds the real segments followed by garbage
        /// (FirebirdSQL/firebird#9234).
        inline_overstate: bool,
        /// Longest segment the fake engine stores (forces multi-segment responses).
        seg_max: usize,
        stats: Arc<Mutex<Stats>>,
    }

    fn read_u32(r: &mut impl Read) -> u32 {
        let mut b = [0u8; 4];
        r.read_exact(&mut b).expect("peer closed");
        u32::from_be_bytes(b)
    }

    fn read_u64(r: &mut impl Read) -> u64 {
        let mut b = [0u8; 8];
        r.read_exact(&mut b).unwrap();
        u64::from_be_bytes(b)
    }

    fn read_cstring(r: &mut impl Read) -> Vec<u8> {
        let len = read_u32(r) as usize;
        let padded = (len + 3) & !3;
        let mut b = vec![0u8; padded];
        r.read_exact(&mut b).unwrap();
        b.truncate(len);
        b
    }

    fn op_response(handle: u32, data: &[u8]) -> Vec<u8> {
        let mut b = BytesMut::new();
        b.put_u32(WireOp::Response as u32);
        b.put_u32(handle);
        b.put_u64(0);
        b.put_wire_bytes(data);
        b.put_u32(ibase::isc_arg_end);
        b.to_vec()
    }

    fn op_error(gds_code: u32) -> Vec<u8> {
        let mut b = BytesMut::new();
        b.put_u32(WireOp::Response as u32);
        b.put_u32(0);
        b.put_u64(0);
        b.put_wire_bytes(&[]);
        b.put_u32(ibase::isc_arg_gds);
        b.put_u32(gds_code);
        b.put_u32(ibase::isc_arg_end);
        b.to_vec()
    }

    fn frame(segments: &[&[u8]]) -> Vec<u8> {
        let mut data = BytesMut::new();
        for seg in segments {
            data.put_u16_le(seg.len() as u16);
            data.put_slice(seg);
        }
        data.to_vec()
    }

    /// `isc_info_blob_*` clumplets as `rem_port::sendInlineBlob` sends them
    fn blob_info(total: usize, segments: usize, max_segment: usize) -> Vec<u8> {
        let mut b = Vec::new();
        for (tag, value) in [
            (ibase::isc_info_blob_num_segments, segments),
            (ibase::isc_info_blob_max_segment, max_segment),
            (ibase::isc_info_blob_total_length, total),
        ] {
            b.push(tag as u8);
            b.extend_from_slice(&4u16.to_le_bytes());
            b.extend_from_slice(&(value as u32).to_le_bytes());
        }
        b.extend_from_slice(&[ibase::isc_info_blob_type as u8, 1, 0, 0]);
        b.push(ibase::isc_info_end as u8);
        b
    }

    impl FakeServer {
        fn serve(mut self, stream: TcpStream) {
            let mut rd = BufReader::new(stream.try_clone().unwrap());
            let mut wr = stream;
            // blob handle -> (blob id, read position)
            let mut open: HashMap<u32, (u64, usize)> = HashMap::new();
            let mut next_handle = 100u32;
            let mut batches = self.batches.drain(..).collect::<Vec<_>>().into_iter();

            loop {
                let mut op = [0u8; 4];
                if rd.read_exact(&mut op).is_err() {
                    return; // client went away
                }
                let op = u32::from_be_bytes(op);

                if op == WireOp::Fetch as u32 {
                    let _stmt = read_u32(&mut rd);
                    let _blr = read_cstring(&mut rd);
                    let _msg = read_u32(&mut rd);
                    let _count = read_u32(&mut rd);
                    self.stats.lock().unwrap().fetches += 1;
                    let batch = batches.next().expect("more op_fetch than scripted batches");
                    let mut out = BytesMut::new();
                    for row in &batch.rows {
                        // Inline blobs ride ahead of the row that references them.
                        for cell in row {
                            if self.inline_size == 0 {
                                break;
                            }
                            if let Cell::Blob(Some(id)) = cell {
                                let Some(data) = self.blobs.get(id) else {
                                    continue;
                                };
                                let segments = data.chunks(self.seg_max.max(1)).count();
                                let mut total = data.len();
                                let mut max_segment = data.len().min(self.seg_max);
                                let mut framed = self.framed_whole(data);
                                if self.inline_overstate && total > 0 {
                                    total *= 4;
                                    max_segment *= 4;
                                    // What followed the real segment on the wire in
                                    // fernandobatels/rsfbclient#197
                                    let garbage = [0, 0, 0, 8, 5, 2, 4, 0, 0, 0, 0xff, 0x4c];
                                    while framed.len() < total + 2 * segments {
                                        framed.push(garbage[framed.len() % garbage.len()]);
                                    }
                                }
                                if framed.len() <= self.inline_size {
                                    out.put_u32(WireOp::InlineBlob as u32);
                                    out.put_u32(1); // transaction id
                                    out.put_u64(*id);
                                    out.put_wire_bytes(&blob_info(total, segments, max_segment));
                                    out.put_wire_bytes(&framed);
                                    self.stats.lock().unwrap().inlined += 1;
                                }
                            }
                        }
                        out.put_u32(WireOp::FetchResponse as u32);
                        out.put_u32(0); // status
                        out.put_u32(1); // messages
                        let mut bitmap = vec![0u8; ((row.len() + 7) / 8 + 3) & !3];
                        for (i, cell) in row.iter().enumerate() {
                            if matches!(cell, Cell::Blob(None)) {
                                bitmap[i / 8] |= 1 << (i % 8);
                            }
                        }
                        out.put_slice(&bitmap);
                        for cell in row {
                            match cell {
                                Cell::Int(v) => out.put_i64(*v),
                                Cell::Blob(Some(id)) => out.put_u64(*id),
                                Cell::Blob(None) => {}
                            }
                        }
                    }
                    out.put_u32(WireOp::FetchResponse as u32);
                    out.put_u32(batch.status);
                    out.put_u32(0);
                    wr.write_all(&out).unwrap();
                } else if op == WireOp::OpenBlob as u32 {
                    let _tr = read_u32(&mut rd);
                    let id = read_u64(&mut rd);
                    self.stats.lock().unwrap().opens += 1;
                    if self.blobs.contains_key(&id) {
                        let h = next_handle;
                        next_handle += 1;
                        open.insert(h, (id, 0));
                        wr.write_all(&op_response(h, &[])).unwrap();
                    } else {
                        wr.write_all(&op_error(335544329)).unwrap(); // invalid BLOB ID
                    }
                } else if op == WireOp::GetSegment as u32 {
                    let h = read_u32(&mut rd);
                    let mut buffer_length = read_u32(&mut rd) as usize;
                    let _seg = read_cstring(&mut rd);
                    self.stats.lock().unwrap().segments += 1;
                    let (id, pos) = open.get_mut(&h).expect("get_segment on unknown handle");
                    let data = &self.blobs[id];
                    // rem_port::get_segment: pack segments while the buffer has room;
                    // a getSegment that finds no data sets state 2 (EOF).
                    let mut out = Vec::new();
                    let mut state = 0u32;
                    while buffer_length > 2 {
                        buffer_length -= 2;
                        if *pos >= data.len() {
                            state = 2;
                            break;
                        }
                        let take = (data.len() - *pos).min(self.seg_max).min(buffer_length);
                        out.extend_from_slice(&(take as u16).to_le_bytes());
                        out.extend_from_slice(&data[*pos..*pos + take]);
                        *pos += take;
                        buffer_length -= take;
                    }
                    wr.write_all(&op_response(state, &out)).unwrap();
                } else if op == WireOp::CloseBlob as u32 {
                    let h = read_u32(&mut rd);
                    assert!(
                        open.remove(&h).is_some(),
                        "close of unknown blob handle {h}"
                    );
                    self.stats.lock().unwrap().closes += 1;
                    wr.write_all(&op_response(0, &[])).unwrap(); // end_blob: never deferred
                } else if op == WireOp::Commit as u32 {
                    let _tr = read_u32(&mut rd);
                    self.stats.lock().unwrap().commits += 1;
                    assert!(open.is_empty(), "commit with blobs still open: {open:?}");
                    wr.write_all(&op_response(0, &[])).unwrap();
                } else {
                    panic!("fake server: unexpected op {op}");
                }
            }
        }

        fn framed_whole(&self, data: &[u8]) -> Vec<u8> {
            let segs: Vec<&[u8]> = data.chunks(self.seg_max.max(1)).collect();
            frame(&segs)
        }
    }

    /// Connects a client to `server` running on its own thread.
    fn connect_to(server: FakeServer, version: ProtocolVersion) -> FirebirdWireConnection {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            server.serve(stream);
        });
        let socket = TcpStream::connect(addr).unwrap();
        socket.set_nodelay(true).unwrap();

        FirebirdWireConnection {
            socket: FbStream::plain(socket),
            version,
            buff: vec![0; READ_BUFFER_LEN].into_boxed_slice(),
            pending: Bytes::new(),
            lazy_count: 0,
            desynced: false,
            blob_limits: BlobLimits::default(),
            blob_budget: usize::MAX,
            inline_blob_size: if version >= ProtocolVersion::V19 {
                65535
            } else {
                0
            },
            charset: UTF_8,
            auth_plugin: None,
            srp_key: [0; 32],
            event_channel: None,
            next_event_id: 1,
        }
    }

    fn stmt(cols: &[(&str, i16)]) -> StmtHandleData {
        let xsqlda: Vec<XSqlVar> = cols
            .iter()
            .map(|(name, subtype)| XSqlVar {
                sqltype: if *subtype < 0 {
                    ibase::SQL_INT64 as i16 + 1
                } else {
                    ibase::SQL_BLOB as i16 + 1
                },
                sqlsubtype: (*subtype).max(0),
                alias_name: (*name).into(),
                ..Default::default()
            })
            .collect();
        StmtHandleData {
            handle: StmtHandle(7),
            xsqlda,
            blr: Bytes::new(),
            param_count: 0,
            prefetched: VecDeque::new(),
            fetch_error: None,
            cursor_eof: false,
            has_blob: true,
            blob_rows: 1,
        }
    }

    fn text(c: &Column) -> &str {
        match &c.value {
            SqlType::Text(t) => t,
            other => panic!("{}: expected text, got {other:?}", c.name),
        }
    }

    fn binary(c: &Column) -> &[u8] {
        match &c.value {
            SqlType::Binary(b) => b,
            other => panic!("{}: expected binary, got {other:?}", c.name),
        }
    }

    fn fetch_all(conn: &mut FirebirdWireConnection, st: &mut StmtHandleData) -> Vec<Vec<Column>> {
        let mut tr = TrHandle(1);
        let mut rows = Vec::new();
        while let Some(row) = conn.fetch(&mut tr, st).unwrap() {
            rows.push(row);
        }
        rows
    }

    fn big(n: usize, seed: u8) -> Vec<u8> {
        (0..n)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
            .collect()
    }

    /// `n` bytes of ASCII (valid in any charset) for text blobs.
    fn big_text(n: usize) -> Vec<u8> {
        (0..n).map(|i| b'a' + (i % 26) as u8).collect()
    }

    /// Text, binary, NULL, empty, multi-segment, exactly-one-buffer and
    /// several-round-trip blobs across two batches, with the same blob id
    /// used twice. Then a commit, which only succeeds if every lazily-closed
    /// handle's response was consumed in order.
    #[test]
    fn batch_blobs_resolve_through_the_pipeline_and_leave_the_stream_in_sync() {
        let stats = Arc::new(Mutex::new(Stats::default()));
        let mut blobs = HashMap::new();
        blobs.insert(1, "procedure source — ação".as_bytes().to_vec());
        blobs.insert(2, big(200_000, 3)); // several 64 KiB rounds, share ramps 1→2→4
        blobs.insert(3, big_text(65533)); // fills one buffer exactly: EOF only on the next request
        blobs.insert(4, Vec::new()); // empty blob: EOF with no data
        blobs.insert(5, big(70_000, 9)); // one byte more than a buffer
        let server = FakeServer {
            blobs,
            batches: vec![
                Batch {
                    rows: vec![
                        vec![Cell::Blob(Some(1)), Cell::Int(10), Cell::Blob(Some(2))],
                        vec![Cell::Blob(None), Cell::Int(20), Cell::Blob(Some(4))],
                        vec![Cell::Blob(Some(3)), Cell::Int(30), Cell::Blob(Some(5))],
                    ],
                    status: 0, // more batches follow
                },
                Batch {
                    rows: vec![vec![Cell::Blob(Some(1)), Cell::Int(40), Cell::Blob(None)]],
                    status: 100,
                },
            ],
            inline_size: 0,
            inline_overstate: false,
            seg_max: 30_000,
            stats: stats.clone(),
        };
        let mut conn = connect_to(server, ProtocolVersion::V13);
        let mut st = stmt(&[("SRC", 1), ("N", -1), ("BIN", 0)]);

        let rows = fetch_all(&mut conn, &mut st);
        assert_eq!(rows.len(), 4);

        assert_eq!(text(&rows[0][0]), "procedure source — ação");
        assert!(matches!(rows[0][1].value, SqlType::Integer(10)));
        assert_eq!(binary(&rows[0][2]), &big(200_000, 3)[..]);

        assert!(rows[1][0].value.is_null());
        assert_eq!(rows[1][0].raw_type, ibase::SQL_BLOB);
        assert_eq!(binary(&rows[1][2]), &[] as &[u8]);

        assert_eq!(text(&rows[2][0]).len(), 65533);
        assert_eq!(text(&rows[2][0]).as_bytes(), &big_text(65533)[..]);
        assert_eq!(binary(&rows[2][2]), &big(70_000, 9)[..]);

        assert_eq!(text(&rows[3][0]), "procedure source — ação");
        assert!(rows[3][2].value.is_null());

        // The pending lazy close responses are skipped ahead of the commit's.
        conn.transaction_operation(&mut TrHandle(1), TrOp::Commit)
            .unwrap();

        let s = stats.lock().unwrap();
        assert_eq!(s.fetches, 2);
        assert_eq!(s.opens, 6, "one open per non-NULL blob cell");
        assert_eq!(s.closes, 6, "every handle closed");
        assert_eq!(s.commits, 1);
        // 200 000 B → 4 data responses (64 KiB each) + over-reads from the ramp;
        // 65 533 B → 1 data + 1 EOF; 70 000 → 2; empty → 1; text → 1 (×2).
        assert!(s.segments >= 6 + 4, "{s:?}");
        assert!(s.segments <= 24, "runaway over-reading: {s:?}");
    }

    /// A server with `rows` rows of one 4 MB blob each (the same blob id, one batch).
    fn server_of_big_blobs(rows: usize, stats: Arc<Mutex<Stats>>) -> FakeServer {
        let mut blobs = HashMap::new();
        blobs.insert(1, big(4_000_000, 5));
        FakeServer {
            blobs,
            batches: vec![Batch {
                rows: (0..rows).map(|_| vec![Cell::Blob(Some(1))]).collect(),
                status: 100,
            }],
            inline_size: 0,
            inline_overstate: false,
            seg_max: 30_000,
            stats,
        }
    }

    /// A blob over the cell limit is refused while its segments arrive (the rest of it is never
    /// asked for), and the stream stays in step: the next call works.
    #[test]
    fn a_blob_over_the_cell_limit_is_refused_without_reading_it_to_its_end() {
        let stats = Arc::new(Mutex::new(Stats::default()));
        let mut conn = connect_to(server_of_big_blobs(3, stats.clone()), ProtocolVersion::V13);
        conn.blob_limits = BlobLimits {
            cell: 1_000_000,
            statement: usize::MAX,
        };
        let mut st = stmt(&[("BIN", 0)]);
        let error = conn.fetch(&mut TrHandle(1), &mut st).unwrap_err();
        assert!(matches!(error, FbError::Refused(_)), "{error:?}");
        assert!(error.to_string().contains("BIN"), "{error}");
        assert!(!conn.desynced);
        // Each blob of 134 segments (30 kB each) stopped at the limit, about 34: 3 x 134 would be
        // 402 if they were read to their end.
        assert!(stats.lock().unwrap().segments < 150, "{:?}", stats.lock().unwrap());
        conn.transaction_operation(&mut TrHandle(1), TrOp::Commit).unwrap();
    }

    /// The blobs of one statement share a budget, charged as segments arrive: 50 rows of 4 MB do
    /// not pile up in memory behind a 10 MB budget.
    #[test]
    fn the_blobs_of_a_statement_share_a_budget_charged_as_they_arrive() {
        let stats = Arc::new(Mutex::new(Stats::default()));
        let mut conn = connect_to(server_of_big_blobs(50, stats.clone()), ProtocolVersion::V13);
        conn.blob_limits = BlobLimits {
            cell: usize::MAX,
            statement: 10_000_000,
        };
        conn.blob_budget = 10_000_000;
        let mut st = stmt(&[("BIN", 0)]);
        let mut tr = TrHandle(1);
        let mut rows = 0;
        let error = loop {
            match conn.fetch(&mut tr, &mut st) {
                Ok(Some(_)) => rows += 1,
                Ok(None) => panic!("the budget was not enforced"),
                Err(error) => break error,
            }
        };
        assert!(matches!(error, FbError::Refused(_)), "{error:?}");
        assert!(rows <= 3, "rows before the refusal: {rows}");
        // The 10 MB are 334 segments of 30 kB; 50 blobs read to their end are 6700.
        assert!(stats.lock().unwrap().segments < 400, "{:?}", stats.lock().unwrap());
        assert!(!conn.desynced);
        conn.transaction_operation(&mut TrHandle(1), TrOp::Commit).unwrap();
    }

    /// Rows that are skipped cost no blob at all: no open, no segment.
    #[test]
    fn skipped_rows_never_open_their_blobs() {
        let stats = Arc::new(Mutex::new(Stats::default()));
        let mut conn = connect_to(server_of_big_blobs(30, stats.clone()), ProtocolVersion::V13);
        let mut st = stmt(&[("BIN", 0)]);
        let mut tr = TrHandle(1);
        assert_eq!(conn.skip_rows(&mut tr, &mut st, 25).unwrap(), 25);
        {
            let s = stats.lock().unwrap();
            assert_eq!((s.opens, s.segments), (0, 0), "{s:?}");
        }
        // The five rows left are read in full, blobs and all.
        let rows = fetch_all(&mut conn, &mut st);
        assert_eq!(rows.len(), 5);
        assert_eq!(binary(&rows[0][0]).len(), 4_000_000);
        assert_eq!(stats.lock().unwrap().opens, 5);
        // The cursor is at its end: a skip passes over nothing.
        assert_eq!(conn.skip_rows(&mut tr, &mut st, 10).unwrap(), 0);
        conn.transaction_operation(&mut TrHandle(1), TrOp::Commit).unwrap();
    }

    /// Protocol 19: blobs the server inlines cost no open/get_segment/close at
    /// all; those over the announced size go through the pipeline.
    #[test]
    fn inlined_blobs_skip_the_blob_round_trips() {
        let stats = Arc::new(Mutex::new(Stats::default()));
        let mut blobs = HashMap::new();
        blobs.insert(1, "memo".as_bytes().to_vec());
        blobs.insert(2, big(100_000, 1)); // over 65535 framed: not inlined
        blobs.insert(4, Vec::new());
        let server = FakeServer {
            blobs,
            batches: vec![Batch {
                rows: vec![
                    vec![Cell::Blob(Some(1)), Cell::Blob(Some(2))],
                    vec![Cell::Blob(Some(4)), Cell::Blob(None)],
                ],
                status: 100,
            }],
            inline_size: 65535,
            inline_overstate: false,
            seg_max: 65535,
            stats: stats.clone(),
        };
        let mut conn = connect_to(server, ProtocolVersion::V19);
        let mut st = stmt(&[("MEMO", 1), ("DOC", 0)]);

        let rows = fetch_all(&mut conn, &mut st);
        assert_eq!(rows.len(), 2);
        assert_eq!(text(&rows[0][0]), "memo");
        assert_eq!(binary(&rows[0][1]), &big(100_000, 1)[..]);
        assert_eq!(text(&rows[1][0]), "");
        assert!(rows[1][1].value.is_null());

        conn.transaction_operation(&mut TrHandle(1), TrOp::Commit)
            .unwrap();

        let s = stats.lock().unwrap();
        assert_eq!(s.inlined, 2, "memo and the empty blob were inlined");
        assert_eq!(
            s.opens, 1,
            "only the 100 KB blob went through open/get_segment/close"
        );
        assert_eq!(s.closes, 1);
    }

    /// Firebird 5.0.3 and 5.0.4 inline a transliterated text blob with the
    /// filter's length estimate: the buffer is bigger than the data and ends in
    /// garbage (FirebirdSQL/firebird#9234, fernandobatels/rsfbclient#197). Such
    /// a blob is not trusted: it goes through open/get_segment/close, which
    /// serves it whole, and the stream stays in sync for the commit.
    #[test]
    fn inconsistent_inline_blobs_fall_back_to_the_blob_round_trips() {
        let stats = Arc::new(Mutex::new(Stats::default()));
        let mut blobs = HashMap::new();
        blobs.insert(1, "ABCDEFGHIJ".as_bytes().to_vec());
        blobs.insert(2, big_text(1000));
        blobs.insert(4, Vec::new()); // empty: nothing to overstate, inlined as is
        let server = FakeServer {
            blobs,
            batches: vec![Batch {
                rows: vec![
                    vec![Cell::Blob(Some(1)), Cell::Blob(Some(2))],
                    vec![Cell::Blob(Some(4)), Cell::Blob(None)],
                ],
                status: 100,
            }],
            inline_size: 65535,
            inline_overstate: true,
            seg_max: 65535,
            stats: stats.clone(),
        };
        let mut conn = connect_to(server, ProtocolVersion::V19);
        let mut st = stmt(&[("MEMO", 1), ("DOC", 1)]);

        let rows = fetch_all(&mut conn, &mut st);
        assert_eq!(rows.len(), 2);
        assert_eq!(text(&rows[0][0]), "ABCDEFGHIJ");
        assert_eq!(text(&rows[0][1]).as_bytes(), &big_text(1000)[..]);
        assert_eq!(text(&rows[1][0]), "");
        assert!(rows[1][1].value.is_null());

        conn.transaction_operation(&mut TrHandle(1), TrOp::Commit)
            .unwrap();

        let s = stats.lock().unwrap();
        assert_eq!(s.inlined, 3, "the server inlined every non-NULL blob");
        assert_eq!(
            s.opens, 2,
            "the two overstated blobs went through open/get_segment/close"
        );
        assert_eq!(s.closes, 2);
    }

    /// A server error on one blob of the window (here an invalid id) fails the
    /// fetch, but every outstanding response is drained and the opened handles
    /// closed, so the connection keeps working.
    #[test]
    fn a_blob_error_is_reported_and_the_connection_stays_usable() {
        let stats = Arc::new(Mutex::new(Stats::default()));
        let mut blobs = HashMap::new();
        blobs.insert(1, "ok".as_bytes().to_vec());
        blobs.insert(3, big(70_000, 2));
        let server = FakeServer {
            blobs,
            batches: vec![
                Batch {
                    rows: vec![
                        vec![Cell::Blob(Some(1))],
                        vec![Cell::Blob(Some(99))], // unknown id → invalid BLOB ID on open
                        vec![Cell::Blob(Some(3))],
                    ],
                    status: 0,
                },
                Batch {
                    rows: vec![vec![Cell::Blob(Some(1))]],
                    status: 100,
                },
            ],
            inline_size: 0,
            inline_overstate: false,
            seg_max: 65535,
            stats: stats.clone(),
        };
        let mut conn = connect_to(server, ProtocolVersion::V13);
        let mut st = stmt(&[("SRC", 1)]);
        let mut tr = TrHandle(1);

        // The blobs are read as the rows are asked for: the row before the bad one is served.
        let row = conn.fetch(&mut tr, &mut st).unwrap().expect("a row");
        assert_eq!(text(&row[0]), "ok");
        // The next two rows are read together (the window doubles): the bad id fails them.
        let err = conn.fetch(&mut tr, &mut st).unwrap_err().to_string();
        assert!(err.contains("invalid BLOB ID"), "{err}");

        // Next batch: served correctly, nothing left over from the failed one.
        let row = conn.fetch(&mut tr, &mut st).unwrap().expect("a row");
        assert_eq!(text(&row[0]), "ok");
        assert!(conn.fetch(&mut tr, &mut st).unwrap().is_none());
        conn.transaction_operation(&mut tr, TrOp::Commit).unwrap();

        let s = stats.lock().unwrap();
        assert_eq!(s.opens, 4);
        assert_eq!(
            s.closes, 3,
            "the two handles that did open, plus the second batch's"
        );
        assert_eq!(s.commits, 1);
    }
}

#[test]
#[ignore]
fn connection_test() {
    use rsfbclient_core::charset::UTF_8;

    let db_name = "test.fdb";
    let user = "SYSDBA";
    let pass = "masterkey";

    let (mut conn, _login) =
        FirebirdWireConnection::connect("127.0.0.1", 3050, db_name, user, pass, UTF_8, CONNECT_TIMEOUT, WireCrypt::Enabled).unwrap();

    let mut db_handle = conn
        .attach_database(db_name, user, pass, None, Dialect::D3, false)
        .unwrap();

    let mut tr_handle = conn
        .begin_transaction(&mut db_handle, TransactionConfiguration::default())
        .unwrap();

    let (stmt_type, mut stmt_handle) = conn
        .prepare_statement(
            &mut db_handle,
            &mut tr_handle,
            Dialect::D3,
            "
            SELECT
                1, 'abcdefghij' as tst, rand(), CURRENT_DATE, CURRENT_TIME, CURRENT_TIMESTAMP, -1, -2, -3, -4, -5, 1, 2, 3, 4, 5, 0 as last
            FROM RDB$DATABASE where 1 = ?
            ",
            // "
            // SELECT cast(1 as bigint), cast('abcdefghij' as varchar(10)) as tst FROM RDB$DATABASE UNION ALL
            // SELECT cast(2 as bigint), cast('abcdefgh' as varchar(10)) as tst FROM RDB$DATABASE UNION ALL
            // SELECT cast(3 as bigint), cast('abcdef' as varchar(10)) as tst FROM RDB$DATABASE UNION ALL
            // SELECT cast(4 as bigint), cast(null as varchar(10)) as tst FROM RDB$DATABASE UNION ALL
            // SELECT cast(null as bigint), cast('abcd' as varchar(10)) as tst FROM RDB$DATABASE
            // ",
        )
        .unwrap();

    println!("Statement type: {:?}", stmt_type);

    let params = match rsfbclient_core::IntoParams::to_params((1,)) {
        rsfbclient_core::ParamsType::Positional(params) => params,
        _ => unreachable!(),
    };

    conn.execute(&mut tr_handle, &mut stmt_handle, &params)
        .unwrap();

    loop {
        let resp = conn.fetch(&mut tr_handle, &mut stmt_handle).unwrap();

        if resp.is_none() {
            break;
        }
        println!("Fetch Resp: {:#?}", resp);
    }

    std::thread::sleep(std::time::Duration::from_millis(100));
}

#[cfg(test)]
#[path = "fetch.rs"]
mod fetch;

#[cfg(test)]
mod cursor_execution_tests {
    use super::*;
    use rsfbclient_core::charset::UTF_8;
    use std::net::TcpListener;

    #[test]
    fn cursor_execute_consumes_its_status_without_requesting_record_counts() {
        for (version, buffer_size, fail) in [
            (ProtocolVersion::V13, 1, false),
            (ProtocolVersion::V13, 1, true),
            (ProtocolVersion::V19, 4096, false),
            (ProtocolVersion::V19, 4096, true),
        ] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let (mut peer, _) = listener.accept().unwrap();
            peer.set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let server = std::thread::spawn(move || {
                let mut header = [0u8; 16];
                peer.read_exact(&mut header).unwrap();
                assert_eq!(&header[..4], &(WireOp::Execute as u32).to_be_bytes());
                let blr_length = u32::from_be_bytes(header[12..16].try_into().unwrap()) as usize;
                let tail = if version >= ProtocolVersion::V19 {
                    12
                } else {
                    0
                };
                let mut rest = vec![0; (blr_length + 3) / 4 * 4 + 8 + tail];
                peer.read_exact(&mut rest).unwrap();
                let mut status = BytesMut::new();
                status.put_u32(WireOp::Response as u32);
                status.put_u32(0);
                status.put_u64(0);
                status.put_wire_bytes(&[]);
                if fail {
                    status.put_u32(ibase::isc_arg_gds);
                    status.put_u32(335544321); // arithmetic error
                }
                status.put_u32(ibase::isc_arg_end);
                peer.write_all(&status).unwrap();
                let mut next = [0u8; 12];
                peer.read_exact(&mut next).unwrap();
                assert_eq!(
                    &next[..4],
                    &(WireOp::FreeStatement as u32).to_be_bytes(),
                    "Opening a cursor must not send an intervening info_sql request"
                );
            });
            let mut conn = FirebirdWireConnection {
                socket: FbStream::plain(socket),
                version,
                buff: vec![0; buffer_size].into_boxed_slice(),
                pending: Bytes::new(),
                lazy_count: 0,
                desynced: false,
                blob_limits: BlobLimits::default(),
                blob_budget: usize::MAX,
                inline_blob_size: 0,
                charset: UTF_8,
                auth_plugin: None,
                srp_key: [0; 32],
                event_channel: None,
                next_event_id: 1,
            };
            let mut stmt = StmtHandleData {
                handle: StmtHandle(23),
                xsqlda: vec![],
                blr: Bytes::new(),
                param_count: 0,
                prefetched: VecDeque::from([PrefetchedRow::Ready(vec![])]),
                cursor_eof: true,
                fetch_error: Some("previous fetch failed".into()),
                has_blob: false,
                blob_rows: 1,
            };
            let result = conn.execute_cursor(&mut TrHandle(7), &mut stmt, &[]);
            assert_eq!(result.is_err(), fail);
            if fail {
                assert!(result
                    .unwrap_err()
                    .to_string()
                    .contains("arithmetic exception"));
            }
            assert!(stmt.prefetched.is_empty());
            assert!(!stmt.cursor_eof);
            assert!(stmt.fetch_error.is_none());
            conn.free_statement(&mut stmt, FreeStmtOp::Close).unwrap();
            server.join().unwrap();
        }
    }
}

#[cfg(test)]
mod out_of_step_tests {
    use super::*;
    use rsfbclient_core::charset::UTF_8;
    use std::net::{TcpListener, TcpStream};

    /// A client attached (as far as the wire goes) to a peer that answers every request with one
    /// op code nobody expects, whatever was asked.
    fn client_of_a_confused_peer() -> RustFbClient {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 4096];
            while stream.read(&mut request).is_ok_and(|len| len > 0) {
                stream.write_all(&0x7777_u32.to_be_bytes()).unwrap();
            }
        });
        let socket = TcpStream::connect(addr).unwrap();
        let connection = FirebirdWireConnection {
            socket: FbStream::plain(socket),
            version: ProtocolVersion::V13,
            buff: vec![0; READ_BUFFER_LEN].into_boxed_slice(),
            pending: Bytes::new(),
            lazy_count: 0,
            desynced: false,
            blob_limits: BlobLimits::default(),
            blob_budget: usize::MAX,
            inline_blob_size: 0,
            charset: UTF_8,
            auth_plugin: None,
            srp_key: [0; 32],
            event_channel: None,
            next_event_id: 1,
        };
        RustFbClient {
            conn: Some(connection),
            charset: UTF_8,
        }
    }

    fn statement() -> StmtHandleData {
        StmtHandleData {
            handle: StmtHandle(7),
            xsqlda: Vec::new(),
            blr: Bytes::new(),
            param_count: 0,
            prefetched: VecDeque::new(),
            cursor_eof: false,
            fetch_error: None,
            has_blob: false,
            blob_rows: 1,
        }
    }

    /// A reply that is not the one expected leaves the stream at an unknown place, whichever call
    /// read it: the client is closed, and the driver sees "not connected" from then on.
    #[test]
    fn an_unexpected_op_code_closes_the_client_whichever_call_read_it() {
        let mut db = DbHandle(1);
        let mut tr = TrHandle(2);

        let mut client = client_of_a_confused_peer();
        let error = client
            .execute(&mut db, &mut tr, &mut statement(), Vec::new())
            .unwrap_err();
        assert!(error.to_string().contains("could not be read to the end"), "{error}");
        assert!(!client.is_attached());
        let later = client.transaction_operation(&mut tr, TrOp::Commit).unwrap_err().to_string();
        assert!(later.contains("not connected"), "{later}");

        // The same for the calls that were not covered before.
        let mut client = client_of_a_confused_peer();
        client.transaction_operation(&mut tr, TrOp::Commit).unwrap_err();
        assert!(!client.is_attached());

        let mut client = client_of_a_confused_peer();
        client.info_sql(&mut statement(), &[1]).unwrap_err();
        assert!(!client.is_attached());

        let mut client = client_of_a_confused_peer();
        assert!(client
            .prepare_statement(&mut db, &mut tr, Dialect::D3, "SELECT 1 FROM RDB$DATABASE")
            .is_err());
        assert!(!client.is_attached());
    }

    /// An error the server reported is a whole reply, read to its end: the client stays.
    #[test]
    fn a_server_error_keeps_the_client_and_a_failed_read_closes_it() {
        let mut client = client_of_a_confused_peer();
        let server_error = FbError::Sql {
            msg: "refused".into(),
            code: -104,
            diagnostics: Default::default(),
        };
        assert!(matches!(
            client.close_if_desynced::<()>(Err(server_error)),
            Err(FbError::Sql { .. })
        ));
        assert!(client.is_attached());
        client.conn.as_mut().unwrap().desynced = true;
        let lost = client.close_if_desynced::<()>(Err("Connection closed by the server".into()));
        assert!(lost.unwrap_err().to_string().contains("could not be read to the end"));
        assert!(!client.is_attached());
        assert!(client.close_if_desynced(Ok(1)).is_ok());
    }
}

#[cfg(test)]
mod connect_tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn connect_tcp_enables_keep_alive() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let socket = connect_tcp(&addr.ip().to_string(), addr.port(), CONNECT_TIMEOUT).unwrap();
        assert!(socket2::SockRef::from(&socket).keepalive().unwrap());
    }

    /// A peer that takes the connect packet and answers `reply`, then closes.
    fn peer_answering(reply: Vec<u8>) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut packet = [0u8; 4096];
            let _ = stream.read(&mut packet);
            stream.write_all(&reply).unwrap();
            // Whatever follows the accept is not answered.
            let _ = stream.read(&mut packet);
        });
        port
    }

    fn accept_data(authenticated: bool) -> Vec<u8> {
        let mut reply = BytesMut::new();
        reply.put_u32(WireOp::AcceptData as u32);
        reply.put_u32(ProtocolVersion::V13 as u32);
        reply.put_u32(1); // architecture
        reply.put_u32(5); // type
        reply.put_wire_bytes(&[]); // no SRP data
        reply.put_wire_bytes(b"Srp256");
        reply.put_u32(u32::from(authenticated));
        reply.put_wire_bytes(&[]);
        reply.to_vec()
    }

    fn plain_accept() -> Vec<u8> {
        let mut reply = BytesMut::new();
        reply.put_u32(WireOp::Accept as u32);
        reply.put_u32(ProtocolVersion::V13 as u32);
        reply.put_u32(1);
        reply.put_u32(5);
        reply.to_vec()
    }

    /// `wire_crypt=required` is the client's own demand: a peer that accepts without ever switching
    /// Arc4 on is refused, whatever it answers, and a client that did not ask for it goes on.
    #[test]
    fn required_wire_encryption_refuses_a_peer_that_never_sets_it_up() {
        for reply in [accept_data(true), plain_accept()] {
            let port = peer_answering(reply.clone());
            let error = FirebirdWireConnection::connect(
                "127.0.0.1",
                port,
                "db",
                "user",
                "pass",
                rsfbclient_core::charset::UTF_8,
                Duration::from_secs(5),
                WireCrypt::Required,
            )
            .err()
            .expect("an unencrypted session must be refused");
            assert!(error.to_string().contains("did not set it up"), "{error}");

            let port = peer_answering(reply);
            let connection = FirebirdWireConnection::connect(
                "127.0.0.1",
                port,
                "db",
                "user",
                "pass",
                rsfbclient_core::charset::UTF_8,
                Duration::from_secs(5),
                WireCrypt::Enabled,
            );
            assert!(connection.is_ok(), "{:?}", connection.err());
        }
    }

    /// An `op_accept_data` without the salt and key (Firebird 3 without encryption) leaves the login
    /// to the attach: nothing is sent before it, the server's `op_cont_auth` in the reply gets the
    /// public key, and one that asks again is refused rather than answered for ever.
    #[test]
    fn an_accept_without_login_data_leaves_the_login_to_the_attach() {
        fn cont_auth_reply() -> Vec<u8> {
            let mut reply = BytesMut::new();
            reply.put_u32(WireOp::ContAuth as u32);
            reply.put_wire_bytes(&[]);
            reply.put_wire_bytes(b"Srp");
            reply.put_wire_bytes(b"Srp");
            reply.put_wire_bytes(&[]);
            reply.to_vec()
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let peer = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut packet = [0u8; 4096];
            let _ = stream.read(&mut packet);
            let mut accept = BytesMut::new();
            accept.put_u32(WireOp::AcceptData as u32);
            accept.put_u32(ProtocolVersion::V13 as u32);
            accept.put_u32(1);
            accept.put_u32(5);
            accept.put_wire_bytes(&[]);
            accept.put_wire_bytes(b"Srp");
            accept.put_u32(0);
            accept.put_wire_bytes(&[]);
            stream.write_all(&accept).unwrap();
            // The attach request comes first (with an empty item of login data), then its answer.
            let attach = stream.read(&mut packet).unwrap();
            assert_eq!(&packet[..4], &(WireOp::Attach as u32).to_be_bytes());
            assert!(attach > 0);
            stream.write_all(&cont_auth_reply()).unwrap();
            let answer = stream.read(&mut packet).unwrap();
            assert_eq!(&packet[..4], &(WireOp::ContAuth as u32).to_be_bytes());
            stream.write_all(&cont_auth_reply()).unwrap();
            answer
        });
        let mut connection = FirebirdWireConnection::connect(
            "127.0.0.1",
            port,
            "db",
            "USER",
            "pass",
            rsfbclient_core::charset::UTF_8,
            Duration::from_secs(5),
            WireCrypt::Disabled,
        )
        .unwrap()
        .0;
        let error = connection
            .attach_database("db", "USER", "pass", None, Dialect::D3, false)
            .expect_err("a server that asks again is refused");
        assert!(error.to_string().contains("asked for the login again"), "{error}");
        // What went out is the public key, in hex.
        assert!(peer.join().unwrap() > 64);
    }

    /// The login has one deadline, not one per read: a peer that sends its answer a byte at a
    /// time keeps every single read inside the limit, and the login still ends on time.
    #[test]
    fn a_login_that_is_answered_a_byte_at_a_time_ends_at_the_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let reply = plain_accept();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut packet = [0u8; 4096];
            let _ = stream.read(&mut packet);
            for byte in reply {
                std::thread::sleep(Duration::from_millis(300));
                if stream.write_all(&[byte]).is_err() {
                    break;
                }
            }
        });
        let started = Instant::now();
        let error = FirebirdWireConnection::connect(
            "127.0.0.1",
            port,
            "db",
            "user",
            "pass",
            rsfbclient_core::charset::UTF_8,
            Duration::from_millis(1000),
            WireCrypt::Enabled,
        )
        .err()
        .expect("the answer takes 4.8 s");
        assert!(started.elapsed() < Duration::from_millis(2500), "{:?}", started.elapsed());
        assert!(error.to_string().contains("did not finish within"), "{error}");
    }

    #[test]
    fn a_bounded_read_on_a_silent_peer_fails_in_time() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let socket = connect_tcp(&addr.ip().to_string(), addr.port(), CONNECT_TIMEOUT).unwrap();
        let (_peer, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        let started = std::time::Instant::now();
        let mut buf = [0u8; 1];
        assert!((&socket).read(&mut buf).is_err());
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
