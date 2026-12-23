//! The MCP handler: `tools/list` and `tools/call` mapped onto [`ToolLayer`]. It declares no tool
//! and decides nothing; every name, schema, policy check and error code is the layer's. The two
//! failures that are this program's own (too many calls at once, a call that panicked) use the
//! layer's error shape.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use engine_agent::{CallOrigin, CancelToken, ToolError, ToolLayer, ToolName, ToolOutcome, ToolSpec};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
    GetPromptRequestParams, GetPromptResponse, Implementation, InitializeRequestParams, InitializeResult,
    ListPromptsResult, ListResourceTemplatesResult, ListResourcesResult, ListToolsResult,
    PaginatedRequestParams, ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult,
    ResourceContents, ServerCapabilities, ServerConfig, Tool, ToolAnnotations,
};
use rmcp::service::{Peer, RequestContext, RoleServer};
use rmcp::ServerHandler;
use serde_json::Value;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::approver::Caller;

/// What the model reads once, at `initialize`.
const INSTRUCTIONS: &str = "tablex database access for AI agents. Tools list the user's saved \
connections and open sessions on them; access is off by default; the user sets a default for all connections in tablex (Settings \u{2192} AI \u{2192} \
Default agent access) and can set it per connection (connection > Overrides > Agent access). Start with \
list_connections (the same list is the resource tablex://connections; tablex://<id>/schema, tablex://<id>/databases, tablex://<id>/<database>/tables and tablex://<id>/<database>/<table>/schema read a connection's schema). When you do not know the schema, search_schema finds tables and columns by keyword. A statement is cancelled after the connection's query timeout (30 s when the user set none): execute_query, execute_batch and explain_query take timeout_secs to ask for up to 600, never more than a timeout the user set. Query with execute_query on a SQL connection (execute_batch runs several statements in \
one call, with the changes in it approved once), execute_redis_command on Redis, and on MongoDB \
execute_query with a mongosh-style command such as db.orders.find({}) or db.orders.getIndexes() (or \
mongo_find, mongo_aggregate and mongo_count, and mongo_gridfs_list for the files of a GridFS bucket; mongo_insert, mongo_update and mongo_delete change documents), and nats_read and nats_write on NATS (streams and their messages, Key-Value buckets, Object stores; publish, put and create are plain changes; the changes that delete, overwrite or move data need dangerous=true). On DynamoDB the statement of execute_query is PartiQL (SELECT, INSERT, UPDATE, DELETE) or SHOW TABLES, DESCRIBE <table> or DROP TABLE <table>; every DELETE is dangerous; a SELECT without = on a partition key reads the whole table, which the result's read and notes say; a result with more rows has next_token (send it back with the same statement); MISSING is an attribute an item does not have, not NULL; only key attributes are declared, the others being sampled from items with access read; there is no transaction and no EXPLAIN. A statement or command that changes data runs without a question when the connection's access is read_write (the user sets it in tablex: Settings \u{2192} AI, or per connection); it is never allowed on a connection of a production type, nor in a database the user marked as production (production_databases in list_connections; a statement or command whose target database is in that list, or cannot be told, is refused). Which changes are put to the user is their \"Ask before agent changes\" level for the connection, which list_connections reports as approval: every (all changes), schema_and_dangerous (schema changes such as CREATE and ALTER, and dangerous ones), dangerous (the default: only dangerous ones) or never (nothing is asked; a dangerous change still needs dangerous=true, and access read_write is still needed). A change that is asked about is put to the user through your client, or in the tablex app (opened for you when it is not running) when your client cannot ask, as the user's \"Ask for agent approvals in\" setting says; when it says the client only and your client cannot ask, the change is refused. A dangerous change (DROP, TRUNCATE, a DELETE or UPDATE without WHERE, ...) always needs dangerous=true. Creating a routine, trigger or rule whose body holds such a change is dangerous too; calling an existing routine (CALL p()) or creating a trigger on an existing function runs as a plain change, and what it does inside is not checked. A refusal or a \
decline is final for that request: do not retry the statement or reword it to get around it, \
tell the user instead. Changing tablex settings for the user: when they ask to be asked less or more (\"don't ask me anything for queries on testing\", \"ask me before every change on staging\", \"treat the shop database as production\"), call get_agent_settings, map their words (testing, staging, dev) to a connection type or a sidebar folder by name, prefer setting the type or the folder over many connections, tell them the plan in chat and wait for their yes, then call update_agent_settings once with all of it. A change that asks more or allows less is applied at once; one that asks less, allows more, removes a production database, asks only in the client or waits longer is put to the user in the tablex app (which must be running) and nothing changes until they approve; a decline is final. The prompt setup_agent_access walks through this. A question nobody answers is withdrawn after the limit the user set (10 minutes unless Settings \u{2192} AI \u{2192} Longest wait for an approval says otherwise) and nothing runs: ask the user, then send it again. On a PostgreSQL, MySQL, MariaDB, SQLite, DuckDB, SQL Server, Oracle or Db2 connection with read_write access, \
begin_transaction opens a transaction: its changes are not final until \
commit_transaction (which the user approves with the list of changes, when they are asked); roll back (rollback_transaction) \
what you do not need. execute_batch with use_transaction runs a whole script as one transaction that \
is committed, or rolled back when a statement fails, after a single approval (when one is asked). An unused transaction is \
rolled back after 5 minutes. MongoDB writes are not part of transactions. On DuckDB, SQL cannot read or write files or URLs for you \
(read_csv, read_parquet, COPY, ATTACH, INSTALL, LOAD and the like are refused at every access level): \
ask the user to open a file in tablex. To keep a `USE` or a harmless `SET` between calls (a database, a search_path, a time zone), open_session with pinned true returns a session_id for execute_query and the other statement tools; close_session ends it, and everything it held is gone. To show something to the \
user in the tablex app (opened for you when it is not running), open_table opens a table, view or collection in its \
sidebar and a data tab, and execute_and_show puts a query in an editor tab and runs it there, under \
the app's own rules: it runs a single read only; for a query that changes data, or one the user \
should review first, pass run false and tell the user to run it; on DuckDB it never runs, the \
user runs it. Neither returns data: use \
execute_query when you need the rows yourself. To change the user's saved connections, add_connection \
adds one (a uri or host, port, database and user; SQLite or DuckDB a path; the password as its own argument, \
never inside the uri), duplicate_connection copies one under a new name and remove_connection removes \
one with its saved passwords, and update_connection changes only the saved user name and/or password (a rotated credential) of one connection or of every saved one to a host. The user is asked to approve every call, once per call, in your client \
(an \
unanswered or declined question changes nothing and is final: do not retry it). A new or copied \
connection has no access setting of its own and follows the user's settings for its type, so you may \
not be able to use it until the user enables agent access for it. server_stats gives one snapshot of its load numbers (rates need two calls: counters end in _total). get_ddl writes out the statement that creates a table, view, routine, trigger, sequence or index (a MongoDB collection's options, validator and indexes as JSON). object_dependencies lists what a table, view, collection or column uses and what uses it, each graded certain, likely or possible. query_history searches the statements the user ran in the app (only on connections you may read; secrets hidden), and list_snippets and get_snippet read the snippets of the user's SQL editor, and list_dashboards and get_dashboard read the definitions of the user's dashboards (a grid of saved read queries: the connection, database, query, view and place of each widget, and the shared filters; nothing is run). generate_code writes a table or view as a type of a programming language (Rust, Go, TypeScript, Python, Java, C# or Kotlin). list_processes shows the sessions a database server is running (id, user, database, state, seconds, statement) and kill_process cancels the statement of one or ends it (always put to the user, only with read_write access, never on a production connection). A connection that comes from a Git project folder the user has open in tablex is listed with its `project`; one with an `unavailable` text (a folder the user has not trusted yet, a variable of its file that is not set) cannot be used until the user fixes that in tablex. On SQL Server, Oracle and Db2 a plan is not shown by explain_query (Oracle needs read_write and approval: the server writes it to PLAN_TABLE), `lock_timeout_secs` is refused, and what reaches files, other servers or the server's own settings (OPENROWSET, UTL_HTTP, a database link, xp_cmdshell, ADMIN_CMD) is refused or dangerous.";

/// The layer's code for a tool name it does not have; a protocol error here, not a tool result.
const UNKNOWN_TOOL: &str = "agent.unknown_tool";

/// Tool calls that may run at once. Each runs on tokio's blocking pool (see `main.rs` for the
/// arithmetic that keeps that pool from ever being exhausted); the 17th gets `agent.limit` at once
/// instead of queueing behind a statement that may run for the whole statement timeout.
pub const MAX_CONCURRENT_CALLS: usize = 16;

/// How long end-of-session cleanup (`ToolLayer::close_all`: driver disconnects, tunnels) may take
/// before the process gives up and exits.
pub const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(5);

/// How often open transactions are checked for the idle timeout (the layer also checks at the
/// start of every call). Each check runs on the blocking pool, one at a time.
pub const IDLE_SWEEP_INTERVAL: Duration = Duration::from_secs(15);

/// Why a server cannot be built.
#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    #[error("the input schema of tool `{0}` is not a JSON object")]
    InputSchemaNotObject(&'static str),
}

/// How the client reaches the server; recorded in every audit line of its calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Stdio,
    Http,
}

impl Transport {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Http => "http",
        }
    }
}

/// One per connection to a client (over HTTP: one per session, see [`McpServer::for_session`]).
#[derive(Clone)]
pub struct McpServer {
    layer: Arc<ToolLayer>,
    tools: Arc<[Tool]>,
    /// Cancelled when the client goes away (stdin closed or unreadable) or the process is told to
    /// stop; every running call is cancelled with it.
    gone: CancellationToken,
    /// One permit per running call, held until the layer has returned.
    calls: Arc<Semaphore>,
    /// The client's `initialize` was answered; a second one is refused.
    initialized: Arc<AtomicBool>,
    shutdown_deadline: Duration,
    sweep_interval: Duration,
    /// Who the layer takes this client to be (see [`ToolLayer::call_as`]): its transactions and
    /// pinned sessions are its own. One client on stdio, so `""`; a server that shares the layer
    /// between clients gives each its own (see [`with_owner`](Self::with_owner)).
    owner: Arc<str>,
    transport: Transport,
    /// Over HTTP: ends what the session's client holds in the layer when the session is gone (the
    /// last handler of it is dropped: `DELETE`, idle timeout, shutdown).
    _end_of_client: Option<Arc<EndOfClient>>,
}

/// The pinned sessions and transactions of a client of the tool layer end with the client: nobody
/// else can use them, and each holds a connection to the user's database server.
struct EndOfClient {
    layer: Arc<ToolLayer>,
    owner: Arc<str>,
}

impl Drop for EndOfClient {
    fn drop(&mut self) {
        if !self.layer.holds_client(&self.owner) {
            return;
        }
        // Rolling back waits for the server: not on the thread that drops the handler.
        let (layer, owner) = (Arc::clone(&self.layer), Arc::clone(&self.owner));
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn_blocking(move || layer.end_client(&owner));
            }
            Err(_) => layer.end_client(&owner),
        }
    }
}

/// Why `begin_transaction` and a pinned `open_session` are refused to a request that is not part
/// of a session.
const STATELESS_REFUSAL: &str = "this request is not part of an MCP session (the client did not \
initialize one: protocol revision 2026-07-28 and later are served one request at a time), so what \
it opens could never be named again by a later request and would only hold a connection; \
begin_transaction and open_session with pinned true need a client that keeps a session. Use \
execute_batch with use_transaction for a script that has to run as one transaction";

/// Whether the call opens something a later call has to name: a transaction or a pinned session.
fn opens_state(name: &str, arguments: &Value) -> bool {
    name == "begin_transaction"
        || (name == "open_session" && arguments.get("pinned").and_then(Value::as_bool) == Some(true))
}

impl McpServer {
    pub fn new(layer: Arc<ToolLayer>) -> Result<Self, ServerError> {
        let tools = layer
            .tools()
            .iter()
            .map(Self::describe)
            .collect::<Result<_, _>>()?;
        Ok(Self {
            layer,
            tools,
            gone: CancellationToken::new(),
            calls: Arc::new(Semaphore::new(MAX_CONCURRENT_CALLS)),
            initialized: Arc::new(AtomicBool::new(false)),
            shutdown_deadline: SHUTDOWN_DEADLINE,
            sweep_interval: IDLE_SWEEP_INTERVAL,
            owner: Arc::from(""),
            transport: Transport::Stdio,
            _end_of_client: None,
        })
    }

    /// Names the client this server talks to for the layer: an opaque id, unique among the clients
    /// that share the layer, which only they can use or end the transactions and pinned sessions
    /// they open under.
    #[must_use]
    pub fn with_owner(mut self, owner: impl Into<Arc<str>>) -> Self {
        self.owner = owner.into();
        self
    }

    /// Records `transport` in the audit line of every call (stdio unless said otherwise).
    #[must_use]
    pub fn with_transport(mut self, transport: Transport) -> Self {
        self.transport = transport;
        self
    }

    /// The handler of one HTTP session: the layer, the tool list and the budget of running calls
    /// are shared with every other session (the blocking pool is sized for 16 calls in all, see
    /// `main.rs`), the handshake state is the session's own, and its calls are cancelled when the
    /// server as a whole is told to stop. It is also a client of its own for the layer (see
    /// [`ToolLayer::call_as`]): the transactions and pinned sessions it opens cannot be used,
    /// committed or closed from another session, whatever id that one sends.
    #[must_use]
    pub fn for_session(&self) -> Self {
        static SESSIONS: AtomicU64 = AtomicU64::new(0);
        let owner: Arc<str> = Arc::from(format!("http-{}", SESSIONS.fetch_add(1, Ordering::Relaxed)));
        Self {
            gone: self.gone.child_token(),
            initialized: Arc::new(AtomicBool::new(false)),
            _end_of_client: Some(Arc::new(EndOfClient {
                layer: Arc::clone(&self.layer),
                owner: Arc::clone(&owner),
            })),
            owner,
            ..self.clone()
        }
    }

    /// Replaces [`IDLE_SWEEP_INTERVAL`] (tests).
    #[must_use]
    pub fn with_idle_sweep_interval(mut self, interval: Duration) -> Self {
        self.sweep_interval = interval;
        self
    }

    pub(crate) fn sweep_interval(&self) -> Duration {
        self.sweep_interval
    }

    /// The permits of the running calls: all [`MAX_CONCURRENT_CALLS`] are back once every call
    /// has returned.
    pub(crate) fn calls(&self) -> Arc<Semaphore> {
        Arc::clone(&self.calls)
    }

    /// Replaces [`SHUTDOWN_DEADLINE`] (tests).
    #[must_use]
    pub fn with_shutdown_deadline(mut self, deadline: Duration) -> Self {
        self.shutdown_deadline = deadline;
        self
    }

    /// The token [`serve`](Self::serve) cancels on disconnect.
    pub fn gone(&self) -> &CancellationToken {
        &self.gone
    }

    pub fn layer(&self) -> &Arc<ToolLayer> {
        &self.layer
    }

    pub(crate) fn shutdown_deadline(&self) -> Duration {
        self.shutdown_deadline
    }

    /// The layer's spec as an MCP tool: name, description and both schemas as the layer has them,
    /// and the annotations the layer states for the tool.
    fn describe(spec: &ToolSpec) -> Result<Tool, ServerError> {
        let input = spec
            .input_schema
            .as_object()
            .ok_or(ServerError::InputSchemaNotObject(spec.name))?;
        let mut tool = Tool::new(spec.name, spec.description, input.clone());
        if let Some(output) = spec.output_schema.as_object() {
            tool = tool.with_raw_output_schema(Arc::new(output.clone()));
        }
        if let Some(name) = ToolName::parse(spec.name) {
            let hints = name.hints();
            tool = tool.with_annotations(ToolAnnotations::from_raw(
                None,
                Some(hints.read_only),
                Some(hints.destructive),
                Some(hints.idempotent),
                Some(hints.open_world),
            ));
        }
        Ok(tool)
    }

    /// `isError` for a failure (the typed error stays in the content, for the model); the result
    /// as `structuredContent` too when the tool declares an output schema.
    fn result_of(outcome: &ToolOutcome, has_output_schema: bool) -> CallToolResult {
        if outcome.is_error() {
            CallToolResult::error(vec![ContentBlock::text(outcome.to_text())])
        } else if has_output_schema {
            CallToolResult::structured(outcome.to_json())
        } else {
            CallToolResult::success(vec![ContentBlock::text(outcome.to_text())])
        }
    }

    /// The tool is one this server lists and the user's tool list allows.
    fn offers(&self, name: &str) -> bool {
        self.tools.iter().any(|tool| tool.name == name) && self.layer.tool_allowed(name)
    }

    fn failure(code: &str, message: String, retryable: bool) -> ToolOutcome {
        ToolOutcome::Failure(ToolError {
            code: code.to_owned(),
            message,
            retryable,
        })
    }

    /// Runs the call on a blocking thread and waits for it. It is cancelled when the MCP request
    /// is (`notifications/cancelled`), when the client disconnects, and when this future is
    /// dropped; the wait continues after a cancel until the layer has returned, so the statement
    /// is really stopped and the session left consistent.
    async fn run_cancellable(
        &self,
        name: String,
        arguments: Value,
        request_cancelled: &CancellationToken,
        client: &Peer<RoleServer>,
    ) -> ToolOutcome {
        // What the client called itself at the handshake; the audit line records it as a hint.
        let origin = CallOrigin::new(
            self.transport.as_str(),
            client
                .peer_info()
                .as_deref()
                .map(|info| info.client_info.name.as_str()),
        );
        // No queueing: a full house is answered at once.
        let Ok(permit) = Arc::clone(&self.calls).try_acquire_owned() else {
            return Self::failure(
                "agent.limit",
                format!(
                    "too many tool calls are running ({MAX_CONCURRENT_CALLS}); wait for one to \
                     finish or cancel one"
                ),
                true,
            );
        };
        let token = CancelToken::new();
        let guard = token.cancel_on_drop();
        let layer = Arc::clone(&self.layer);
        let owner = Arc::clone(&self.owner);
        let call_token = token.clone();
        // The approver asks the user through this call's client; it runs on the blocking thread.
        let caller = Caller::new(client.clone(), tokio::runtime::Handle::current()).with_cancel(token.clone());
        let mut call = tokio::task::spawn_blocking(move || {
            let _caller = caller.enter();
            let outcome = layer.call_as_from(&owner, &name, arguments, &call_token, &origin);
            // Released when the layer has really returned, not when the handler gave up waiting.
            drop(permit);
            outcome
        });
        let joined = tokio::select! {
            joined = &mut call => joined,
            // Detached: the statement's hook is the driver's blocking cancel (a new connection to
            // the server), which must never run on this runtime's only thread.
            () = request_cancelled.cancelled() => {
                token.cancel_detached();
                call.await
            }
            () = self.gone.cancelled() => {
                token.cancel_detached();
                call.await
            }
        };
        guard.disarm();
        // A panic inside the call: no payload goes out (it may carry connection text).
        joined.unwrap_or_else(|_| {
            Self::failure(
                "mcp.internal",
                "the tool call failed inside tablex-mcp".to_owned(),
                false,
            )
        })
    }
}

impl ServerHandler for McpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().enable_resources().enable_prompts().build())
            .with_server_info(Implementation::new(crate::NAME, env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }

    /// The first `initialize` is answered with the server's info (rmcp has already recorded the
    /// client's capabilities from it). A second one is refused: the default handler would replace
    /// the capabilities the client declared, and with them what the approver believes about it
    /// (can it be asked?) for the rest of the session.
    async fn initialize(
        &self,
        _request: InitializeRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, ErrorData> {
        if self.initialized.swap(true, Ordering::SeqCst) {
            return Err(ErrorData::invalid_request(
                "this session is already initialized",
                None,
            ));
        }
        Ok(self.get_info())
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        // Only the tools the user's allowlist lets through now.
        let allowed = self
            .tools
            .iter()
            .filter(|tool| self.layer.tool_allowed(&tool.name))
            .cloned()
            .collect();
        Ok(ListToolsResult::with_all_items(allowed))
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, ErrorData> {
        // The prompt works through `get_agent_settings` and `update_agent_settings`: it is offered
        // only where the user's tool list still allows both.
        let offered = crate::prompts::available(|name| self.offers(name));
        Ok(ListPromptsResult::with_all_items(offered))
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, ErrorData> {
        if !crate::prompts::available(|name| self.offers(name)).iter().any(|prompt| prompt.name == request.name) {
            return Err(ErrorData::invalid_params(format!("unknown prompt `{}`", request.name), None));
        }
        crate::prompts::get(&request.name, request.arguments.as_ref())
            .map(Into::into)
            .ok_or_else(|| ErrorData::invalid_params(format!("unknown prompt `{}`", request.name), None))
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        let (layer, owner) = (Arc::clone(&self.layer), Arc::clone(&self.owner));
        let resources = tokio::task::spawn_blocking(move || crate::resources::list(&layer, &owner))
            .await
            .map_err(|_| ErrorData::internal_error("listing the resources failed inside tablex-mcp", None))?;
        Ok(ListResourcesResult::with_all_items(resources))
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, ErrorData> {
        Ok(ListResourceTemplatesResult::with_all_items(crate::resources::templates()))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        // Cancelled with the request, like a tool call.
        let token = CancelToken::new();
        let guard = token.cancel_on_drop();
        let (layer, owner, uri) = (Arc::clone(&self.layer), Arc::clone(&self.owner), request.uri);
        let call_token = token.clone();
        let mut read = tokio::task::spawn_blocking(move || crate::resources::read(&layer, &owner, &uri, &call_token));
        let joined = tokio::select! {
            joined = &mut read => joined,
            () = context.ct.cancelled() => {
                token.cancel_detached();
                read.await
            }
            () = self.gone.cancelled() => {
                token.cancel_detached();
                read.await
            }
        };
        guard.disarm();
        match joined {
            Ok(Ok(contents)) => Ok(ReadResourceResult::new(vec![ResourceContents::text(contents.text, contents.uri)
                .with_mime_type(contents.mime_type)])
            .into()),
            Ok(Err(crate::resources::ReadError::NotFound(message))) => Err(ErrorData::invalid_params(message, None)),
            Ok(Err(crate::resources::ReadError::Failed(message))) => Err(ErrorData::invalid_params(message, None)),
            Err(_) => Err(ErrorData::internal_error("reading the resource failed inside tablex-mcp", None)),
        }
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let name = request.name.into_owned();
        let has_output_schema = self
            .tools
            .iter()
            .find(|tool| tool.name == name.as_str())
            .is_some_and(|tool| tool.output_schema.is_some());
        let arguments = request.arguments.map_or(Value::Null, Value::Object);
        // A handler that never answered an `initialize` serves one request (HTTP, revision
        // 2026-07-28 and later): its owner is gone with the request.
        if self.transport == Transport::Http
            && !self.initialized.load(Ordering::SeqCst)
            && opens_state(&name, &arguments)
        {
            let outcome = Self::failure("agent.unsupported", STATELESS_REFUSAL.to_owned(), false);
            return Ok(Self::result_of(&outcome, has_output_schema).into());
        }
        let outcome = self
            .run_cancellable(name, arguments, &context.ct, &context.peer)
            .await;
        if outcome.code() == Some(UNKNOWN_TOOL) {
            let message = match &outcome {
                ToolOutcome::Failure(error) => error.message.clone(),
                ToolOutcome::Success(_) => String::new(),
            };
            return Err(ErrorData::invalid_params(message, None));
        }
        Ok(Self::result_of(&outcome, has_output_schema).into())
    }
}
