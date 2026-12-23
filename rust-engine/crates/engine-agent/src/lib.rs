//! The agent tool layer: what an AI agent may do with a tablex connection,
//! behind one policy, shared by the MCP server and the in-app assistant.
//!
//! * **Tools** (nineteen, names stable; three more with [`ToolLayer::with_transactions`]: `begin_transaction`,
//!   `commit_transaction`, `rollback_transaction`; two with [`ToolLayer::with_app`], the MCP server's
//!   channel to the running app: `open_table`, `execute_and_show`; three with
//!   [`ToolLayer::with_connection_admin`], which change the user's saved connections, each change put
//!   to the user: `add_connection`, `duplicate_connection`, `remove_connection`, and the two that read
//!   and change how the user is asked about changes: `get_agent_settings`, `update_agent_settings`):
//!   `list_connections`, `open_session`,
//!   `close_session`, `list_namespaces`, `list_tables`, `describe_table`,
//!   `get_schema_context`, `execute_query`, `execute_batch` (a script of SQL statements, approved
//!   once when it is asked), `explain_query`, `execute_redis_command`, `mongo_find`, `mongo_aggregate`,
//!   `mongo_count` (MongoDB reads), `mongo_insert`, `mongo_update`, `mongo_delete` (MongoDB
//!   writes, put to the user where the front end asks), `list_routines`, `get_routine_source`. Eleven more with
//!   [`ToolLayer::with_server_tools`], the MCP server's own: `list_processes`, `kill_process`, `server_stats`, `get_ddl`,
//!   `object_dependencies`, `generate_code`, `query_history`, `list_snippets`, `get_snippet`, `list_dashboards`, `get_dashboard`. Typed requests and results live
//!   in [`tools`], their JSON Schemas in [`schema`].
//! * **One entry**: [`ToolLayer::call`] takes a tool name and JSON arguments
//!   and returns a [`ToolOutcome`] (a result, or a typed error whose
//!   `code` is stable: `agent.access_denied`, `agent.write_refused`,
//!   `agent.dangerous_refused`, `agent.multi_statement`, `agent.limit`,
//!   `agent.unknown_tool`, `agent.invalid_arguments`, `agent.not_connected`,
//!   `agent.cancelled`, `agent.unsupported`, `agent.transaction_gone`, or the driver's own code).
//! * **Policy**: [`AgentAccess`] (`off` < `schema_only` < `read` <
//!   `read_write`) combined with the connection type by
//!   [`AgentAccess::effective`]; every statement is classified with the
//!   drivers' own classifier ([`classify`]) and judged by [`policy`].
//! * **Front ends implement** [`ConnectionCatalog`], [`SessionProvider`]
//!   (credentials, tunnel, driver loading) and optionally [`WriteApprover`];
//!   [`DriverSessionAdapter`] is the one real [`Session`].
//! * **Limits** ([`Limits`]), the **schema digest** ([`context`]) and the
//!   **audit log** ([`audit`]) are part of the layer.
//!
//! No keychain, no tunnel code, no UI, no network client.

pub mod access;
pub mod audit;
pub mod cancel;
pub mod classify;
pub mod codegen;
pub mod context;
pub mod dependencies;
pub mod driver_session;
mod duckdb;
mod dynamodb;
pub mod elasticsearch;
pub mod kafka;
pub mod error;
pub mod functions;
pub mod history_mask;
mod layer;
pub mod limits;
mod lock_timeout;
mod mongo;
mod mongo_filter;
mod mongo_shell;
mod nats;
mod server_sql;
pub mod processes;
pub mod stats;
mod session_sql;
#[allow(dead_code)]
#[path = "../../engine-mongo-script/src/shell_value.rs"]
mod shell_value;
pub mod policy;
pub mod routines;
pub mod ports;
pub mod redact;
pub mod result;
pub mod sanitize;
pub mod schema;
pub mod secret;
pub mod stores;
pub mod table;
mod targets;
pub mod testing;
pub mod tools;

pub use access::{AgentAccess, ConnectionTypeInfo};
pub use audit::{read_entries, AuditConfig, AuditEntry, CallOrigin, AuditLog, AuditRead, SyncPolicy};
pub use cancel::{CancelOnDrop, CancelToken};
pub use context::{CharsPerThree, SchemaContext, TokenEstimator};
pub use driver_session::DriverSessionAdapter;
pub use error::{AgentError, ToolError};
pub use layer::{ToolLayer, ToolOutcome};
pub use mongo_shell::{single_aggregate, ScriptAggregate};
pub use limits::Limits;
pub use policy::{ApprovalLevel, ChangeKind};
pub use ports::{
    AppShow, ApprovalDecision, ConnectionAdmin, ConnectionCatalog, ConnectionChange,
    ConnectionChanged, ConnectionInfo, ConnectionKind, Language, OpenGeneration,
    RefuseWrites, Revision, Session, SessionProvider, TransactionApproval, TxControl, WriteApproval,
    WriteApprover,
};
pub use schema::ToolSpec;
pub use secret::SecretText;
pub use stores::{DashboardFilter, DashboardReader, DashboardRecord, DashboardWidget, HistoryQuery, HistoryReader, HistoryRecord, HistoryScope, SnippetReader, SnippetRecord};
pub use tools::{ToolHints, ToolName};
