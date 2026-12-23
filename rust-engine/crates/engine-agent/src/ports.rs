//! The traits a front end implements, and the plain types they exchange with
//! the tool layer. Nothing here knows about keychains, tunnels or a UI.

use crate::access::{AgentAccess, ConnectionTypeInfo};
use crate::cancel::CancelToken;
use crate::error::AgentError;
use crate::limits::Limits;
use crate::policy::{ApprovalLevel, ChangeKind};
use crate::result::QueryResult;
use crate::secret::SecretText;
use crate::table::TableDescription;
use crate::tools::{AddConnectionRequest, SkippedConnection, UpdateConnectionRequest, UpdatedConnection};
use engine_driver_api::sql::{SchemaObjectKind, SchemaObjectRef};
use engine_driver_kit::sql::SqlLexOptions;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;

/// The database engine behind a connection (the driver id).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConnectionKind {
    PostgreSql,
    MySql,
    MariaDb,
    Sqlite,
    ClickHouse,
    MongoDb,
    Redis,
    DuckDb,
    /// SQL Server (driver id `mssql`).
    Mssql,
    Oracle,
    Db2,
    /// Firebird 3 and later (driver id `firebird`).
    Firebird,
    /// Trino (driver id `trino`): a query engine over catalogs of other systems.
    Trino,
    /// Apache Cassandra and ScyllaDB (driver id `cassandra`): CQL over a keyspace of tables.
    Cassandra,
    /// Elasticsearch and OpenSearch (driver id `elasticsearch`): SQL and console requests over a cluster of indices.
    Elasticsearch,
    /// Apache Kafka (driver id `kafka`): a text language of commands over topics, consumer groups and brokers (`engine_driver_kit::kafka`).
    Kafka,
    /// NATS (driver id `nats`): JetStream streams, Key-Value buckets and Object stores, and core publish/request.
    Nats,
    /// Amazon DynamoDB (driver id `dynamodb`): PartiQL and a few table commands over the tables of one region.
    Dynamodb,
}

impl ConnectionKind {
    /// Every kind, in declaration order. The test that walks the app's own connection kinds
    /// (`engine-connect`) maps each of them to one of these, so a kind added to the app cannot be
    /// forgotten here.
    pub const ALL: [Self; 18] = [
        Self::PostgreSql,
        Self::MySql,
        Self::MariaDb,
        Self::Sqlite,
        Self::ClickHouse,
        Self::MongoDb,
        Self::Redis,
        Self::DuckDb,
        Self::Mssql,
        Self::Oracle,
        Self::Db2,
        Self::Firebird,
        Self::Trino,
        Self::Cassandra,
        Self::Elasticsearch,
        Self::Kafka,
        Self::Nats,
        Self::Dynamodb,
    ];

    pub const fn driver_id(self) -> &'static str {
        match self {
            Self::PostgreSql => "postgresql",
            Self::MySql => "mysql",
            Self::MariaDb => "mariadb",
            Self::Sqlite => "sqlite",
            Self::ClickHouse => "clickhouse",
            Self::MongoDb => "mongodb",
            Self::Redis => "redis",
            Self::DuckDb => "duckdb",
            Self::Mssql => "mssql",
            Self::Oracle => "oracle",
            Self::Db2 => "db2",
            Self::Firebird => "firebird",
            Self::Trino => "trino",
            Self::Cassandra => "cassandra",
            Self::Elasticsearch => "elasticsearch",
            Self::Kafka => "kafka",
            Self::Nats => "nats",
            Self::Dynamodb => "dynamodb",
        }
    }

    pub fn from_driver_id(id: &str) -> Option<Self> {
        Some(match id {
            "postgresql" => Self::PostgreSql,
            "mysql" => Self::MySql,
            "mariadb" => Self::MariaDb,
            "sqlite" => Self::Sqlite,
            "clickhouse" => Self::ClickHouse,
            "mongodb" => Self::MongoDb,
            "redis" => Self::Redis,
            "duckdb" => Self::DuckDb,
            "mssql" => Self::Mssql,
            "oracle" => Self::Oracle,
            "db2" => Self::Db2,
            "firebird" => Self::Firebird,
            "trino" => Self::Trino,
            "cassandra" => Self::Cassandra,
            "elasticsearch" => Self::Elasticsearch,
            "kafka" => Self::Kafka,
            "nats" => Self::Nats,
            "dynamodb" => Self::Dynamodb,
            _ => return None,
        })
    }

    /// The statement language the agent tools speak for this engine.
    pub const fn language(self) -> Language {
        match self {
            Self::PostgreSql
            | Self::MySql
            | Self::MariaDb
            | Self::Sqlite
            | Self::ClickHouse
            | Self::DuckDb
            | Self::Mssql
            | Self::Oracle
            | Self::Db2
            | Self::Firebird
            | Self::Trino
            | Self::Cassandra
            | Self::Elasticsearch
            | Self::Kafka
            | Self::Dynamodb => Language::Sql,
            Self::Redis => Language::Redis,
            Self::MongoDb => Language::Mongo,
            // Read and changed through `nats_read` and `nats_write`: no statement text.
            Self::Nats => Language::Other,
        }
    }

    /// Lexer settings of the dialect, for the statement classifier.
    pub const fn lex_options(self) -> Option<SqlLexOptions> {
        Some(match self {
            Self::MySql => SqlLexOptions::mysql(),
            Self::MariaDb => SqlLexOptions::mariadb(),
            Self::Sqlite => SqlLexOptions::sqlite(),
            Self::ClickHouse => SqlLexOptions::clickhouse(),
            Self::PostgreSql => SqlLexOptions::postgres(),
            // DuckDB's own PEG tokenizer: dollar quotes, `E'..'` strings, nested block comments and
            // `` `..` `` names (a lexer that missed them could be made to read a `'` as a string).
            Self::DuckDb => SqlLexOptions::duckdb(),
            Self::Mssql => SqlLexOptions::mssql(),
            Self::Oracle => SqlLexOptions::oracle(),
            Self::Db2 => SqlLexOptions::db2(),
            Self::Firebird => SqlLexOptions::firebird(),
            Self::Trino => SqlLexOptions::trino(),
            Self::Cassandra => SqlLexOptions::cassandra(),
            Self::Elasticsearch => SqlLexOptions::elasticsearch(),
            // PartiQL: `'..'` text and `".."` names with doubled quotes, no escapes, `--` and `/* */` comments, as Trino reads them.
            Self::Dynamodb => SqlLexOptions::trino(),
            // Quotes and comments as the Kafka language writes them: `'..'` text, `"..` names, `--` and `/* */` comments.
            Self::Kafka => SqlLexOptions::postgres(),
            Self::MongoDb | Self::Redis | Self::Nats => return None,
        })
    }

    /// The engine keeps a transaction on the one session that began it, so `begin_transaction`
    /// can give an agent a session of its own (PostgreSQL, MySQL, MariaDB, SQLite, DuckDB, SQL
    /// Server, Oracle, Db2, Firebird). ClickHouse, MongoDB and Redis have none that fits, nor has Trino (a transaction
    /// is the client's, and many connectors take none), Cassandra (CQL has no transaction), Elasticsearch and OpenSearch (a request is one atomic call), Kafka (a command is one request) or DynamoDB (no interactive transaction).
    pub const fn supports_transactions(self) -> bool {
        matches!(
            self,
            Self::PostgreSql
                | Self::MySql
                | Self::MariaDb
                | Self::Sqlite
                | Self::DuckDb
                | Self::Mssql
                | Self::Oracle
                | Self::Db2
                | Self::Firebird
        )
    }

    /// Human name for messages.
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::PostgreSql => "PostgreSQL",
            Self::MySql => "MySQL",
            Self::MariaDb => "MariaDB",
            Self::Sqlite => "SQLite",
            Self::ClickHouse => "ClickHouse",
            Self::MongoDb => "MongoDB",
            Self::Redis => "Redis",
            Self::DuckDb => "DuckDB",
            Self::Mssql => "SQL Server",
            Self::Oracle => "Oracle",
            Self::Db2 => "Db2",
            Self::Firebird => "Firebird",
            Self::Trino => "Trino",
            Self::Cassandra => "Cassandra",
            Self::Elasticsearch => "Elasticsearch",
            Self::Kafka => "Kafka",
            Self::Nats => "NATS",
            Self::Dynamodb => "DynamoDB",
        }
    }
}

/// What kind of text `execute_*` tools may send to a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    Sql,
    Redis,
    /// MongoDB: `execute_query` takes shell commands (`db.orders.find({})`); `mongo_find`,
    /// `mongo_aggregate` and `mongo_count` read; `mongo_insert`, `mongo_update` and `mongo_delete`
    /// write.
    Mongo,
    /// Browse only (no execute tool). No engine has it today.
    Other,
}

/// An opaque fingerprint of everything that decides where and how a connection goes (address,
/// kind, tunnel, type, overrides). The front end computes it (a hash, not reversible to the
/// address); the layer closes a session opened under another revision, so an edited connection is
/// never served by a session to the old target. `UNKNOWN` (the default) is never compared. It is
/// not serialized, not shown to the model and prints nothing in `Debug`.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Revision(u64);

impl Revision {
    pub const UNKNOWN: Self = Self(0);

    /// `0` is reserved for "unknown".
    pub const fn new(value: u64) -> Self {
        Self(if value == 0 { 1 } else { value })
    }

    /// Both known and different.
    pub(crate) fn differs_from(self, other: Self) -> bool {
        self.0 != 0 && other.0 != 0 && self.0 != other.0
    }
}

impl std::fmt::Debug for Revision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Revision(<opaque>)")
    }
}

/// Names one open of a session: the layer numbers its opens (`1`, `2`, ...) and hands the number to
/// [`SessionProvider::open_generation`] and, when the session ends, to
/// [`SessionProvider::close_generation`], so a provider can tell which of two sessions of one
/// connection a close is for: closing the older one never drops what the newer one built (a
/// tunnel). `UNTAGGED` is what a caller that does not number its opens uses. Opaque to the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct OpenGeneration(u64);

impl OpenGeneration {
    pub const UNTAGGED: Self = Self(0);

    pub const fn new(number: u64) -> Self {
        Self(number)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

/// A saved connection as the tool layer sees it. There is deliberately no
/// URI, password or key here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionInfo {
    pub id: String,
    pub name: String,
    pub kind: ConnectionKind,
    pub connection_type: ConnectionTypeInfo,
    /// The connection's own agent-access setting; `None` = never set.
    #[serde(default)]
    pub agent_access: Option<AgentAccess>,
    /// The connection's effective query timeout, when it has one.
    #[serde(default)]
    pub statement_timeout_secs: Option<u64>,
    /// The databases agents may use on this connection (`None`: every one). Set by the user on the
    /// connection (override `agent.databases`); see [`ToolLayer`](crate::ToolLayer).
    #[serde(default)]
    pub allowed_databases: Option<Vec<String>>,
    /// Where the connection goes, as `host:port/database` (no user, password or path), for the
    /// engines that have a host.
    #[serde(default)]
    pub endpoint: Option<String>,
    /// A Redis connection: how it reaches its servers (`standalone`, `sentinel` or `cluster`); `None` for any other kind.
    #[serde(default)]
    pub mode: Option<String>,
    /// The folders of the sidebar the connection is in, outermost first.
    #[serde(default)]
    pub group: Vec<String>,
    /// The user's note on the connection.
    #[serde(default)]
    pub notes: Option<String>,
    /// The Git project folder the connection comes from (its name), for a project connection;
    /// `None` for one of the user's own saved connections.
    #[serde(default)]
    pub project: Option<String>,
    /// Why the connection is listed but cannot be used now (an untrusted project, an environment
    /// variable that is not set): every tool but `list_connections` refuses it with this text.
    /// Never holds a secret or a path.
    #[serde(default)]
    pub unavailable: Option<String>,
    /// "Ask before agent changes" as it resolves for this connection (its own setting, else its
    /// sidebar folder's, else its type's, else the global one). Use
    /// [`approval_level`](Self::approval_level), which also holds the production clamp.
    #[serde(default)]
    pub approval: ApprovalLevel,
    /// The databases the user marked as production on this connection: a write whose target is in
    /// the list is refused as on a production connection (see
    /// [`ToolLayer`](crate::ToolLayer)). Empty: none.
    #[serde(default)]
    pub production_databases: Vec<String>,
    /// See [`Revision`].
    #[serde(skip)]
    pub revision: Revision,
}

impl ConnectionInfo {
    pub fn effective_access(&self) -> AgentAccess {
        AgentAccess::effective(self.agent_access, &self.connection_type)
    }

    /// The level that applies: [`approval`](Self::approval), except that a production connection is
    /// never `never` (it is `dangerous`), whatever any layer of the settings says.
    pub fn approval_level(&self) -> ApprovalLevel {
        match self.approval {
            ApprovalLevel::Never if self.connection_type.production => ApprovalLevel::Dangerous,
            level => level,
        }
    }

    pub(crate) fn statement_timeout(&self, limits: &Limits) -> Duration {
        self.statement_timeout_secs
            .filter(|seconds| *seconds > 0)
            .map_or(limits.statement_timeout, Duration::from_secs)
    }
}

/// The saved connections. Read on every call, so a setting the user changes
/// takes effect on the next tool call.
pub trait ConnectionCatalog: Send + Sync {
    fn list(&self) -> Vec<ConnectionInfo>;

    fn get(&self, id: &str) -> Option<ConnectionInfo> {
        self.list()
            .into_iter()
            .find(|connection| connection.id == id)
    }

    /// The spelling of `id` that [`list`](Self::list) uses, for a catalog whose store spells one id
    /// in more than one way (upper-case UUIDs on disk, lower-case ones shown). The layer keys its
    /// sessions by this form and applies it to every id it is given (a tool call, `revoke`,
    /// `is_open`), so a caller may use either spelling. Default: the id as it is.
    fn canonical_id(&self, id: &str) -> String {
        id.to_owned()
    }
}

/// Opens driver sessions. The front end owns credentials, SSH tunnels, URI
/// rewriting and driver loading; the tool layer only asks for a session.
pub trait SessionProvider: Send + Sync {
    /// Connects to `connection`. May block (tunnel, TLS, authentication).
    fn open(&self, connection: &ConnectionInfo) -> Result<Arc<dyn Session>, AgentError>;

    /// [`open`](Self::open) for the open numbered `generation`. The layer calls this one. A
    /// provider that builds something around the session (a tunnel) keeps it under
    /// `(connection, generation)` so that [`close_generation`](Self::close_generation) can drop
    /// exactly that. Default: ignores the number and calls `open`.
    fn open_generation(
        &self,
        connection: &ConnectionInfo,
        generation: OpenGeneration,
    ) -> Result<Arc<dyn Session>, AgentError> {
        let _ = generation;
        self.open(connection)
    }

    /// Exact secret values (password, token, key passphrase) `open` will use for
    /// `connection`, known before it connects, so an error that echoes one is
    /// scrubbed. Default: none.
    fn secrets(&self, _connection: &ConnectionInfo) -> Vec<SecretText> {
        Vec::new()
    }

    /// Words that are NOT secret although they may equal one: the connection's user name and
    /// database name. A saved password that equals one of them (`postgres`) is not masked by value
    /// (it would turn `OWNER TO postgres` into `OWNER TO ***` and disclose the password by
    /// comparison); URI user-info and `password=` values are still masked by shape. The layer calls
    /// it right after [`secrets`](Self::secrets), so a provider may reuse what that call read.
    /// Default: none.
    fn plain_words(&self, _connection: &ConnectionInfo) -> Vec<String> {
        Vec::new()
    }

    /// Called after the session was disconnected, to tear down what the front
    /// end built around it (a tunnel). Drops whatever the provider holds for the connection.
    fn close(&self, _connection: &ConnectionInfo) {}

    /// [`close`](Self::close) for the session opened as `generation`: drops what that open built
    /// and nothing a later open of the same connection built. The layer calls this one. Default:
    /// ignores the number and calls `close`.
    fn close_generation(&self, connection: &ConnectionInfo, generation: OpenGeneration) {
        let _ = generation;
        self.close(connection);
    }

    /// Why a transaction cannot be run on a session of its own for `connection` (a SQLite
    /// database that lives in memory for one session only: a second session would not see it),
    /// or `None`. Asked before `begin_transaction` opens that second session. Default: `None`.
    fn transactions_unavailable(&self, _connection: &ConnectionInfo) -> Option<String> {
        None
    }
}

/// What [`Session::control`] sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxControl {
    Begin,
    Commit,
    Rollback,
}

impl TxControl {
    /// The statement the driver runs (the common spelling; see [`sql_for`](Self::sql_for)).
    pub const fn sql(self) -> &'static str {
        match self {
            Self::Begin => "BEGIN",
            Self::Commit => "COMMIT",
            Self::Rollback => "ROLLBACK",
        }
    }

    /// The statement that does this on `kind`. `BEGIN` alone opens a block on SQL Server and a
    /// PL/SQL block on Oracle, and Db2 starts a unit of work with the first statement, so those
    /// three say it the way their drivers read it: SQL Server `BEGIN TRANSACTION`; Oracle `SET
    /// TRANSACTION READ WRITE` (the driver then leaves the commit to the agent); Db2 `BEGIN
    /// TRANSACTION` (the driver stops committing after each statement). Firebird has no `BEGIN`
    /// statement either: `SET TRANSACTION` opens the one the driver then keeps open.
    pub const fn sql_for(self, kind: ConnectionKind) -> &'static str {
        match (self, kind) {
            (Self::Begin, ConnectionKind::Mssql | ConnectionKind::Db2) => "BEGIN TRANSACTION",
            (Self::Begin, ConnectionKind::Oracle) => "SET TRANSACTION READ WRITE",
            (Self::Begin, ConnectionKind::Firebird) => "SET TRANSACTION",
            _ => self.sql(),
        }
    }
}

/// What the layer needs to know about an open session.
#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub kind: ConnectionKind,
    pub language: Language,
    /// Lexer settings for [`Language::Sql`].
    pub lex: Option<SqlLexOptions>,
    /// The navigator has a schema level between database and table.
    pub supports_schemas: bool,
    /// `describe_table` is backed by the driver's table-properties call (else
    /// by the column nodes of the navigator, without keys).
    pub rich_describe: bool,
    /// DuckDB only (not looked at for the other engines): the instance this session runs on has
    /// file access turned off and its configuration locked (`?external_access=off`), so the engine
    /// itself refuses every file, URL, `ATTACH` and `COPY` in agent SQL. Without it no statement
    /// tool runs on a DuckDB session: DuckDB SQL reads files, and a text scan cannot be made
    /// complete.
    pub file_access_locked: bool,
}

/// Which level of the navigator to list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeLevel {
    Databases,
    Schemas,
    Tables,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NodeQuery {
    pub database: Option<String>,
    pub schema: Option<String>,
    pub filter: Option<String>,
    pub cursor: Option<String>,
    pub limit: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Node {
    pub name: String,
    /// `database`, `schema`, `table`, `view`, `materialized_view`, ...
    pub kind: String,
    /// The comment of a table or view, when the engine has one and the driver lists it with the
    /// table (PostgreSQL, MySQL, MariaDB, ClickHouse).
    pub comment: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NodePage {
    pub nodes: Vec<Node>,
    pub next_cursor: Option<String>,
}

/// A table-like object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableRef {
    pub database: Option<String>,
    pub schema: Option<String>,
    pub name: String,
}

/// Which functions, procedures, triggers or events of a namespace to list. `database` and `schema`
/// are as for [`NodeQuery`]; `filter` is a case-insensitive substring of the name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutineQuery {
    pub kind: SchemaObjectKind,
    pub database: Option<String>,
    pub schema: Option<String>,
    pub filter: Option<String>,
    pub cursor: Option<String>,
    pub limit: usize,
}

/// One page of objects of the queried kind, ordered by name, as the driver names them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoutinePage {
    pub routines: Vec<SchemaObjectRef>,
    pub next_cursor: Option<String>,
}

/// One statement to run.
#[derive(Debug, Clone)]
pub struct RunRequest<'a> {
    pub language: Language,
    pub text: &'a str,
    pub database: Option<&'a str>,
    pub limits: &'a Limits,
    /// Rows to return (already clamped to the limits).
    pub row_limit: usize,
    /// The front end approved a dangerous statement; drivers that ask for
    /// confirmation get `confirmed`.
    pub confirmed: bool,
    /// The policy classified the statement as a read: run it read-only where the
    /// driver can (`QueryResult::read_only_enforced` says whether it did).
    pub read_only: bool,
}

/// An open driver session. Methods block; run them on a worker thread.
///
/// Implementations must stop promptly once `cancel` fires (the layer arms the
/// statement timeout on the same token) and return
/// [`AgentError::Cancelled`].
pub trait Session: Send + Sync {
    fn info(&self) -> SessionInfo;

    fn list_nodes(&self, level: NodeLevel, query: &NodeQuery) -> Result<NodePage, AgentError>;

    fn describe_table(&self, table: &TableRef) -> Result<TableDescription, AgentError>;

    /// [`describe_table`](Self::describe_table) reading no row or item: what the database declares. The same for every
    /// engine that has a schema; on DynamoDB, which declares the key attributes only, `describe_table` samples items
    /// for the rest and this does not. No default: a wrapper that forwarded `describe_table` instead would read.
    fn describe_declared(&self, table: &TableRef) -> Result<TableDescription, AgentError>;

    /// The driver's own description of a table or view as the app reads it: keys, indexes, foreign
    /// keys in and out, triggers and DDL (`agent.unsupported` by default, and for a driver that
    /// describes only columns). `object_dependencies` reads the foreign keys that point at the table
    /// and its triggers from it.
    fn table_properties(
        &self,
        _table: &TableRef,
    ) -> Result<engine_driver_api::sql::TableProperties, AgentError> {
        Err(AgentError::Unsupported(
            "this session cannot describe a table in full".into(),
        ))
    }

    /// Lists functions, procedures, triggers or events (`agent.unsupported` by default). A
    /// database without objects of that kind answers an empty page.
    fn list_routines(&self, _query: &RoutineQuery) -> Result<RoutinePage, AgentError> {
        Err(AgentError::Unsupported(
            "this session cannot list functions, procedures, triggers or events".into(),
        ))
    }

    /// The statement that creates `reference`, as the driver reports it (`agent.unsupported` by
    /// default; `describe.not_found` when the object is gone).
    fn routine_source(&self, _reference: &SchemaObjectRef) -> Result<String, AgentError> {
        Err(AgentError::Unsupported(
            "this session cannot read the source of functions, procedures, triggers or events".into(),
        ))
    }

    /// Runs one statement and collects at most `request.row_limit` rows within
    /// the byte limits (see [`crate::limits::RowCollector`]).
    fn run(
        &self,
        request: &RunRequest<'_>,
        cancel: &CancelToken,
    ) -> Result<QueryResult, AgentError>;

    /// Runs one MongoDB command (a document whose first key is the command name, as canonical or
    /// relaxed Extended JSON) in `database` and returns the server's reply document as canonical
    /// Extended JSON, in the server's key order (`agent.unsupported` by default). A command the
    /// server rejects is still a reply (`ok: 0`, `errmsg`, `codeName`); only a transport failure,
    /// a cancel or a refused request is an error. Read-only: an implementation refuses every
    /// command that can write (the driver's own guard does, before it sends anything). Stops
    /// promptly once `cancel` fires, and gives the server `max_time` to answer.
    fn mongo_command(
        &self,
        _database: &str,
        _command: &serde_json::Value,
        _max_time: Duration,
        _cancel: &CancelToken,
    ) -> Result<serde_json::Value, AgentError> {
        Err(AgentError::Unsupported(
            "this session cannot run MongoDB commands".into(),
        ))
    }

    /// [`mongo_command`](Self::mongo_command) without the read-only guard, for the `insert`,
    /// `update` and `delete` commands of `mongo_insert`, `mongo_update` and `mongo_delete`, and
    /// the writing shell commands of `execute_query` (`findAndModify`, `createIndexes`,
    /// `dropIndexes`, `drop`, `renameCollection`, an `aggregate` with `$out`)
    /// (`agent.unsupported` by default). The tool layer calls it only after the write was approved.
    fn mongo_write(
        &self,
        _database: &str,
        _command: &serde_json::Value,
        _max_time: Duration,
        _cancel: &CancelToken,
    ) -> Result<serde_json::Value, AgentError> {
        Err(AgentError::Unsupported(
            "this session cannot write to MongoDB".into(),
        ))
    }

    /// One read of a NATS server (`nats_read`): the driver's query `kind` (`nats.messages`), the stream, bucket or store it is
    /// about, and its payload; at most `row_limit` rows within the byte limits (`agent.unsupported` by default).
    fn nats_query(
        &self,
        _kind: &str,
        _object: Option<&str>,
        _payload: &serde_json::Value,
        _row_limit: usize,
        _limits: &Limits,
        _cancel: &CancelToken,
    ) -> Result<QueryResult, AgentError> {
        Err(AgentError::Unsupported("this session cannot read NATS".into()))
    }

    /// One change of a NATS server (`nats_write`): the driver's mutation `kind`, its object and payload; the rows it affected
    /// (`agent.unsupported` by default). The tool layer calls it only after the change was approved.
    fn nats_change(
        &self,
        _kind: &str,
        _object: Option<&str>,
        _payload: &serde_json::Value,
        _cancel: &CancelToken,
    ) -> Result<u64, AgentError> {
        Err(AgentError::Unsupported("this session cannot change NATS".into()))
    }

    /// Begins, commits or rolls back a transaction on this session (`agent.unsupported` by
    /// default). Internal to the tool layer: the text goes to the driver as it is, NOT through
    /// the agent policy, which refuses statements that change transaction state. Stops promptly
    /// once `cancel` fires, like [`run`](Self::run).
    fn control(&self, _action: TxControl, _cancel: &CancelToken) -> Result<(), AgentError> {
        Err(AgentError::Unsupported(
            "this session cannot run transactions".into(),
        ))
    }

    /// Closes the driver session. Idempotent.
    fn disconnect(&self);

    /// Exact secret values (passwords, tokens) this session was opened with,
    /// scrubbed from every error text and audit line.
    fn secrets(&self) -> Vec<SecretText> {
        Vec::new()
    }
}

/// The running tablex app, which an agent may ask to show something to the user. Only the MCP
/// server has one (the in-app assistant is inside the app already), so only a layer built with
/// [`ToolLayer::with_app`](crate::ToolLayer::with_app) has `open_table` and `execute_and_show`.
/// Both calls block on the channel to the app, on the caller's worker thread; an error is
/// [`AgentError::AppUnavailable`] (the app is not there) or [`AgentError::AppRefused`] (it said no).
pub trait AppShow: Send + Sync {
    /// Reveal a table, view or collection in the app and open it as a double click does.
    fn open_object(
        &self,
        connection_id: &str,
        database: &str,
        schema: Option<&str>,
        object: &str,
    ) -> Result<(), AgentError>;

    /// Open a query tab with `text` in its editor. With `run` the app runs it through its own Run
    /// path, so its confirmations, connection types and read-only rules apply. `Ok(Some(why))`:
    /// `run` was asked for, but the app only put the text in the editor (its own rules, which
    /// are applied again there); the agent is told why.
    fn show_query(
        &self,
        connection_id: &str,
        database: Option<&str>,
        text: &str,
        run: bool,
    ) -> Result<Option<String>, AgentError>;
}

/// A change to the user's saved connections that an agent asks for.
#[derive(Debug, Clone)]
pub enum ConnectionChange<'a> {
    /// A new connection (the request carries the password: `Debug` leaves it out).
    Add(&'a AddConnectionRequest),
    /// A copy of `source` named `name`. **The admin gives the copy no more agent access than
    /// `source` has**: its type's default when the source's own level is not lower, else the
    /// source's lower level as the copy's own (the layer does not look at it).
    Duplicate {
        source: &'a ConnectionInfo,
        name: &'a str,
    },
    Remove {
        connection: &'a ConnectionInfo,
    },
    /// A new user name and/or password for `targets`, the connections
    /// [`ConnectionAdmin::update_targets`] selected. The admin changes exactly these, and refuses
    /// when the request now selects another set.
    Update {
        request: &'a UpdateConnectionRequest,
        targets: &'a [ConnectionInfo],
    },
}

/// What a [`ConnectionAdmin`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConnectionChanged {
    /// The new connection's id (`Add`, `Duplicate`) or the removed one's; empty for `Update`.
    pub connection_id: String,
    /// A password was saved for the new connection.
    pub password_saved: bool,
    /// The running app was told. `false` is not an error: the app reads the connections when it
    /// starts.
    pub app_notified: bool,
    /// Something that went wrong after the change was made.
    pub warning: Option<String>,
    /// `Update`: what happened to each target.
    pub updated: Vec<UpdatedConnection>,
    /// `Update`: the selected connections that were left alone.
    pub skipped: Vec<SkippedConnection>,
}

/// The saved connections, which an agent may ask to change (`add_connection`,
/// `duplicate_connection`, `remove_connection`, `update_connection`). Only the MCP server has one,
/// so only a layer built with
/// [`ToolLayer::with_connection_admin`](crate::ToolLayer::with_connection_admin) has these tools:
/// the in-app assistant offers the user their own dialogs instead.
///
/// **Every change is put to the user.** The layer calls [`check`](Self::check), then
/// [`approve`](Self::approve), and [`apply`](Self::apply) only after a yes; an implementation must
/// make `apply` impossible without one (it may refuse when the conditions of the question no
/// longer hold). All three block, on the caller's worker thread.
pub trait ConnectionAdmin: Send + Sync {
    /// The ids of the saved connections an `update_connection` request selects and can change.
    /// An error when it selects none, or what it asks makes no sense for the one it names.
    fn update_targets(&self, _request: &UpdateConnectionRequest) -> Result<Vec<String>, AgentError> {
        Err(AgentError::Unsupported("this front end cannot change saved connections".into()))
    }

    /// Validates the change without making it, and describes it for the audit log in one line: no
    /// password, no URI with credentials. The error is what the model is told (an
    /// `agent.invalid_arguments`, usually).
    fn check(&self, change: &ConnectionChange<'_>) -> Result<String, AgentError>;

    /// Asks the user. The question says what will be added, copied, removed or changed (never a
    /// password).
    fn approve(&self, change: &ConnectionChange<'_>, cancel: &CancelToken) -> ApprovalDecision;

    /// Makes the change, and tells the running app. Called only after [`approve`](Self::approve)
    /// said yes.
    fn apply(&self, change: &ConnectionChange<'_>) -> Result<ConnectionChanged, AgentError>;

    /// `get_agent_settings`: how the user's settings ask about agent changes, as JSON. Nothing
    /// secret. Default: unsupported.
    fn agent_settings(&self) -> Result<serde_json::Value, AgentError> {
        Err(AgentError::Unsupported("this front end has no agent settings to read".into()))
    }

    /// `update_agent_settings`: checks the request, and either applies it at once (it only makes
    /// asking more likely or access smaller) or puts it to the user, in the app and nowhere else (it
    /// loosens something); `cancel` ends a question that waits. Nothing changes unless the app
    /// applied it. The second value is a line for the audit log: what was asked and how it was
    /// decided. Default: unsupported.
    fn update_agent_settings(
        &self,
        _request: &crate::tools::UpdateAgentSettingsRequest,
        _cancel: &CancelToken,
    ) -> Result<(crate::tools::UpdateAgentSettingsResult, String), AgentError> {
        Err(AgentError::Unsupported("this front end cannot change the agent settings".into()))
    }
}

/// A write the front end is asked to approve.
#[derive(Debug, Clone)]
pub struct WriteApproval<'a> {
    pub connection_id: &'a str,
    pub connection_name: &'a str,
    pub connection_type: &'a str,
    /// The connection's type is a production one (from the same type information the policy used).
    pub production: bool,
    /// What kind of text `statement` is.
    pub language: Language,
    /// The database the statement runs in (the request's, else the connection's
    /// only database when that is known); `None` when it is the connection's default.
    pub database: Option<&'a str>,
    /// MongoDB: the collection the command writes to.
    pub collection: Option<&'a str>,
    /// The exact statement (SQL text, Redis command, or the MongoDB command as Extended JSON). For
    /// a script (see `script`), every statement of it that changes data, each ended by `;`.
    pub statement: &'a str,
    /// `Some(n)`: `statement` is a script (`execute_batch`) of `n` statements that change data,
    /// approved as a whole.
    pub script: Option<usize>,
    /// Why the statement is dangerous, if it is.
    pub dangerous: Option<&'a str>,
    /// The connection's effective "Ask before agent changes" level
    /// ([`ConnectionInfo::approval_level`]).
    pub approval: ApprovalLevel,
    /// Whether the change is to data or to the structure of the database (a script: schema when any
    /// of its changes is).
    pub change: ChangeKind,
    /// Set when the question is about a transaction (`execute_query` with a `transaction_id`, or
    /// the commit): the change is not final until the transaction is committed.
    pub transaction: Option<TransactionApproval<'a>>,
}

impl WriteApproval<'_> {
    /// Whether the user's level puts this write (or this COMMIT) to a person. A front end that asks
    /// at all asks exactly when this is true; otherwise it answers
    /// [`ApprovalDecision::NotAsked`].
    pub fn asks(&self) -> bool {
        match self.transaction {
            Some(TransactionApproval { commit: Some(_), asked_writes, .. }) => {
                self.approval.asks_commit(asked_writes)
            }
            _ => self.approval.asks(self.change, self.dangerous.is_some()),
        }
    }
}

/// The transaction a [`WriteApproval`] belongs to.
#[derive(Debug, Clone, Copy)]
pub struct TransactionApproval<'a> {
    /// The id the model uses for the transaction.
    pub id: &'a str,
    /// `Some`: the question is the COMMIT itself (`statement` is `COMMIT`), and these are the
    /// write statements that ran in the transaction, each already approved when it ran.
    /// `None`: the statement is one more change inside the transaction, not committed yet.
    pub commit: Option<&'a [String]>,
    /// A change in this transaction was put to a person (it was dangerous, or the user asked to be
    /// asked about every change): the commit is put to them too, even where a plain commit is not.
    pub asked_writes: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalDecision {
    Approve,
    /// Nobody was asked, and the write may run: [`WriteApproval::asks`] is false (the user's "Ask
    /// before agent changes" level lets this write on a connection with `read_write` access run
    /// without a question). Never for a change to the saved connections; the audit line says
    /// `auto (<level>)`.
    NotAsked,
    /// A person was asked and said no (`reason` is the front end's words for it).
    Deny {
        reason: Option<String>,
    },
    /// Nobody was asked: the front end cannot, or will not, put this write to a person (no way
    /// to ask, a connection that is not the one the chat is about). The audit line says so.
    Refuse {
        reason: String,
    },
    /// A person may have been asked, but no usable answer came back (the client failed, its reply
    /// was unreadable, the connection ended). Not a person's no, not "nobody was asked": audited
    /// as `unanswered: ...`, and not counted by a front end as a decline.
    Unanswered {
        reason: String,
    },
    /// The tool layer took the question back before anybody answered: its session closed, or it
    /// waited longer than [`WriteApprover::wait_limit`] (the call's token is
    /// [`withdrawn`](CancelToken::withdrawn)). Nobody said no, so a front end must not count it as
    /// a decline; a client that gave up on the call is not this (that is a no, as before).
    Withdrawn {
        reason: String,
    },
}

/// Asked before a write when the access is `read + write`. The in-app
/// assistant shows its confirm dialog; the MCP server uses elicitation or
/// refuses. Blocking is fine: it runs on the caller's worker thread, and the
/// token fires if the caller goes away while the question is open.
pub trait WriteApprover: Send + Sync {
    fn approve(&self, request: &WriteApproval<'_>, cancel: &CancelToken) -> ApprovalDecision;

    /// Conditions that must still hold once the answer is yes, checked by the layer right after it
    /// (with the connection re-check): `Err(reason)` stops the write, audited as `approved, then
    /// refused: <reason>`, and the model is told the change was approved but can no longer run.
    /// The MCP server uses it for its switch, which the user may turn off while a question waits.
    /// Default: nothing to check.
    fn still_allowed(&self, _request: &WriteApproval<'_>) -> Result<(), String> {
        Ok(())
    }

    /// `Err(reason)`: a write to this connection would be refused without asking right now (the
    /// switch is off, a production connection, no way to ask). Checked before a transaction is
    /// begun, so it is refused up front with the reason a write would get. Only the connection
    /// facts of `request` are meaningful. Default: nothing to check.
    fn check_writable(&self, _request: &WriteApproval<'_>) -> Result<(), String> {
        Ok(())
    }

    /// `Err(reason)`: the COMMIT question for a transaction that holds exactly these write
    /// statements could not be reviewed (too long to show). The layer asks before it puts the next
    /// write of a transaction to the user, so a transaction never ends up with changes that were
    /// each approved but cannot be committed. `asked_writes`: the commit will be put to a person (the
    /// user's level asks about it, see [`ApprovalLevel::asks_commit`]; with `false` nothing is shown, so
    /// nothing has to fit). Default: always reviewable.
    fn commit_reviewable(&self, _statements: &[String], _asked_writes: bool) -> Result<(), String> {
        Ok(())
    }

    /// The longest a question may stay open: the layer takes it back (see
    /// [`ApprovalDecision::Withdrawn`]) when no answer came in that time, and nothing runs. Read
    /// for each question, so a changed setting applies to the next one. `None`: no limit, which is
    /// the default.
    fn wait_limit(&self) -> Option<std::time::Duration> {
        None
    }

    /// `false`: a dangerous statement on this connection is refused without asking. Default:
    /// never allowed.
    fn allows_dangerous(&self, _connection: &ConnectionInfo) -> bool {
        false
    }
}

/// The default approver: refuses every write.
#[derive(Debug, Clone, Copy, Default)]
pub struct RefuseWrites;

impl WriteApprover for RefuseWrites {
    fn check_writable(&self, _request: &WriteApproval<'_>) -> Result<(), String> {
        Err("this front end cannot ask the user to approve writes".into())
    }

    fn approve(&self, _request: &WriteApproval<'_>, _cancel: &CancelToken) -> ApprovalDecision {
        ApprovalDecision::Refuse {
            reason: "this front end cannot ask the user to approve writes".into(),
        }
    }
}
