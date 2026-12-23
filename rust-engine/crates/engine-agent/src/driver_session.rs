//! The one real [`Session`]: an adapter over `engine_driver_host`'s
//! [`SharedDriverSession`]. A front end only has to open the driver session
//! (credentials, tunnel, URI, driver loading) and wrap it:
//!
//! ```ignore
//! let driver_session = handle.connect(&request_json)?;
//! let session = DriverSessionAdapter::new(handle, driver_session).with_secrets(vec![password]);
//! ```
//!
//! Statements run through a lock-free [`QueryRunner`](engine_driver_host::QueryRunner)
//! (a slow query never queues the navigator behind it); the session lock is
//! taken only to read the finished page, whose cells are rendered as text in
//! small chunks so the byte cap stops the read early.

use crate::cancel::CancelToken;
use crate::error::AgentError;
use crate::limits::{Limits, RowCollector};
use crate::ports::{
    ConnectionKind, Language, Node, NodeLevel, NodePage, NodeQuery, RoutinePage, RoutineQuery,
    RunRequest, Session, SessionInfo, TableRef, TxControl,
};
use crate::result::{QueryResult, ResultColumn};
use crate::secret::SecretText;
use crate::table::TableDescription;
use engine_driver_api::sql::{
    SchemaObjectKind, SchemaObjectRef, SchemaObjectSource, SqlColumnNode, SqlObjectRef,
    TableColumn, TableProperties,
};
use crate::dynamodb::{self, PageMarks};
use engine_driver_api::{
    CancelRequest, Capability, NavigatorRequest, QueryRequest, SqlDialectInfo, BYTE_BOUND_METADATA, MISSING_CELLS_METADATA,
    NEXT_TOKEN_METADATA, READ_SUMMARY_METADATA,
};
use engine_driver_host::{DriverHandle, DriverSession, LoaderError, SharedDriverSession};
use engine_driver_kit::sql::SqlLexOptions;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

/// How many bytes of DynamoDB items a page may take per byte of the result limit (cells are cut to theirs, so more is
/// read than is shown).
const PAGE_BYTES_PER_RESULT_BYTE: usize = 4;

/// Rows rendered per `render_cell_batch` call.
const READ_CHUNK_ROWS: u64 = 64;
const TABLE_KINDS: [&str; 4] = ["table", "view", "materialized_view", "collection"];

pub struct DriverSessionAdapter {
    handle: Arc<DriverHandle>,
    session: Arc<SharedDriverSession>,
    connection_id: u64,
    kind: ConnectionKind,
    lex: Option<SqlLexOptions>,
    secrets: Vec<SecretText>,
    /// DuckDB: the instance has file access off and a locked configuration, as the driver reported
    /// it in its connect reply. Nothing else is asked: a query is answered by what the database
    /// file defines, and the file is the user's data, not the agent's to trust.
    file_access_locked: bool,
}

impl DriverSessionAdapter {
    /// Wraps a freshly connected driver session. Fails with
    /// `agent.unsupported` when the driver is not one of the engines the
    /// agent tools know.
    pub fn new(handle: Arc<DriverHandle>, session: DriverSession) -> Result<Self, AgentError> {
        let capabilities = handle.capabilities();
        let kind = ConnectionKind::from_driver_id(&capabilities.driver).ok_or_else(|| {
            AgentError::Unsupported(format!(
                "driver `{}` is not supported by the agent tools",
                capabilities.driver
            ))
        })?;
        let lex = session_lex(
            kind,
            session
                .connection_dialect()
                .or(capabilities.sql_dialect.as_ref()),
            session.server_version(),
        );
        let connection_id = session.connection_id();
        let file_access_locked = kind == ConnectionKind::DuckDb && session.file_access_locked();
        Ok(Self {
            handle,
            session: Arc::new(SharedDriverSession::new(session)),
            connection_id,
            kind,
            lex,
            secrets: Vec::new(),
            file_access_locked,
        })
    }

    /// Exact secret values to scrub from errors and the audit log.
    #[must_use]
    pub fn with_secrets(mut self, secrets: Vec<SecretText>) -> Self {
        self.secrets = secrets;
        self
    }

    /// The shared driver session, for a front end that needs to release or
    /// inspect it.
    ///
    /// **The agent must have its OWN driver session, never the user's
    /// interactive one.** Read-only execution is applied to the connection while
    /// a statement runs (SQLite `PRAGMA query_only` is connection-wide, MySQL and
    /// PostgreSQL wrap the statement in a read-only transaction), and an open
    /// transaction of the user's decides the mode (MySQL refuses with
    /// `query.read_only_unavailable`; PostgreSQL falls back to a savepoint). Open
    /// a separate session in [`SessionProvider::open`](crate::SessionProvider::open)
    /// and, where the database has one, connect it with a **read-only role** for
    /// agent access `read` and below: a read is only as strong as the database
    /// user it runs as (foreign-data-wrapper tables, user-defined functions and
    /// extensions are outside the classifier and the denylist).
    pub fn shared(&self) -> &Arc<SharedDriverSession> {
        &self.session
    }

    /// One command through the driver's `mongo.command` op. A lock-free runner per command, so a
    /// cancel reaches it from any thread and a command after a cancel (closing a cursor) gets an
    /// operation of its own.
    fn mongo_run(
        &self,
        database: &str,
        command: &Value,
        max_time: Duration,
        cancel: &CancelToken,
        read_only: bool,
    ) -> Result<Value, AgentError> {
        if !self.handle.capabilities().has(Capability::MongoCommand) {
            return Err(AgentError::Unsupported(
                "this MongoDB driver is too old to be queried by agents; update it in Driver Manager"
                    .into(),
            ));
        }
        if cancel.is_cancelled() {
            return Err(AgentError::Cancelled);
        }
        let runner = self.session.query_runner().map_err(map_error)?;
        let operation_id = runner.operation_id();
        let _hook = {
            let handle = Arc::clone(&self.handle);
            let connection_id = self.connection_id;
            cancel.on_cancel(move || {
                let _ = handle.cancel_operation(connection_id, &CancelRequest { operation_id });
            })
        };
        let request = json!({
            "operation_id": operation_id.0,
            "database": database,
            "command": command,
            "read_only": read_only,
            "max_time_ms": u64::try_from(max_time.as_millis()).unwrap_or(u64::MAX),
        });
        let response = runner
            .mongo_command(&request.to_string())
            .map_err(map_error)?;
        let envelope: CommandEnvelope = serde_json::from_str(&response).map_err(|error| {
            AgentError::driver("query.malformed", format!("bad driver reply: {error}"), false)
        })?;
        match envelope {
            CommandEnvelope {
                ok: true,
                value: Some(body),
                ..
            } => Ok(body.reply),
            CommandEnvelope {
                error: Some(error), ..
            } => Err(map_error(LoaderError::DriverRejected {
                code: error.code,
                message: error.message,
                retryable: error.retryable,
            })),
            _ => Err(AgentError::driver(
                "query.malformed",
                "the driver's reply has neither a value nor an error",
                false,
            )),
        }
    }

    fn navigate(
        &self,
        request: &NavigatorRequest,
    ) -> Result<engine_driver_api::NavigatorPage, AgentError> {
        let json =
            serde_json::to_string(request).map_err(|e| AgentError::Internal(e.to_string()))?;
        let mut session = self
            .session
            .lock()
            .map_err(|_| AgentError::Internal("driver session lock poisoned".into()))?;
        session.list_nav_nodes(&json).map_err(map_error)
    }

    fn rich_describe(&self) -> bool {
        self.handle
            .capabilities()
            .has(Capability::MetadataTableProperties)
    }

    fn supports_schemas(&self) -> bool {
        self.handle
            .capabilities()
            .sql_dialect
            .as_ref()
            .is_some_and(|dialect| dialect.supports_schemas)
    }

    /// Whether the driver advertises `kind` among its navigator kinds (an empty list is a driver
    /// that does not say). A driver that does not know a kind would answer a listing of its
    /// tables instead of nothing.
    fn lists_kind(&self, kind: SchemaObjectKind) -> bool {
        let kinds = &self.handle.capabilities().navigator_kinds;
        kinds.is_empty() || kinds.iter().any(|known| known == kind.as_str())
    }

    fn describe_from_columns(&self, table: &TableRef) -> Result<TableDescription, AgentError> {
        let object = object_ref(table);
        let payload =
            serde_json::to_value(&object).map_err(|e| AgentError::Internal(e.to_string()))?;
        let page = self.navigate(&NavigatorRequest {
            parent: None,
            database: table.database.clone(),
            payload: Some(payload),
            cursor: None,
            limit: 5000,
        })?;
        let columns: Vec<TableColumn> = page
            .nodes
            .iter()
            .filter(|node| node.kind == "column")
            .filter_map(|node| serde_json::from_value::<SqlColumnNode>(node.payload.clone()).ok())
            .map(|node| node.details)
            .collect();
        if columns.is_empty() {
            return Err(AgentError::driver(
                "describe.not_found",
                format!("no table or view named `{}`", table.name),
                false,
            ));
        }
        Ok(TableDescription::from_columns(
            table.name.clone(),
            table.database.clone(),
            table.schema.clone(),
            &columns,
        ))
    }

    /// The driver's `describe_object` of a table; `sample: false` tells the DynamoDB driver to read no item.
    fn properties(&self, table: &TableRef, sample: bool) -> Result<TableProperties, AgentError> {
        if !self.rich_describe() {
            return Err(AgentError::Unsupported(
                "this driver describes columns only: it has no keys, triggers or DDL to read".into(),
            ));
        }
        let mut request = serde_json::to_value(object_ref(table))
            .map_err(|e| AgentError::Internal(e.to_string()))?;
        if !sample {
            request["sample"] = json!(false);
        }
        let response = self.session.describe_object(&request).map_err(map_error)?;
        serde_json::from_value(response)
            .map_err(|error| AgentError::driver("describe.malformed", error.to_string(), false))
    }

    /// What a DynamoDB page says beside its cells: the metadata of its Arrow columns.
    fn page_marks(&self, page: &engine_driver_api::QueryPage) -> Result<PageMarks, AgentError> {
        let unreadable = |error: &dyn std::fmt::Display| AgentError::driver("query.malformed", format!("the page of the driver cannot be read: {error}"), false);
        let lease = self
            .session
            .lock()
            .map_err(|_| AgentError::Internal("driver session lock poisoned".into()))?
            .acquire_arrow_page(page.page_id, 0, page.row_count)
            .map_err(|error| unreadable(&error))?;
        // SAFETY: a lease of the driver's own Arrow export, validated on the way in and owned here alone.
        let imported = unsafe { lease.into_record_batch() }.map_err(|error| unreadable(&error))?;
        let mut marks = PageMarks::default();
        for field in imported.batch.schema().fields() {
            let metadata = field.metadata();
            marks.missing.push(metadata.get(MISSING_CELLS_METADATA).map_or_else(Vec::new, |hex| dynamodb::bitmap(hex)));
            marks.next_token = marks.next_token.or_else(|| metadata.get(NEXT_TOKEN_METADATA).cloned());
            marks.byte_bound |= metadata.contains_key(BYTE_BOUND_METADATA);
            marks.read = marks.read.or_else(|| metadata.get(READ_SUMMARY_METADATA).and_then(|text| serde_json::from_str(text).ok()));
        }
        Ok(marks)
    }

    /// Reads the rows of an open page into a collector, in chunks.
    fn read_rows(
        &self,
        page: &engine_driver_api::QueryPage,
        collector: &mut RowCollector,
        marks: Option<&PageMarks>,
    ) -> Result<(), AgentError> {
        let columns = collector.column_count() as u64;
        let mut session = self
            .session
            .lock()
            .map_err(|_| AgentError::Internal("driver session lock poisoned".into()))?;
        let mut start = 0;
        while start < page.row_count {
            let count = READ_CHUNK_ROWS.min(page.row_count - start);
            let batch = session
                .render_cell_batch(page.page_id, start, count, 0, columns)
                .map_err(map_error)?;
            let mut cells = (0..batch.cell_count()).map(|index| batch.cell(index));
            for index in 0..count {
                let mut row = Vec::with_capacity(columns as usize);
                for column in 0..columns as usize {
                    let cell = cells.next().flatten().ok_or_else(|| {
                        AgentError::Internal("the driver returned a short cell batch".into())
                    })?;
                    let missing = marks.is_some_and(|marks| marks.is_missing(start + index, column));
                    row.push(if missing { dynamodb::MISSING.into() } else { cell.text });
                }
                if collector.push_row(row).is_break() {
                    return Ok(());
                }
            }
            start += count;
        }
        Ok(())
    }
}

fn object_ref(table: &TableRef) -> SqlObjectRef {
    SqlObjectRef {
        database: table.database.clone(),
        schema: table.schema.clone(),
        object: table.name.clone(),
    }
}

/// Maps a driver error to the tool layer's error, keeping its code.
pub fn map_error(error: LoaderError) -> AgentError {
    match error {
        LoaderError::DriverRejected {
            code,
            message,
            retryable,
        } => {
            if code == "query.read_only_violation" {
                AgentError::WriteRefused(format!(
                    "the statement tried to write, but statements the policy treats as reads run read-only: {message}"
                ))
            } else if code.ends_with(".cancelled") {
                AgentError::Cancelled
            } else if code.ends_with(".not_connected") {
                AgentError::NotConnected(format!(
                    "the connection was lost ({message}); call open_session again"
                ))
            } else if code == engine_driver_api::sql::codes::QUERY_CONFIRMATION_REQUIRED {
                AgentError::DangerousRefused(format!("the driver asks for confirmation: {message}"))
            } else {
                AgentError::Driver {
                    code,
                    message,
                    retryable,
                }
            }
        }
        LoaderError::UnsupportedFeature { feature } => {
            AgentError::Unsupported(format!("the driver does not support `{feature}`"))
        }
        other => AgentError::driver("driver.error", other.to_string(), false),
    }
}

/// The lexer options this connection's SQL is read with: the engine's preset moved
/// by the dialect the session reported (its `sql_mode` for MySQL/MariaDB, else the
/// driver's static one), and read as the server version reads versioned comments.
fn session_lex(
    kind: ConnectionKind,
    dialect: Option<&SqlDialectInfo>,
    server_version: Option<u32>,
) -> Option<SqlLexOptions> {
    let mut lex = kind.lex_options()?;
    if let Some(dialect) = dialect {
        lex = lex.with_session_dialect(dialect);
    }
    if let Some(version) = server_version {
        lex = lex.with_server_version(version);
    }
    Some(lex)
}

impl DriverSessionAdapter {
    /// One driver query of any kind through a lock-free runner, read into a result of at most `row_limit` rows.
    #[allow(clippy::too_many_arguments)]
    fn run_kind(
        &self,
        kind: &str,
        payload: Value,
        database: Option<String>,
        object: Option<String>,
        row_limit: usize,
        limits: &Limits,
        read_only: bool,
        cancel: &CancelToken,
    ) -> Result<QueryResult, AgentError> {
        if cancel.is_cancelled() {
            return Err(AgentError::Cancelled);
        }
        // A lock-free runner: the operation id is registered before the
        // request carries it, and cancel can reach it from any thread.
        let runner = self.session.query_runner().map_err(map_error)?;
        let operation_id = runner.operation_id();
        let _hook = {
            let handle = Arc::clone(&self.handle);
            let connection_id = self.connection_id;
            cancel.on_cancel(move || {
                let _ = handle.cancel_operation(connection_id, &CancelRequest { operation_id });
            })
        };
        // What the notes on a DynamoDB page are about: its statement, and whether it went on from a token.
        let sql = (self.kind == ConnectionKind::Dynamodb).then(|| payload["sql"].as_str().map(str::to_owned)).flatten();
        let resumed = payload.get("next_token").is_some();
        let query = serde_json::to_string(&QueryRequest {
            kind: kind.into(),
            operation_id,
            database,
            object,
            offset: 0,
            limit: row_limit as u64,
            payload,
        })
        .map_err(|e| AgentError::Internal(e.to_string()))?;
        let page = runner.open_query(&query).map_err(map_error)?;
        // Register the page with the session (so a disconnect releases it) and
        // always release it once read.
        {
            let mut session = self.session.lock().map_err(|_| {
                runner.release_page(page.page_id);
                AgentError::Internal("driver session lock poisoned".into())
            })?;
            session
                .adopt_page(&runner, page.page_id)
                .map_err(map_error)?;
        }
        let mut collector =
            RowCollector::new(page_columns(&page), row_limit, limits);
        let marks = (self.kind == ConnectionKind::Dynamodb).then(|| self.page_marks(&page)).transpose();
        let read = marks.and_then(|marks| self.read_rows(&page, &mut collector, marks.as_ref()).map(|()| marks));
        // Release regardless of the read outcome.
        if let Ok(mut session) = self.session.lock() {
            let _ = session.release_page(page.page_id);
        }
        let marks = read?;
        let affected = page
            .columns
            .is_empty()
            .then_some(page.total_count)
            .flatten();
        let mut result = collector.finish(page.flags.truncated, affected);
        result.read_only_enforced = read_only;
        if let Some(marks) = marks {
            let text = sql.unwrap_or_default();
            dynamodb::annotate(&mut result, &text, resumed, marks, page.row_count);
        }
        Ok(result)
    }
}

impl Session for DriverSessionAdapter {
    fn info(&self) -> SessionInfo {
        SessionInfo {
            kind: self.kind,
            language: self.kind.language(),
            lex: self.lex,
            supports_schemas: self.supports_schemas(),
            rich_describe: self.rich_describe(),
            file_access_locked: self.file_access_locked,
        }
    }

    fn list_nodes(&self, level: NodeLevel, query: &NodeQuery) -> Result<NodePage, AgentError> {
        let mut payload = serde_json::Map::new();
        if let Some(database) = &query.database {
            payload.insert("database".into(), json!(database));
        }
        if level == NodeLevel::Tables {
            if let Some(schema) = &query.schema {
                payload.insert("schema".into(), json!(schema));
            }
            if let Some(filter) = &query.filter {
                payload.insert("filter".into(), json!(filter));
            }
        }
        let page = self.navigate(&NavigatorRequest {
            parent: None,
            database: query.database.clone(),
            payload: (!payload.is_empty()).then_some(Value::Object(payload)),
            cursor: query.cursor.clone(),
            limit: query.limit as u64,
        })?;
        let wanted = |kind: &str| match level {
            NodeLevel::Databases => kind == "database",
            NodeLevel::Schemas => kind == "schema",
            NodeLevel::Tables => TABLE_KINDS.contains(&kind),
        };
        let nodes = page
            .nodes
            .into_iter()
            .filter(|node| wanted(&node.kind))
            .map(|node| {
                // The payload names the object exactly (the label may carry
                // counts, e.g. Redis `db0 (3 keys)`).
                let key = match level {
                    NodeLevel::Databases => "database",
                    NodeLevel::Schemas => "schema",
                    NodeLevel::Tables => "object",
                };
                let name = node
                    .payload
                    .get(key)
                    .and_then(Value::as_str)
                    .map_or(node.label, str::to_owned);
                Node {
                    name,
                    kind: node.kind,
                    comment: node
                        .payload
                        .get("comment")
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                        .map(str::to_owned),
                }
            })
            .collect();
        Ok(NodePage {
            nodes,
            next_cursor: page.next_cursor,
        })
    }

    fn describe_table(&self, table: &TableRef) -> Result<TableDescription, AgentError> {
        if !self.rich_describe() {
            return self.describe_from_columns(table);
        }
        let properties = self.table_properties(table)?;
        Ok(TableDescription::from_properties(
            table.name.clone(),
            table.database.clone(),
            table.schema.clone(),
            properties,
            usize::MAX,
        ))
    }

    fn describe_declared(&self, table: &TableRef) -> Result<TableDescription, AgentError> {
        if self.kind != ConnectionKind::Dynamodb {
            return self.describe_table(table);
        }
        // (Without `describe_object` the columns would come from the navigator, which samples.)
        let properties = self.properties(table, false)?;
        Ok(TableDescription::from_properties(
            table.name.clone(),
            table.database.clone(),
            table.schema.clone(),
            properties,
            usize::MAX,
        ))
    }

    fn table_properties(&self, table: &TableRef) -> Result<TableProperties, AgentError> {
        self.properties(table, true)
    }

    fn list_routines(&self, query: &RoutineQuery) -> Result<RoutinePage, AgentError> {
        if !self.lists_kind(query.kind) {
            return Ok(RoutinePage::default());
        }
        // The request the navigator sends for a schema's objects of one kind.
        let schemas = self.supports_schemas();
        let mut payload = serde_json::Map::new();
        let mut parent = None;
        if let Some(database) = &query.database {
            payload.insert("database".into(), json!(database));
            parent = Some(format!("database:{database}"));
            if let (true, Some(schema)) = (schemas, &query.schema) {
                payload.insert("schema".into(), json!(schema));
                parent = Some(format!("schema:{database}:{schema}"));
            }
        }
        if let Some(filter) = &query.filter {
            payload.insert("filter".into(), json!(filter));
        }
        payload.insert("kind".into(), json!(query.kind.as_str()));
        let page = self.navigate(&NavigatorRequest {
            parent,
            database: query.database.clone(),
            payload: Some(Value::Object(payload)),
            cursor: query.cursor.clone(),
            limit: query.limit as u64,
        })?;
        let routines = page
            .nodes
            .into_iter()
            .filter(|node| node.kind == query.kind.as_str())
            .map(|node| {
                serde_json::from_value::<SchemaObjectRef>(node.payload).unwrap_or_else(|_| {
                    SchemaObjectRef {
                        database: query.database.clone(),
                        schema: query.schema.clone(),
                        kind: query.kind,
                        name: node.label,
                        arguments: None,
                        table: None,
                        identity: None,
                    }
                })
            })
            .collect();
        Ok(RoutinePage {
            routines,
            next_cursor: page.next_cursor,
        })
    }

    fn routine_source(&self, reference: &SchemaObjectRef) -> Result<String, AgentError> {
        if !self.rich_describe() || !self.lists_kind(reference.kind) {
            return Err(AgentError::Unsupported(format!(
                "this database has no readable {} objects",
                reference.kind.as_str()
            )));
        }
        let request =
            serde_json::to_value(reference).map_err(|e| AgentError::Internal(e.to_string()))?;
        let response = self.session.describe_object(&request).map_err(map_error)?;
        serde_json::from_value::<SchemaObjectSource>(response)
            .map(|described| described.source)
            .map_err(|error| AgentError::driver("describe.malformed", error.to_string(), false))
    }

    fn run(
        &self,
        request: &RunRequest<'_>,
        cancel: &CancelToken,
    ) -> Result<QueryResult, AgentError> {
        let capabilities = self.handle.capabilities();
        // Read-only execution is requested only where the driver advertises it.
        let read_only = request.read_only
            && request.language == Language::Sql
            && capabilities.has(Capability::QueryReadOnly);
        let (kind, mut payload) = match request.language {
            Language::Sql if capabilities.has(Capability::QuerySql) => {
                ("sql", json!({"sql": request.text}))
            }
            Language::Redis if capabilities.has(Capability::QueryRedisCommand) => {
                let mut payload = json!({"command": request.text});
                // Where in a cluster the layer's own statement runs (see `processes::REDIS_TARGET`).
                if let Some(target) = request
                    .database
                    .and_then(|database| database.strip_prefix(crate::processes::REDIS_TARGET))
                {
                    match target.split_once(' ') {
                        Some(("on", node)) => payload["node"] = json!(node),
                        _ => payload["scope"] = json!(target),
                    }
                }
                ("redis.command", payload)
            }
            _ => {
                return Err(AgentError::Unsupported(
                    "the driver cannot run this kind of statement".into(),
                ))
            }
        };
        if request.confirmed {
            payload["confirmed"] = json!(true);
        }
        if self.kind == ConnectionKind::Dynamodb {
            if let Some(token) = &request.limits.page_token {
                payload["next_token"] = json!(token);
            }
            // Items of hundreds of kilobytes would have the driver read tens of megabytes of which the cell and result
            // limits show a little: the page ends at a few times what a result may hold, with the token to go on.
            payload["page_bytes"] = json!(request.limits.max_result_bytes.saturating_mul(PAGE_BYTES_PER_RESULT_BYTE));
        }
        if read_only {
            payload["read_only"] = json!(true);
        }
        let database = request
            .database
            .map(str::to_owned)
            .filter(|database| !database.is_empty() && !database.starts_with(crate::processes::REDIS_TARGET));
        self.run_kind(kind, payload, database, None, request.row_limit, request.limits, read_only, cancel)
    }

    /// One raw command through the driver's `mongo.command` op, `read_only`: the driver
    /// refuses every command that can write (and a pipeline with `$out` / `$merge`) before it
    /// sends anything.
    fn mongo_command(
        &self,
        database: &str,
        command: &Value,
        max_time: Duration,
        cancel: &CancelToken,
    ) -> Result<Value, AgentError> {
        self.mongo_run(database, command, max_time, cancel, true)
    }

    /// The same op without `read_only`, for the write commands the tool layer builds itself.
    fn mongo_write(
        &self,
        database: &str,
        command: &Value,
        max_time: Duration,
        cancel: &CancelToken,
    ) -> Result<Value, AgentError> {
        // The one thing this method sends: the driver's read-only guard is off for it.
        let first = command
            .as_object()
            .and_then(|command| command.keys().next())
            .map(String::as_str);
        if !matches!(
            first,
            Some(
                "insert"
                    | "update"
                    | "delete"
                    | "findAndModify"
                    | "createIndexes"
                    | "dropIndexes"
                    | "drop"
                    | "renameCollection"
                    | "aggregate"
                    | "killOp"
            )
        ) {
            return Err(AgentError::Internal(
                "a MongoDB write is an insert, update, delete, findAndModify, createIndexes, dropIndexes, drop, renameCollection or writing aggregate command".into(),
            ));
        }
        self.mongo_run(database, command, max_time, cancel, false)
    }

    fn nats_query(
        &self,
        kind: &str,
        object: Option<&str>,
        payload: &Value,
        row_limit: usize,
        limits: &Limits,
        cancel: &CancelToken,
    ) -> Result<QueryResult, AgentError> {
        if !self.handle.capabilities().has_token("query.nats") {
            return Err(AgentError::Unsupported("the NATS driver is too old for this tool; update it in the Driver Manager".into()));
        }
        self.run_kind(kind, payload.clone(), None, object.map(str::to_owned), row_limit, limits, false, cancel)
    }

    fn nats_change(&self, kind: &str, object: Option<&str>, payload: &Value, cancel: &CancelToken) -> Result<u64, AgentError> {
        if cancel.is_cancelled() {
            return Err(AgentError::Cancelled);
        }
        if !self.handle.capabilities().supports_mutation_kind(kind) {
            return Err(AgentError::Unsupported(format!("the NATS driver does not know the change `{kind}`; update it in the Driver Manager")));
        }
        let operation = self.session.lock().map_err(|_| AgentError::Internal("driver session lock poisoned".into()))?.begin_operation().map_err(map_error)?;
        let operation_id = operation.id();
        let _hook = {
            let handle = Arc::clone(&self.handle);
            let connection_id = self.connection_id;
            cancel.on_cancel(move || {
                let _ = handle.cancel_operation(connection_id, &CancelRequest { operation_id });
            })
        };
        let request = engine_driver_api::MutationRequest {
            operation_id,
            kind: kind.to_owned(),
            database: None,
            object: object.map(str::to_owned),
            identity: json!({}),
            payload: payload.clone(),
        };
        let result = self.session.lock().map_err(|_| AgentError::Internal("driver session lock poisoned".into()))?.mutate(&request).map_err(map_error)?;
        Ok(result.affected_rows)
    }

    /// `BEGIN` / `COMMIT` / `ROLLBACK` as a plain driver query, not read-only and not through
    /// the agent policy (which refuses statements that change transaction state). Only for the
    /// engines whose transaction lives on one session (see
    /// [`ConnectionKind::supports_transactions`]).
    fn control(&self, action: TxControl, cancel: &CancelToken) -> Result<(), AgentError> {
        if !self.kind.supports_transactions() {
            return Err(AgentError::Unsupported(
                "transactions are available on PostgreSQL, MySQL, MariaDB, SQLite, DuckDB, SQL Server, Oracle, Db2 and Firebird connections".into(),
            ));
        }
        self.run(
            &RunRequest {
                language: Language::Sql,
                text: action.sql_for(self.kind),
                database: None,
                limits: &Limits::default(),
                row_limit: 1,
                confirmed: false,
                read_only: false,
            },
            cancel,
        )
        .map(drop)
    }

    fn disconnect(&self) {
        if let Ok(mut session) = self.session.lock() {
            let _ = session.disconnect();
        }
    }

    fn secrets(&self) -> Vec<SecretText> {
        self.secrets.clone()
    }
}

/// The driver's response envelope of `mongo.command`.
#[derive(Deserialize)]
struct CommandEnvelope {
    ok: bool,
    #[serde(default)]
    value: Option<CommandReply>,
    #[serde(default)]
    error: Option<CommandErrorBody>,
}

#[derive(Deserialize)]
struct CommandReply {
    reply: Value,
}

#[derive(Deserialize)]
struct CommandErrorBody {
    code: String,
    message: String,
    #[serde(default)]
    retryable: bool,
}

fn page_columns(page: &engine_driver_api::QueryPage) -> Vec<ResultColumn> {
    page.columns
        .iter()
        .map(|column| ResultColumn {
            name: column.name.clone(),
            data_type: column.data_type.clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::functions::blocked_function;

    fn dialect(backslash: bool, double_quote: bool, bracket: bool) -> SqlDialectInfo {
        SqlDialectInfo {
            identifier_quote: "`".into(),
            string_literal_quote: "'".into(),
            supports_schemas: false,
            database_qualified_names: true,
            like_requires_text_cast: false,
            string_backslash_escapes: backslash,
            double_quote_identifiers: double_quote,
            bracket_identifiers: bracket,
        }
    }

    #[test]
    fn the_connection_dialect_decides_how_the_text_is_lexed() {
        let kind = ConnectionKind::MySql;
        let default = dialect(true, false, false);
        let ansi = dialect(true, true, false);
        let lex = |dialect: &SqlDialectInfo| session_lex(kind, Some(dialect), None).unwrap();
        assert_eq!(lex(&default), SqlLexOptions::mysql());
        assert!(lex(&ansi).double_quote_is_identifier);
        assert!(!lex(&dialect(false, false, false)).backslash_escapes);
        assert!(lex(&dialect(true, true, true)).bracket_identifiers);
        // No dialect at all: the preset; the version rides along.
        assert_eq!(session_lex(kind, None, None), kind.lex_options());
        assert_eq!(
            session_lex(kind, Some(&default), Some(80411)).map(|lex| lex.server_version),
            Some(Some(80411))
        );
        assert_eq!(session_lex(ConnectionKind::Redis, Some(&ansi), None), None);
    }

    #[test]
    fn ansi_quotes_unhide_a_function_the_default_lexer_reads_as_a_string() {
        // To an ANSI_QUOTES server `"a\"` is an identifier, so `load_file(...)` is code;
        // read with the default MySQL rules the whole tail is one string.
        let sql = r#"SELECT "a\" , load_file('/etc/passwd') -- ""#;
        let kind = ConnectionKind::MySql;
        let default = session_lex(kind, Some(&dialect(true, false, false)), None).unwrap();
        let ansi = session_lex(kind, Some(&dialect(true, true, false)), None).unwrap();
        assert_eq!(blocked_function(sql, kind, &default), None);
        assert_eq!(
            blocked_function(sql, kind, &ansi).as_deref(),
            Some("load_file")
        );
    }
}
