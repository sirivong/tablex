//! Typed requests and results of the tools (nineteen, three transaction tools, two tools that
//! show things in the app and four that manage the saved connections, which a front end may
//! switch on).
//!
//! Requests reject unknown fields. Their JSON Schemas (see [`crate::schema`])
//! are the hand-written twins of these structs; a test keeps them in step.

use crate::access::AgentAccess;
use crate::context::SchemaContext;
use crate::ports::{ConnectionKind, Language};
use crate::result::{QueryResult, Truncation};
use crate::table::TableDescription;
use engine_driver_api::sql::{SchemaObjectKind, SchemaObjectRef};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The stable tool names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolName {
    ListConnections,
    OpenSession,
    CloseSession,
    ListNamespaces,
    ListTables,
    DescribeTable,
    GetSchemaContext,
    SearchSchema,
    ExecuteQuery,
    ExecuteBatch,
    ExplainQuery,
    ExecuteRedisCommand,
    MongoFind,
    MongoAggregate,
    MongoCount,
    MongoGridfsList,
    MongoInsert,
    MongoUpdate,
    MongoDelete,
    NatsRead,
    NatsWrite,
    ListRoutines,
    GetRoutineSource,
    BeginTransaction,
    CommitTransaction,
    RollbackTransaction,
    OpenTable,
    ExecuteAndShow,
    AddConnection,
    DuplicateConnection,
    RemoveConnection,
    UpdateConnection,
    GetAgentSettings,
    UpdateAgentSettings,
    ListProcesses,
    KillProcess,
    ServerStats,
    GetDdl,
    ObjectDependencies,
    QueryHistory,
    ListSnippets,
    GetSnippet,
    ListDashboards,
    GetDashboard,
    GenerateCode,
}

impl ToolName {
    pub const ALL: [Self; 45] = [
        Self::ListConnections,
        Self::OpenSession,
        Self::CloseSession,
        Self::ListNamespaces,
        Self::ListTables,
        Self::DescribeTable,
        Self::GetSchemaContext,
        Self::SearchSchema,
        Self::ExecuteQuery,
        Self::ExecuteBatch,
        Self::ExplainQuery,
        Self::ExecuteRedisCommand,
        Self::MongoFind,
        Self::MongoAggregate,
        Self::MongoCount,
        Self::MongoGridfsList,
        Self::MongoInsert,
        Self::MongoUpdate,
        Self::MongoDelete,
        Self::NatsRead,
        Self::NatsWrite,
        Self::ListRoutines,
        Self::GetRoutineSource,
        Self::BeginTransaction,
        Self::CommitTransaction,
        Self::RollbackTransaction,
        Self::OpenTable,
        Self::ExecuteAndShow,
        Self::AddConnection,
        Self::DuplicateConnection,
        Self::RemoveConnection,
        Self::UpdateConnection,
        Self::GetAgentSettings,
        Self::UpdateAgentSettings,
        Self::ListProcesses,
        Self::KillProcess,
        Self::ServerStats,
        Self::GetDdl,
        Self::ObjectDependencies,
        Self::QueryHistory,
        Self::ListSnippets,
        Self::GetSnippet,
        Self::ListDashboards,
        Self::GetDashboard,
        Self::GenerateCode,
    ];

    /// The tools that work inside one database of a connection, and so are limited by its
    /// allowed databases.
    pub const fn is_database_scoped(self) -> bool {
        matches!(
            self,
            Self::ListNamespaces
                | Self::ListTables
                | Self::DescribeTable
                | Self::GetSchemaContext
                | Self::SearchSchema
                | Self::ListRoutines
                | Self::GetRoutineSource
                | Self::ExecuteQuery
                | Self::ExecuteBatch
                | Self::ExplainQuery
                | Self::ExecuteRedisCommand
                | Self::MongoFind
                | Self::MongoAggregate
                | Self::MongoCount
                | Self::MongoGridfsList
                | Self::MongoInsert
                | Self::MongoUpdate
                | Self::MongoDelete
                | Self::OpenTable
                | Self::ExecuteAndShow
                | Self::ListProcesses
                | Self::GetDdl
                | Self::ObjectDependencies
                | Self::GenerateCode
        )
    }

    /// The statement tools that run on a pinned session when they name its `session_id`.
    pub const fn takes_session(self) -> bool {
        matches!(
            self,
            Self::ExecuteQuery
                | Self::ExecuteBatch
                | Self::ExplainQuery
                | Self::ExecuteRedisCommand
                | Self::MongoFind
                | Self::MongoAggregate
                | Self::MongoCount
                | Self::MongoGridfsList
                | Self::MongoInsert
                | Self::MongoUpdate
                | Self::MongoDelete
        )
    }

    /// The tools only a layer built with `with_transactions` offers.
    pub const fn is_transaction_tool(self) -> bool {
        matches!(
            self,
            Self::BeginTransaction | Self::CommitTransaction | Self::RollbackTransaction
        )
    }

    /// The tools only a layer built with `with_app` offers (they act on the running tablex app).
    pub const fn is_app_tool(self) -> bool {
        matches!(self, Self::OpenTable | Self::ExecuteAndShow)
    }

    /// The tools about the database server itself, which only a layer built with
    /// `with_server_tools` offers (the MCP server's; the in-app assistant has the app's own
    /// Process List).
    pub const fn is_server_tool(self) -> bool {
        matches!(self, Self::ListProcesses | Self::KillProcess | Self::ServerStats | Self::GetDdl | Self::ObjectDependencies | Self::QueryHistory | Self::ListSnippets | Self::GetSnippet | Self::ListDashboards | Self::GetDashboard | Self::GenerateCode)
    }

    /// The tools only a layer built with `with_connection_admin` offers (they change the user's
    /// saved connections, each change put to the user, and read and change the settings that say
    /// how agents are asked).
    pub const fn is_admin_tool(self) -> bool {
        matches!(
            self,
            Self::AddConnection
                | Self::DuplicateConnection
                | Self::RemoveConnection
                | Self::UpdateConnection
                | Self::GetAgentSettings
                | Self::UpdateAgentSettings
        )
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ListConnections => "list_connections",
            Self::OpenSession => "open_session",
            Self::CloseSession => "close_session",
            Self::ListNamespaces => "list_namespaces",
            Self::ListTables => "list_tables",
            Self::DescribeTable => "describe_table",
            Self::GetSchemaContext => "get_schema_context",
            Self::SearchSchema => "search_schema",
            Self::ExecuteQuery => "execute_query",
            Self::ExecuteBatch => "execute_batch",
            Self::ExplainQuery => "explain_query",
            Self::ExecuteRedisCommand => "execute_redis_command",
            Self::MongoFind => "mongo_find",
            Self::MongoAggregate => "mongo_aggregate",
            Self::MongoCount => "mongo_count",
            Self::MongoGridfsList => "mongo_gridfs_list",
            Self::MongoInsert => "mongo_insert",
            Self::MongoUpdate => "mongo_update",
            Self::MongoDelete => "mongo_delete",
            Self::NatsRead => "nats_read",
            Self::NatsWrite => "nats_write",
            Self::ListRoutines => "list_routines",
            Self::GetRoutineSource => "get_routine_source",
            Self::BeginTransaction => "begin_transaction",
            Self::CommitTransaction => "commit_transaction",
            Self::RollbackTransaction => "rollback_transaction",
            Self::OpenTable => "open_table",
            Self::ExecuteAndShow => "execute_and_show",
            Self::AddConnection => "add_connection",
            Self::DuplicateConnection => "duplicate_connection",
            Self::RemoveConnection => "remove_connection",
            Self::UpdateConnection => "update_connection",
            Self::ListProcesses => "list_processes",
            Self::KillProcess => "kill_process",
            Self::ServerStats => "server_stats",
            Self::GetDdl => "get_ddl",
            Self::ObjectDependencies => "object_dependencies",
            Self::QueryHistory => "query_history",
            Self::ListSnippets => "list_snippets",
            Self::GetSnippet => "get_snippet",
            Self::ListDashboards => "list_dashboards",
            Self::GetDashboard => "get_dashboard",
            Self::GenerateCode => "generate_code",
            Self::GetAgentSettings => "get_agent_settings",
            Self::UpdateAgentSettings => "update_agent_settings",
        }
    }

    /// The MongoDB tools that change data (a dangerous one is put to the user; a plain one runs where the front end's policy lets it).
    pub const fn is_mongo_write(self) -> bool {
        matches!(
            self,
            Self::MongoInsert | Self::MongoUpdate | Self::MongoDelete
        )
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|tool| tool.as_str() == name)
    }

    /// The access a connection needs before this tool may touch it.
    pub const fn required_access(self) -> AgentAccess {
        match self {
            // The connection tools name no session: they need no access to the connection
            // (a removal or a copy is the user's decision, put to them each time).
            Self::ListConnections
            | Self::CloseSession
            | Self::AddConnection
            | Self::DuplicateConnection
            | Self::RemoveConnection
            | Self::UpdateConnection
            | Self::GetAgentSettings
            | Self::UpdateAgentSettings
            // The user's snippets and dashboards belong to no connection.
            | Self::ListSnippets
            | Self::GetSnippet
            | Self::ListDashboards
            | Self::GetDashboard => AgentAccess::Off,
            Self::OpenSession
            | Self::ListNamespaces
            | Self::ListTables
            | Self::DescribeTable
            | Self::GetSchemaContext
            | Self::SearchSchema
            | Self::ListRoutines
            | Self::GetRoutineSource
            | Self::GetDdl
            | Self::GenerateCode
            | Self::OpenTable => AgentAccess::SchemaOnly,
            // A script is judged statement by statement: a write in it needs `read_write`.
            Self::ExecuteQuery
            | Self::ExecuteBatch
            | Self::ExplainQuery
            | Self::ExecuteRedisCommand
            | Self::MongoFind
            | Self::MongoAggregate
            | Self::MongoCount
            | Self::MongoGridfsList
            | Self::NatsRead
            | Self::ListProcesses
            | Self::ObjectDependencies
            // The history of the connections the agent may read (one, or all of them).
            | Self::QueryHistory
            | Self::ServerStats
            | Self::ExecuteAndShow => AgentAccess::Read,
            Self::MongoInsert
            | Self::MongoUpdate
            | Self::MongoDelete
            | Self::NatsWrite
            | Self::BeginTransaction
            | Self::KillProcess => AgentAccess::ReadWrite,
            // They name a transaction, not a connection: the layer checks the transaction's
            // connection itself (commit needs `read_write` again; rollback is always allowed).
            Self::CommitTransaction | Self::RollbackTransaction => AgentAccess::Off,
        }
    }
}

/// What a client may assume about a tool before it calls it: the four MCP tool annotations.
/// They are hints for the client's own prompts and approvals; the layer enforces access, never
/// these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolHints {
    /// The tool changes nothing, in the database or in tablex.
    pub read_only: bool,
    /// The tool may destroy or overwrite what exists (meaningful when not read-only).
    pub destructive: bool,
    /// Calling it again with the same arguments changes nothing more (meaningful when not
    /// read-only).
    pub idempotent: bool,
    /// The tool talks to a database server, whose answer is not the user's or tablex's own text.
    /// False for what stays inside tablex: the saved connections and what is shown in the app.
    pub open_world: bool,
}

impl ToolName {
    /// The annotations of the tool, for the worst case it allows: `execute_query` is not
    /// read-only because it may run a write (when the connection's access and the user's
    /// approval let it), even though a `SELECT` is.
    pub const fn hints(self) -> ToolHints {
        const fn hints(read_only: bool, destructive: bool, idempotent: bool, open_world: bool) -> ToolHints {
            ToolHints { read_only, destructive, idempotent, open_world }
        }
        match self {
            // Local reads: the saved connections, the query history and the snippets.
            Self::ListConnections | Self::QueryHistory | Self::ListSnippets | Self::GetSnippet | Self::ListDashboards | Self::GetDashboard => hints(true, false, true, false),
            // Read the database server.
            Self::ListNamespaces
            | Self::ListTables
            | Self::DescribeTable
            | Self::GetSchemaContext
            | Self::SearchSchema
            | Self::ExplainQuery
            | Self::MongoFind
            | Self::MongoAggregate
            | Self::MongoCount
            | Self::MongoGridfsList
            | Self::NatsRead
            | Self::ListRoutines
            | Self::GetRoutineSource
            | Self::ListProcesses
            | Self::ObjectDependencies
            | Self::GetDdl
            | Self::GenerateCode
            | Self::ServerStats => hints(true, false, true, true),
            // Ends a session of the server, or the statement it runs: asked again, the session is gone.
            Self::KillProcess => hints(false, true, true, true),
            // Open a connection to the server; a pinned session is a new one every time.
            Self::OpenSession => hints(false, false, false, true),
            Self::CloseSession => hints(false, false, true, false),
            // A statement may be a DROP, a DELETE or an UPDATE.
            Self::ExecuteQuery | Self::ExecuteBatch | Self::ExecuteRedisCommand => hints(false, true, false, true),
            Self::MongoInsert => hints(false, false, false, true),
            Self::MongoUpdate => hints(false, true, false, true),
            Self::MongoDelete => hints(false, true, true, true),
            // A change may delete or purge.
            Self::NatsWrite => hints(false, true, false, true),
            Self::BeginTransaction => hints(false, false, false, true),
            // Makes the changes final.
            Self::CommitTransaction => hints(false, true, false, true),
            // Throws away changes that were never final; asking again finds nothing to undo.
            Self::RollbackTransaction => hints(false, false, true, true),
            // They show something to the user in the app and return no data; each execute_and_show
            // opens an editor tab of its own.
            Self::OpenTable => hints(false, false, true, false),
            Self::ExecuteAndShow => hints(false, false, false, false),
            Self::AddConnection | Self::DuplicateConnection => hints(false, false, false, false),
            // Overwrites a saved sign-in; the same values again change nothing more.
            Self::RemoveConnection | Self::UpdateConnection => hints(false, true, true, false),
            Self::GetAgentSettings => hints(true, false, true, false),
            // Setting the same values again changes nothing more.
            Self::UpdateAgentSettings => hints(false, false, true, false),
        }
    }
}

/// The kinds of schema object `list_routines` and `get_routine_source` cover.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutineKind {
    Function,
    Procedure,
    Trigger,
    Event,
}

impl RoutineKind {
    pub const fn object_kind(self) -> SchemaObjectKind {
        match self {
            Self::Function => SchemaObjectKind::Function,
            Self::Procedure => SchemaObjectKind::Procedure,
            Self::Trigger => SchemaObjectKind::Trigger,
            Self::Event => SchemaObjectKind::Event,
        }
    }

    pub const fn from_object_kind(kind: SchemaObjectKind) -> Option<Self> {
        match kind {
            SchemaObjectKind::Function => Some(Self::Function),
            SchemaObjectKind::Procedure => Some(Self::Procedure),
            SchemaObjectKind::Trigger => Some(Self::Trigger),
            SchemaObjectKind::Event => Some(Self::Event),
            SchemaObjectKind::MaterializedView
            | SchemaObjectKind::Sequence
            | SchemaObjectKind::Type
            | SchemaObjectKind::Package => None,
        }
    }
}

/// What `get_ddl` writes out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DdlKind {
    Table,
    View,
    MaterializedView,
    Function,
    Procedure,
    Trigger,
    Event,
    Sequence,
    /// A PostgreSQL enum, composite or domain type.
    Type,
    /// An Oracle package (specification and body).
    Package,
    Index,
    /// A MongoDB collection or view.
    Collection,
}

impl DdlKind {
    /// The kind of schema object the driver reads as source text; `None` for the table-like kinds
    /// (read through the table's description), an index and a collection.
    pub const fn object_kind(self) -> Option<SchemaObjectKind> {
        Some(match self {
            Self::Function => SchemaObjectKind::Function,
            Self::Procedure => SchemaObjectKind::Procedure,
            Self::Trigger => SchemaObjectKind::Trigger,
            Self::Event => SchemaObjectKind::Event,
            Self::Sequence => SchemaObjectKind::Sequence,
            Self::Type => SchemaObjectKind::Type,
            Self::Package => SchemaObjectKind::Package,
            Self::Table | Self::View | Self::MaterializedView | Self::Index | Self::Collection => return None,
        })
    }
}

/// `get_ddl`: the statement that creates one object, as the server or the driver prints it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetDdlRequest {
    pub connection_id: String,
    /// The object's own name (a collection's name on MongoDB).
    pub name: String,
    /// Left out: a table (a collection on MongoDB).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<DdlKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// The table of an `index` or a `trigger`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table: Option<String>,
    /// PostgreSQL overloads of a function or procedure: the input argument types, e.g. `integer, text`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetDdlResult {
    pub kind: DdlKind,
    pub name: String,
    /// The statement (`sql`); JSON text (`json`) for a MongoDB collection's options, validator and indexes and for a DynamoDB
    /// table's `CreateTable` request; words (`text`) for a DynamoDB index.
    pub ddl: String,
    pub format: String,
    /// The text was cut to the byte limit.
    pub truncated: bool,
    /// How the text was made when the server does not print it (a composed `CREATE INDEX`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// `object_dependencies`: what a table, view, collection or column uses and what uses it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObjectDependenciesRequest {
    pub connection_id: String,
    /// The table, view, materialized view or collection.
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// A column of it: the lineage of that column (not on MongoDB).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    /// Only items at least this sure (default `possible`: all of them).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_grade: Option<crate::dependencies::Grade>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectDependenciesResult {
    pub connection_id: String,
    pub kind: ConnectionKind,
    pub name: String,
    /// `table`, `view`, `materialized_view` or `collection`.
    pub object_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    pub items: Vec<crate::dependencies::Item>,
    pub count: usize,
    /// More items exist than were returned.
    pub truncated: bool,
    /// What could not be read (a catalog view the server lacks, the table's description).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// `generate_code`: a table or view written as a type of a programming language.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenerateCodeRequest {
    pub connection_id: String,
    /// The table or view.
    pub table: String,
    pub language: crate::codegen::Language,
    /// How the fields are written (default: the language's own style).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub naming: Option<crate::codegen::Naming>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenerateCodeResult {
    pub language: crate::codegen::Language,
    /// The name of the type written.
    pub type_name: String,
    /// What the file would be called (`Orders.rs`).
    pub file_name: String,
    pub columns: usize,
    pub code: String,
    /// The code was cut to the byte limit.
    pub truncated: bool,
}

/// `query_history`: the statements the user ran in the app, newest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryHistoryRequest {
    /// One connection; left out: every connection the agent may read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<String>,
    /// Words that must all be in the statement, the table or the error (any case).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// `query`, `data_change`, `schema_change` or `redis_command`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// `ok` or `failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// From this UTC date or time (`2026-12-01`, `2026-12-01T09:30:00Z`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    /// Before this UTC date or time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    /// Runs to return (default 20, at most 100).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryRun {
    pub connection_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_name: Option<String>,
    pub database: String,
    /// The table or collection the run was about, when the app recorded one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collection: Option<String>,
    /// The statement as the app kept it, scrubbed of secrets and cut.
    pub statement: String,
    /// When it ran (UTC).
    pub at: String,
    /// `ok` or `failed`.
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    pub result_count: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryHistoryResult {
    pub runs: Vec<HistoryRun>,
    pub count: usize,
    /// More runs match than were returned.
    pub truncated: bool,
    /// Why the answer is empty or narrower than asked (no connection the agent may read).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListSnippetsRequest {
    /// Words that must all be in the name or the prefix (any case).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Snippets to return (default 50, at most 200).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnippetSummary {
    pub id: String,
    pub name: String,
    pub prefix: String,
    /// The first line of the body, cut.
    pub preview: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListSnippetsResult {
    pub snippets: Vec<SnippetSummary>,
    pub count: usize,
    /// More snippets match than were returned.
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetSnippetRequest {
    /// The `id` or the `prefix` of a snippet from list_snippets.
    pub snippet: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetSnippetResult {
    pub id: String,
    pub name: String,
    pub prefix: String,
    /// The text of the snippet, as written in the editor: `${1:placeholder}`, `$1` and `$0` mark where the caret stops.
    pub body: String,
    /// The text was cut to the byte limit.
    pub truncated: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListDashboardsRequest {
    /// Words that must all be in the name or the project's name (any case).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Dashboards to return (default 50, at most 200).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DashboardSummary {
    pub id: String,
    pub name: String,
    pub project: Option<String>,
    pub widgets: usize,
    pub filters: usize,
    pub refresh: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListDashboardsResult {
    pub dashboards: Vec<DashboardSummary>,
    pub count: usize,
    /// More dashboards match than were returned.
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetDashboardRequest {
    /// The `id` or the name of a dashboard from list_dashboards.
    pub dashboard: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetDashboardResult {
    #[serde(flatten)]
    pub dashboard: crate::stores::DashboardRecord,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListConnectionsRequest {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectionRequest {
    /// For `begin_transaction` and `remove_connection`.
    pub connection_id: String,
}

/// `open_session`: the connection's shared session, or with `pinned` a connection of its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenSessionRequest {
    pub connection_id: String,
    /// Open a pinned session (see [`OpenSessionResult::session_id`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned: Option<bool>,
}

/// `close_session`: the connection's shared session (`connection_id`), or one pinned session
/// (`session_id`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CloseSessionRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListProcessesRequest {
    pub connection_id: String,
    /// Only the sessions in this database (PostgreSQL, MySQL, MariaDB, SQL Server, ClickHouse).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// At most this many sessions (500 at the most, 100 by default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KillProcessRequest {
    pub connection_id: String,
    /// The `id` of a session from `list_processes`.
    pub id: String,
    /// `cancel` stops the statement the session is running; `terminate` ends the session. Left out:
    /// `cancel` where the server has it, else the one it has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<crate::processes::KillMode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListNamespacesRequest {
    pub connection_id: String,
    /// List the schemas of this database; omit to list databases.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListTablesRequest {
    pub connection_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// Case-insensitive substring of the table name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DescribeTableRequest {
    pub connection_id: String,
    pub table: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetSchemaContextRequest {
    pub connection_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// Size limit in the front end's estimator unit (about tokens).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<usize>,
    /// Describe these tables (collections) only, by exact name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tables: Option<Vec<String>>,
    /// Describe at most this many tables, from 1 to 20 (larger or smaller values are clamped).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tables: Option<usize>,
}

/// `search_schema`: tables and columns by keyword.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchSchemaRequest {
    pub connection_id: String,
    /// Plain text, matched without regard to case; no character is a wildcard.
    pub keyword: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// Search these tables (collections) only, by exact name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tables: Option<Vec<String>>,
    /// Matches to return, from 1 to 100 (default 30; larger or smaller values are clamped).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

/// Where the keyword was found: in the name of the table (or column), or in its comment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchedIn {
    Name,
    Comment,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaMatch {
    /// The schema of the table, on engines with schemas (NATS: `streams`, `kv` or `objects`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    pub table: String,
    /// Present when the match is a column (a MongoDB field).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub data_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    pub matched: Vec<MatchedIn>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchSchemaResult {
    /// Table names first, then column names, then matches in comments only.
    pub matches: Vec<SchemaMatch>,
    /// Matches found, `matches` included.
    pub total_matches: usize,
    /// Tables whose names, columns and comments were searched.
    pub tables_searched: usize,
    /// Everything asked for was searched and every match is in `matches`. When false, `notes` says
    /// what is missing.
    pub complete: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecuteQueryRequest {
    pub connection_id: String,
    /// Exactly one SQL statement.
    pub statement: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_limit: Option<usize>,
    /// DynamoDB: the `next_token` of the result before, with the same statement, reads on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_token: Option<String>,
    /// Set to ask for a dangerous statement (DROP, TRUNCATE, ALTER ... DROP,
    /// DELETE or UPDATE without WHERE, ...) to be put to the user. Without it
    /// such statements are refused; some front ends (the MCP server on a
    /// production connection) refuse them whatever the flag says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dangerous: Option<bool>,
    /// Run the statement inside this open transaction (see `begin_transaction`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transaction_id: Option<String>,
    /// Seconds (1 to 600) the statement waits for a lock before it fails; applied by the layer
    /// for this call only (PostgreSQL, MySQL, MariaDB). Checked by the layer, not by serde, so a
    /// bad value gets a clear message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock_timeout_secs: Option<i64>,
    /// Seconds (1 to 600) the statement may run for, instead of the connection's statement
    /// timeout; never more than a query timeout the user set on it. Checked by the layer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<i64>,
    /// Characters to skip at the start of every string cell (to read a long value in pieces).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cell_char_offset: Option<usize>,
    /// Characters of every string cell to return (at most 4000).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cell_char_limit: Option<usize>,
}

/// `execute_batch`: several SQL statements in one call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecuteBatchRequest {
    pub connection_id: String,
    /// The statements, separated by `;`.
    pub script: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// Rows to return per statement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_limit: Option<usize>,
    /// Go on after a statement that fails (default: stop there).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continue_on_error: Option<bool>,
    /// Run the whole script in a transaction of its own: committed if every statement succeeds,
    /// rolled back if one fails.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_transaction: Option<bool>,
    /// Run the script inside this open transaction (see `begin_transaction`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transaction_id: Option<String>,
    /// As for `execute_query`: every statement of the script waits at most this long for a lock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock_timeout_secs: Option<i64>,
    /// As for `execute_query`: what every statement of the script may run for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<i64>,
    /// See [`ExecuteQueryRequest::cell_char_offset`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cell_char_offset: Option<usize>,
    /// See [`ExecuteQueryRequest::cell_char_limit`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cell_char_limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExplainQueryRequest {
    pub connection_id: String,
    /// The statement to explain, without `EXPLAIN`.
    pub statement: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// As for `execute_query`: what the plan statement may run for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecuteRedisCommandRequest {
    pub connection_id: String,
    /// One command line, e.g. `GET user:1`.
    pub command: String,
    /// Redis database index, e.g. `0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dangerous: Option<bool>,
}

/// `mongo_find`. `filter`, `projection` and `sort` are MongoDB documents in relaxed or canonical
/// Extended JSON; their key order is kept (a sort is its keys in order).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MongoFindRequest {
    pub connection_id: String,
    pub database: String,
    pub collection: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projection: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

/// `mongo_aggregate`: `pipeline` is the stage documents in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MongoAggregateRequest {
    pub connection_id: String,
    pub database: String,
    pub collection: String,
    pub pipeline: Vec<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MongoCountRequest {
    pub connection_id: String,
    pub database: String,
    pub collection: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<Map<String, Value>>,
}

/// `nats_read`: one read of a NATS server. `kind` is `info`, `streams`, `buckets`, `stores`, `stream_info`, `consumers`, `messages`,
/// `keys`, `key`, `key_history` or `objects`; `name` is the stream, bucket or store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NatsReadRequest {
    pub connection_id: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// `messages`: a subject filter (wildcards allowed). `keys`: a key pattern.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    /// `key` and `key_history`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// `messages`: `last` (default, the newest), `first`, `seq` or `time`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    /// RFC 3339 time or unix milliseconds (a number or its digits), with `start` `time`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<Value>,
    /// `messages` with `start` `last`: only the messages before this sequence (the page before).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_deleted: Option<bool>,
    /// `keys`: only the keys after this revision (the page after the one whose last row has it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

/// `nats_write`: one change of a NATS server. `kind` is `publish`, `kv_put`, `kv_delete`, `kv_purge`, `stream_create`, `stream_update`,
/// `stream_delete`, `stream_purge`, `stream_delete_message`, `consumer_create`, `consumer_delete`, `kv_create_bucket`, `kv_delete_bucket`,
/// `object_delete`, `object_create_store` or `object_delete_store`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NatsWriteRequest {
    pub connection_id: String,
    pub kind: String,
    /// The stream, bucket or store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// `publish`: the subject. `stream_purge`: only the messages of this subject.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// The message body or the value, as text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    /// `stream_purge`: keep the newest so many.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep: Option<u64>,
    /// `kv_put`: write only if the key still has this revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    /// `consumer_delete`: the consumer. `object_delete`: the object.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    /// A stream or consumer configuration (the server's JSON), or the options of a bucket or a store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<Map<String, Value>>,
    /// `publish`: wait for a stream to store the message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jetstream: Option<bool>,
    /// Allow a change that deletes or overwrites data; the user is asked about it as a dangerous change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dangerous: Option<bool>,
}

/// Result of `nats_write`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NatsWriteResult {
    /// What the change did: messages purged, or 1.
    pub affected: u64,
    pub elapsed_ms: u64,
}

/// `mongo_gridfs_list`: the GridFS buckets of a database and a page of the files of one of them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MongoGridfsListRequest {
    pub connection_id: String,
    pub database: String,
    /// The bucket (default `fs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bucket: Option<String>,
    /// A case-insensitive substring of the file name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// `name` (default), `size` or `date`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub descending: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

/// `mongo_insert`: `documents` are inserted in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MongoInsertRequest {
    pub connection_id: String,
    pub database: String,
    pub collection: String,
    pub documents: Vec<Map<String, Value>>,
}

/// `mongo_update`: the first of `update` and `pipeline` that is given, and only one of them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MongoUpdateRequest {
    pub connection_id: String,
    pub database: String,
    pub collection: String,
    pub filter: Map<String, Value>,
    /// Update operators, e.g. `{"$set": {"status": "paid"}}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update: Option<Map<String, Value>>,
    /// An update pipeline (stages such as `$set`), instead of `update`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline: Option<Vec<Map<String, Value>>>,
    /// Update every match, not only the first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub many: Option<bool>,
    /// Insert a document when nothing matches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upsert: Option<bool>,
    /// Allow an empty `filter` (every document); the user is asked about it as a dangerous change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_all: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MongoDeleteRequest {
    pub connection_id: String,
    pub database: String,
    pub collection: String,
    pub filter: Map<String, Value>,
    /// Delete every match, not only the first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub many: Option<bool>,
    /// Allow an empty `filter` (every document); the user is asked about it as a dangerous change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_all: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListRoutinesRequest {
    pub connection_id: String,
    pub kind: RoutineKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// Case-insensitive substring of the name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

/// Names the object either by the `ref` `list_routines` returned, or by `kind` and `name` (with
/// the rest as needed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetRoutineSourceRequest {
    pub connection_id: String,
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<SchemaObjectRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<RoutineKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// PostgreSQL overloads: the input argument types, e.g. `integer, text`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<String>,
    /// The table a trigger belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table: Option<String>,
}

/// For `commit_transaction` and `rollback_transaction`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransactionRequest {
    pub transaction_id: String,
}

// ------------------------------------------------------------------ results

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionSummary {
    pub id: String,
    pub name: String,
    /// What the agent may do now (after the connection type's caps).
    pub access: AgentAccess,
    /// A session is open.
    pub open: bool,
    /// Absent for a connection with access `off`: it is listed by name only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ConnectionKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub production: Option<bool>,
    /// The connection's own setting; absent when it was never set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configured_access: Option<AgentAccess>,
    /// The folders of the user's sidebar the connection is in, outermost first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub group: Vec<String>,
    /// `host:port/database`, with no user, password or file path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// A Redis connection: `standalone`, `sentinel` (the endpoint is a Sentinel) or `cluster` (the endpoint is a seed node).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// The user's note on the connection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    /// The only databases agents may use on the connection, when the user limited them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_databases: Option<Vec<String>>,
    /// The Git project the connection belongs to (its name); absent for the user's own connections.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Present when the connection is listed but cannot be used now, and why (an untrusted project,
    /// an environment variable that is not set). Every other tool refuses it with the same text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<String>,
    /// "Ask before agent changes" as it applies to this connection: `every`, `schema_and_dangerous`,
    /// `dangerous` or `never` (which changes are put to the user first). Absent with access `off`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<crate::policy::ApprovalLevel>,
    /// The databases the user marked as production on the connection: writes to them are refused
    /// as on a production connection.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub production_databases: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListConnectionsResult {
    pub connections: Vec<ConnectionSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenSessionResult {
    pub connection_id: String,
    pub kind: ConnectionKind,
    pub access: AgentAccess,
    /// `sql`, `redis`, `mongo` or `other` (browse only).
    pub language: Language,
    pub supports_schemas: bool,
    pub already_open: bool,
    pub statement_timeout_secs: u64,
    /// A pinned session: its id, which the statement tools take as `session_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// A pinned session is closed after this many idle seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloseSessionResult {
    pub connection_id: String,
    /// A session was open and is now closed.
    pub closed: bool,
    /// The pinned session that was closed (or asked for).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NameItem {
    pub name: String,
    pub kind: String,
    /// The comment of a table or view (`list_tables`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServerStatsResult {
    pub connection_id: String,
    pub kind: ConnectionKind,
    pub stats: Vec<crate::stats::StatItem>,
    /// Unix time of the read, in seconds. A rate is the difference of a `counter` between two calls
    /// over the difference of their `sampled_at`.
    pub sampled_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListProcessesResult {
    pub connection_id: String,
    pub kind: ConnectionKind,
    pub processes: Vec<crate::processes::ProcessItem>,
    pub count: usize,
    /// More sessions exist than were returned.
    pub truncated: bool,
    /// Unix time of the read, in seconds.
    pub sampled_at: u64,
    /// What the list leaves out or cannot say on this server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KillProcessResult {
    pub connection_id: String,
    pub id: String,
    pub mode: crate::processes::KillMode,
    /// The server accepted the statement. A session that was already gone says so in `note`.
    pub done: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListNamespacesResult {
    pub namespaces: Vec<NameItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListTablesResult {
    pub tables: Vec<NameItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutineItem {
    pub name: String,
    pub kind: RoutineKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table: Option<String>,
    /// Pass to `get_routine_source`.
    #[serde(rename = "ref")]
    pub reference: SchemaObjectRef,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListRoutinesResult {
    pub routines: Vec<RoutineItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetRoutineSourceResult {
    pub kind: RoutineKind,
    pub name: String,
    pub source: String,
    /// The source was cut to the byte limit.
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BeginTransactionResult {
    pub transaction_id: String,
    pub connection_id: String,
    /// The transaction is rolled back after this many seconds without a call on it.
    pub idle_timeout_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitTransactionResult {
    pub transaction_id: String,
    pub committed: bool,
    /// Write statements that were sent in the transaction.
    pub changes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackTransactionResult {
    pub transaction_id: String,
    /// `false`: the transaction was already gone (rolled back after the idle timeout or with its
    /// session, or already ended).
    pub rolled_back: bool,
    /// Write statements that were sent in the transaction (all undone).
    pub changes: usize,
}

/// Result of `mongo_find` and `mongo_aggregate`: the documents as relaxed Extended JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MongoDocumentsResult {
    pub documents: Vec<Value>,
    pub document_count: usize,
    /// More documents exist than were returned.
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncation: Option<Truncation>,
    /// Strings that were cut to the cell limit, and documents too large to show (each is replaced
    /// by `{"$truncated": "..."}`).
    pub cells_truncated: usize,
    /// The document limit that applied.
    pub limit: usize,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MongoCountResult {
    pub count: u64,
    pub elapsed_ms: u64,
}

/// Result of `mongo_gridfs_list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MongoGridfsListResult {
    /// The GridFS buckets of the database (a `<name>.files` collection with its `<name>.chunks`).
    pub buckets: Vec<String>,
    /// The bucket the files are of.
    pub bucket: String,
    /// The files, as relaxed Extended JSON: `_id`, `filename`, `length`, `chunkSize`, `uploadDate`, `contentType` and `metadata`.
    pub files: Vec<Value>,
    pub file_count: usize,
    /// The files that match the name filter, when the server counted them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    /// More files exist than were returned.
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncation: Option<Truncation>,
    /// The file limit that applied.
    pub limit: usize,
    pub elapsed_ms: u64,
}

/// Result of `mongo_insert`, `mongo_update` and `mongo_delete`, from the server's reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MongoWriteResult {
    /// Documents inserted, matched (update) or deleted.
    pub n: u64,
    /// Documents an update changed; absent for insert and delete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n_modified: Option<u64>,
    /// Documents an update inserted (`upsert`): `{index, _id}` each.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub upserted: Vec<Value>,
    /// Writes the server refused (`index`, `code`, `errmsg`); the rest of the command may have
    /// been applied.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub write_errors: Vec<Value>,
    pub elapsed_ms: u64,
}

/// Why one statement of a batch did not run to the end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchError {
    pub code: String,
    pub message: String,
}

/// One statement of an `execute_batch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchStatement {
    /// Position in the script, from 1.
    pub index: usize,
    /// The start of the statement.
    pub statement: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<QueryResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<BatchError>,
}

/// How the transaction of an `execute_batch` ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchTransaction {
    Committed,
    RolledBack,
}

/// Result of `execute_batch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecuteBatchResult {
    /// Statements in the script.
    pub statement_count: usize,
    /// One entry for each statement that ran, in order (the last one is the one that failed, when
    /// one did).
    pub statements: Vec<BatchStatement>,
    /// Statements that were not run because an earlier one failed.
    pub skipped: usize,
    /// Every statement ran and none failed.
    pub ok: bool,
    /// Present when the script ran in a transaction of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transaction: Option<BatchTransaction>,
    /// Write statements that took effect (none when the transaction was rolled back).
    pub changes: usize,
    /// Rows changed by those statements; present when `changes` is above zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub affected_rows: Option<u64>,
    pub elapsed_ms: u64,
}

pub type DescribeTableResult = TableDescription;
pub type GetSchemaContextResult = SchemaContext;
pub type StatementResult = QueryResult;

/// `open_table`: show a table, view or collection in the app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenTableRequest {
    pub connection_id: String,
    pub database: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    pub object: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenTableResult {
    pub connection_id: String,
    pub object: String,
    /// tablex took the request up; the table itself may still be loading.
    pub requested: bool,
}

/// `execute_and_show`: a query in an editor tab of the app, run there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecuteAndShowRequest {
    pub connection_id: String,
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// Run it (default true); false only puts it in the editor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecuteAndShowResult {
    pub connection_id: String,
    /// tablex took the request up and opened the tab.
    pub shown: bool,
    /// tablex was asked to run it (it may ask the user first, or refuse by its own rules).
    pub run: bool,
    /// Why the query was put in the editor but not run although `run` was asked for (DuckDB).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// `add_connection`. The password is the one secret in any request: `Debug` leaves it out.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddConnectionRequest {
    pub name: String,
    pub kind: ConnectionKind,
    #[serde(default)]
    pub uri: Option<String>,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub port: Option<i64>,
    #[serde(default)]
    pub database: Option<String>,
    #[serde(default)]
    pub user: Option<String>,
    /// SQLite or DuckDB: the database file.
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    /// The id or name of a connection type of the user's settings; default `development`.
    #[serde(default)]
    pub connection_type: Option<String>,
    /// Encrypt the connection with TLS (`true`) or not (`false`): `options.tls` `require` (on
    /// MongoDB `verify_full`, which it takes) or `disable`. The finer choice is `options.tls`.
    #[serde(default)]
    pub ssl: Option<bool>,
    #[serde(default)]
    pub options: Option<ConnectionOptions>,
}

impl std::fmt::Debug for AddConnectionRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AddConnectionRequest")
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("database", &self.database)
            .field("user", &self.user)
            .field("path", &self.path)
            .field("password", &self.password.as_ref().map(|_| "<hidden>"))
            .finish_non_exhaustive()
    }
}

/// The options of `add_connection`: what the New Connection dialog offers that needs no file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectionOptions {
    /// `disable`, `require` or `verify_full`.
    #[serde(default)]
    pub tls: Option<String>,
    /// The same as the request's `ssl`.
    #[serde(default)]
    pub ssl: Option<bool>,
}

/// `duplicate_connection`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DuplicateConnectionRequest {
    pub connection_id: String,
    pub name: String,
}

/// `update_connection`: a new user name and/or password for one saved connection
/// (`connection_id`), or for every saved connection to a server (`host`). Nothing else of a
/// connection can be changed. `Debug` leaves the password out.
#[derive(Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateConnectionRequest {
    #[serde(default)]
    pub connection_id: Option<String>,
    #[serde(default)]
    pub host: Option<String>,
    /// With `host`: only the connections on this port.
    #[serde(default)]
    pub port: Option<i64>,
    /// With `host`: only the connections of this kind.
    #[serde(default)]
    pub kind: Option<ConnectionKind>,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
}

impl std::fmt::Debug for UpdateConnectionRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdateConnectionRequest")
            .field("connection_id", &self.connection_id)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("kind", &self.kind)
            .field("user", &self.user)
            .field("password", &self.password.as_ref().map(|_| "<hidden>"))
            .finish()
    }
}

/// What `update_connection` did to one of the connections it was about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdatedConnection {
    pub connection_id: String,
    pub name: String,
    /// What was saved: `user`, `password`.
    pub changed: Vec<String>,
    /// Why this one failed; the others are not affected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A connection to the server that was left alone, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedConnection {
    pub connection_id: String,
    pub name: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateConnectionResult {
    pub connections: Vec<UpdatedConnection>,
    /// Selected by `host` but with a sign-in that is not a user name and password.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<SkippedConnection>,
    pub app_notified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// What `add_connection`, `duplicate_connection` and `remove_connection` answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionChangeResult {
    /// The new connection's id (`add_connection`, `duplicate_connection`) or the removed one's.
    pub connection_id: String,
    /// What agents may do on the new connection (`add_connection`, `duplicate_connection`): the
    /// default of its connection type and Settings -> AI, never more than the user chose there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_access: Option<AgentAccess>,
    /// The password was saved in the credential store for the new connection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_saved: Option<bool>,
    /// The running tablex app was told to reload its connections. Not an error when it was not
    /// running: it reads them when it starts.
    pub app_notified: bool,
    /// Something that went wrong after the change was made (a secret that could not be cleared).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// `get_agent_settings` takes nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetAgentSettingsRequest {}

/// `update_agent_settings`: the changes, grouped by what they are about. Every field is optional and
/// a value is an id as `get_agent_settings` shows it (`default` clears a level or an access).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateAgentSettingsRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub global: Option<GlobalSettingsChange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connection_types: Vec<TypeSettingsChange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub folders: Vec<FolderSettingsChange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connections: Vec<ConnectionSettingsChange>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlobalSettingsChange {
    /// The level for every connection that sets none: `every`, `schema_and_dangerous`, `dangerous`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<String>,
    /// Where a question goes: `client_then_app`, `app_only`, `client_only`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask_in: Option<String>,
    /// 5, 10, 15, 30, or 0 for no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_wait_minutes: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TypeSettingsChange {
    /// The connection type's id or name.
    pub connection_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<String>,
    /// `off`, `schema`, `read` or `read_write`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_access: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderSettingsChange {
    /// The sidebar folder's id or name.
    pub folder: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectionSettingsChange {
    /// The connection's id or name.
    pub connection: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_access: Option<String>,
    /// The databases that count as production (empty clears the list).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub production_databases: Option<Vec<String>>,
}

/// What `update_agent_settings` answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateAgentSettingsResult {
    /// `applied`, or `unchanged` when every value was what the user's settings already say.
    pub status: String,
    /// The user approved it in the tablex app (a change that loosens protection); false for a change
    /// that only tightens it, which is applied without a question.
    pub approved_by_user: bool,
    /// What changed, one line each (`before -> after`).
    pub changes: Vec<String>,
}

#[cfg(test)]
mod hint_tests {
    use super::*;

    #[test]
    fn the_hints_agree_with_what_each_tool_needs() {
        for tool in ToolName::ALL {
            let hints = tool.hints();
            let name = tool.as_str();
            if hints.read_only {
                assert!(!hints.destructive, "{name}: a read-only tool destroys nothing");
                assert!(hints.idempotent, "{name}: reading again changes nothing more");
            }
            // Whatever can change data is not read-only.
            if tool.is_mongo_write() || tool.required_access() == AgentAccess::ReadWrite {
                assert!(!hints.read_only, "{name}");
            }
            // The tools that stay in tablex never reach a server.
            if tool.is_app_tool() || tool.is_admin_tool() || tool == ToolName::ListConnections {
                assert!(!hints.open_world, "{name}");
            }
        }
    }

    #[test]
    fn the_known_tools_are_annotated_as_they_behave() {
        let hints = |name: &str| ToolName::parse(name).unwrap().hints();
        let read = |name: &str| (hints(name).read_only, hints(name).open_world);
        assert_eq!(read("list_connections"), (true, false));
        for name in ["list_tables", "describe_table", "get_schema_context", "explain_query", "mongo_find", "mongo_aggregate", "mongo_count", "mongo_gridfs_list", "nats_read"] {
            assert_eq!(read(name), (true, true), "{name}");
        }
        // A statement may be anything, so the SQL tools are the worst case.
        for name in ["execute_query", "execute_batch", "execute_redis_command", "mongo_update", "mongo_delete", "nats_write", "commit_transaction", "remove_connection"] {
            let hint = hints(name);
            assert!(!hint.read_only && hint.destructive, "{name}");
        }
        assert!(!hints("mongo_insert").destructive, "an insert only adds");
        assert!(!hints("open_session").idempotent, "a pinned session is a new one each time");
        assert!(hints("rollback_transaction").idempotent && !hints("rollback_transaction").destructive);
        assert!(!hints("add_connection").open_world && !hints("add_connection").read_only);
    }
}
