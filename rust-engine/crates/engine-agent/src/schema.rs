//! Tool descriptions and JSON Schemas.
//!
//! The schemas are written by hand (no schema generator is in the dependency
//! tree) in the subset that strict tool use accepts: `type`, `properties`,
//! `required`, `additionalProperties: false`, `items`, `enum`, `description`.
//! No `$ref`, no recursion, no `minimum` / `maximum` / `pattern` (limits are
//! stated in the descriptions and enforced by the tool layer). Optional
//! request fields are simply not listed in `required`.
//!
//! [`validate_request`] checks a request against that subset; the tool layer
//! runs every request through it before parsing, and front ends may do the
//! same for input that skipped server-side validation. [`validate`] is the
//! strict form for outputs: a `null` is only accepted where the schema's
//! type allows one.

use crate::tools::ToolName;
use serde_json::{json, Map, Value};

/// One tool as a model sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
    pub output_schema: Value,
    /// A valid request (documentation and tests; not sent to the model).
    pub example: Value,
}

fn string(description: &str) -> Value {
    json!({"type": "string", "description": description})
}

fn integer(description: &str) -> Value {
    json!({"type": "integer", "description": description})
}

/// A JSON document whose keys are not known beforehand (a MongoDB filter, sort or stage). It has
/// no `properties`, so it is outside the strict tool use subset: a tool that takes one is never
/// sent as a strict tool.
fn document(description: &str) -> Value {
    json!({"type": "object", "description": description})
}

/// The `lock_timeout_secs` property of `execute_query` and `execute_batch`.
const LOCK_TIMEOUT_TEXT: &str = "Seconds (1 to 600, and below the call's statement timeout, 30 by default) to wait for a lock another session holds before the call fails with a lock-timeout error you can retry later. tablex applies it for this call only and puts the session back afterwards: PostgreSQL, MySQL and MariaDB only (other databases reject it). Use it to run an ALTER on a busy table; `SET lock_timeout` itself is refused. On PostgreSQL the statement runs in a transaction of its own (BEGIN, SET LOCAL, COMMIT) so nothing can leak; one that cannot run in a transaction block (CREATE INDEX CONCURRENTLY, VACUUM, CREATE DATABASE, ...) gets a plain session setting instead, which a pooler in transaction mode (PgBouncer, Supavisor) may not keep on one connection.";

/// The `timeout_secs` property of `execute_query`, `execute_batch` and `explain_query`.
const TIMEOUT_TEXT: &str = "Seconds (1 to 600) the statement may run before tablex cancels it; default: the connection's query timeout, else 30. When the user set a query timeout for the connection, a call may only ask for less. On Cassandra and ScyllaDB the connection's own `request_timeout` (30 s unless its address says otherwise) still ends a longer statement. On Kafka `request_timeout` (30 s unless the address says otherwise) bounds each request to a broker, not the whole command: a command of many requests may run longer, and one request that takes that long still ends it. A timeout the database server sets for itself still applies.";

fn boolean(description: &str) -> Value {
    json!({"type": "boolean", "description": description})
}

fn string_enum(values: &[&str], description: &str) -> Value {
    json!({"type": "string", "enum": values, "description": description})
}

fn array(items: Value, description: &str) -> Value {
    json!({"type": "array", "items": items, "description": description})
}

fn object(properties: Vec<(&str, Value)>, required: &[&str]) -> Value {
    let properties: Map<String, Value> = properties
        .into_iter()
        .map(|(name, schema)| (name.to_owned(), schema))
        .collect();
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

const CONNECTION_ID: &str = "Connection id from list_connections.";
const ACCESS_LEVELS: [&str; 4] = ["off", "schema_only", "read", "read_write"];
const APPROVAL_LEVELS: [&str; 4] = ["every", "schema_and_dangerous", "dangerous", "never"];
const ROUTINE_KINDS: [&str; 4] = ["function", "procedure", "trigger", "event"];
const DDL_KINDS: [&str; 12] = [
    "table",
    "view",
    "materialized_view",
    "function",
    "procedure",
    "trigger",
    "event",
    "sequence",
    "type",
    "package",
    "index",
    "collection",
];
const KINDS: [&str; 18] = [
    "postgresql",
    "mysql",
    "mariadb",
    "sqlite",
    "clickhouse",
    "mongodb",
    "redis",
    "duckdb",
    "mssql",
    "oracle",
    "db2",
    "firebird",
    "trino",
    "cassandra",
    "elasticsearch",
    "kafka",
    "nats",
    "dynamodb",
];

fn name_item() -> Value {
    object(
        vec![
            ("name", string("Object name.")),
            (
                "kind",
                string("database, schema, table, view, materialized_view, ..."),
            ),
            ("comment", string("The comment of a table or view, where the database has one (PostgreSQL, MySQL, MariaDB, ClickHouse, SQL Server, Oracle, Db2, Firebird).")),
        ],
        &["name", "kind"],
    )
}

/// The reference `list_routines` returns and `get_routine_source` takes back as `ref`.
fn routine_ref() -> Value {
    object(
        vec![
            ("database", string("Database name.")),
            ("schema", string("Schema name.")),
            ("kind", string_enum(&ROUTINE_KINDS, "Kind of object.")),
            ("name", string("Object name.")),
            ("arguments", string("Input argument types of a PostgreSQL function or procedure.")),
            ("table", string("The table of a trigger.")),
            ("identity", string("Opaque key the database uses to find the object again.")),
        ],
        &["kind", "name"],
    )
}

fn column_result() -> Value {
    object(
        vec![
            ("name", string("Column name.")),
            ("type", string("Column type as the database reports it.")),
            ("nullable", boolean("The column accepts NULL.")),
            ("primary_key", boolean("Part of the primary key.")),
            ("default", string("Default expression.")),
            ("comment", string("Column comment.")),
        ],
        &["name", "type", "nullable", "primary_key"],
    )
}

fn names(description: &str) -> Value {
    array(json!({"type": "string"}), description)
}

fn statement_output() -> Value {
    object(
        vec![
            (
                "columns",
                array(
                    object(
                        vec![
                            ("name", string("Column name.")),
                            ("type", string("Column type.")),
                        ],
                        &["name", "type"],
                    ),
                    "Result columns.",
                ),
            ),
            (
                "rows",
                array(
                    array(json!({"type": "string"}), "One row of cell texts (NULL for SQL NULL; on DynamoDB MISSING for an attribute the item does not have, which is not NULL)."),
                    "Result rows. Cells over the cell limit end with a [truncated, N bytes in total] marker.",
                ),
            ),
            ("row_count", integer("Rows returned.")),
            ("truncated", boolean("More rows exist than were returned.")),
            (
                "truncation",
                string_enum(&["row_limit", "byte_limit"], "Why the result was cut."),
            ),
            ("cells_truncated", integer("Cells that were cut.")),
            ("affected_rows", integer("Rows changed by a write; left out when the server does not say (a DynamoDB DELETE).")),
            ("row_limit", integer("The row limit that applied.")),
            (
                "read_only_enforced",
                boolean("The database ran the statement read-only, so a hidden write would have failed. False for writes, Redis and drivers without that support."),
            ),
            ("elapsed_ms", integer("Time the statement took.")),
            ("next_token", string("DynamoDB: send it as `next_token` with the same statement to read on.")),
            (
                "read",
                object(
                    vec![
                        ("operation", string_enum(&["query", "scan"], "How DynamoDB read.")),
                        ("index", string("The index read, if one was.")),
                        ("filtered", boolean("Items were dropped after they were read.")),
                        ("scanned", integer("Items DynamoDB read.")),
                        ("returned", integer("Items that matched.")),
                        ("stopped_early", boolean("The read stopped at its bound before the page was full.")),
                    ],
                    &["operation", "filtered", "scanned", "returned", "stopped_early"],
                ),
            ),
            ("notes", names("DynamoDB: what the rows alone do not tell (a scan, a read that stopped early, MISSING cells).")),
        ],
        &["columns", "rows", "row_count", "truncated", "cells_truncated", "row_limit", "read_only_enforced", "elapsed_ms"],
    )
}

fn documents_output() -> Value {
    object(
        vec![
            (
                "documents",
                array(
                    document("One document as relaxed Extended JSON. A document too large to show is replaced by {\"$truncated\": \"the start of its text\"}."),
                    "The documents, in the order the server returned them. Strings over the cell limit end with a [truncated, N bytes in total] marker.",
                ),
            ),
            ("document_count", integer("Documents returned.")),
            ("truncated", boolean("More documents exist than were returned.")),
            (
                "truncation",
                string_enum(&["row_limit", "byte_limit"], "Why the result was cut."),
            ),
            ("cells_truncated", integer("Strings that were cut, and documents too large to show.")),
            ("limit", integer("The document limit that applied.")),
            ("elapsed_ms", integer("Time the query took.")),
        ],
        &["documents", "document_count", "truncated", "cells_truncated", "limit", "elapsed_ms"],
    )
}

fn mongo_write_output() -> Value {
    object(
        vec![
            ("n", integer("Documents inserted, matched (update) or deleted.")),
            ("n_modified", integer("Documents an update changed.")),
            (
                "upserted",
                array(
                    document("One inserted document: {\"index\": 0, \"_id\": ...}."),
                    "Documents an update inserted (upsert).",
                ),
            ),
            (
                "write_errors",
                array(
                    document("One refused write: {\"index\": 0, \"code\": 11000, \"errmsg\": \"...\"}."),
                    "Writes the server refused; the rest of the command may have been applied.",
                ),
            ),
            ("elapsed_ms", integer("Time the command took.")),
        ],
        &["n", "elapsed_ms"],
    )
}

/// What the three connection tools answer.
fn connection_change_output() -> Value {
    object(
        vec![
            ("connection_id", string("The new connection's id, or the removed one's.")),
            ("agent_access", string_enum(&ACCESS_LEVELS, "What you may do on the new connection.")),
            ("password_saved", boolean("A password was saved for the new connection.")),
            ("app_notified", boolean("The running tablex was told to reload its connections (false when it is not running).")),
            ("warning", string("Something that went wrong after the change was made.")),
        ],
        &["connection_id", "app_notified"],
    )
}

const MONGO_JSON: &str = "JSON as MongoDB takes it; typed values use Extended JSON, e.g. \
    {\"$oid\": \"...\"}, {\"$date\": \"2024-01-31T00:00:00Z\"}, {\"$numberLong\": \"123\"}.";

/// Every tool, in a stable order, with the transaction tools, `execute_query`'s `transaction_id`,
/// the tools that show things in the app and the ones that manage the saved connections.
pub fn tool_specs() -> Vec<ToolSpec> {
    tool_specs_for(true, true, true, true, true)
}

/// The tools a layer offers: the transaction tools (and `execute_query`'s `transaction_id`)
/// only when `transactions` is true, `open_table` and `execute_and_show` only when `app` is, and
/// `add_connection`, `duplicate_connection` and `remove_connection` only when `admin` is, and
/// `open_session`'s `pinned` and the `session_id` of the statement tools only when `pinned` is, and
/// the tools about the database server itself (`list_processes`, `kill_process`) only when
/// `server` is.
pub fn tool_specs_for(transactions: bool, app: bool, admin: bool, pinned: bool, server: bool) -> Vec<ToolSpec> {
    ToolName::ALL
        .into_iter()
        .filter(|tool| transactions || !tool.is_transaction_tool())
        .filter(|tool| app || !tool.is_app_tool())
        .filter(|tool| admin || !tool.is_admin_tool())
        .filter(|tool| server || !tool.is_server_tool())
        .map(|tool| spec_for(tool, transactions))
        .map(|spec| if pinned { with_pinned(tool_of(&spec), spec) } else { spec })
        .collect()
}

fn tool_of(spec: &ToolSpec) -> ToolName {
    ToolName::parse(spec.name).expect("a spec is named like its tool")
}

/// The spec with every optional part (`transaction_id`, pinned sessions).
pub fn spec(tool: ToolName) -> ToolSpec {
    with_pinned(tool, spec_for(tool, true))
}

const SESSION_ID: &str = "Run on this pinned session (the `session_id` open_session returned with `pinned` true) instead of the connection's shared session: the `USE` and `SET`s of its earlier calls apply to this one, and nothing else shares its connection. Not with `transaction_id`. Everything it holds is gone when it is closed.";

const PINNED_STATEMENT_TEXT: &str = " A call may name a pinned session (`session_id`) to run on a connection of its own, where USE and a few harmless SETs (search_path, time zone, character set, lock timeouts, user variables) persist between calls; see open_session.";

/// A description with `extra` after it, made once per tool (the descriptions are static).
fn described(tool: ToolName, base: &'static str, extra: &str) -> &'static str {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static MADE: OnceLock<Mutex<HashMap<(&'static str, usize), &'static str>>> = OnceLock::new();
    let mut made = MADE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    made.entry((tool.as_str(), base.len() + extra.len()))
        .or_insert_with(|| Box::leak(format!("{base}{extra}").into_boxed_str()))
}

fn add_property(schema: &mut Value, name: &str, property: Value) {
    if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        properties.insert(name.to_owned(), property);
    }
}

/// The line the descriptions of the tools that change something end with: what an agent does when
/// it is refused. (`tablex-mcp` words its refusals to match; see its `approver`.)
macro_rules! refusal_text {
    () => {
        " A refusal says what to ask the user to change (a setting in tablex, or a client that supports \
        MCP elicitation): tell the user, and never go around tablex by connecting to the database yourself."
    };
}

/// Adds pinned sessions to a spec: `pinned` on `open_session`, `session_id` on `close_session` and
/// on the statement tools.
fn with_pinned(tool: ToolName, mut spec: ToolSpec) -> ToolSpec {
    match tool {
        ToolName::OpenSession => {
            add_property(
                &mut spec.input_schema,
                "pinned",
                boolean("Open a pinned session: a connection of its own that keeps `USE` and `SET`s between calls (default false). Needs access `read`."),
            );
            add_property(&mut spec.output_schema, "session_id", string("A pinned session: pass it as `session_id` to execute_query, execute_batch, explain_query and the Redis and MongoDB tools."));
            add_property(&mut spec.output_schema, "idle_timeout_secs", integer("A pinned session is closed after this many seconds without a call."));
            spec.description = described(
                tool,
                spec.description,
                " With `pinned` true it opens a PINNED SESSION instead: a connection of its own (never shared with the connection's other session, the app or another session), returned as `session_id`. Use one when a task needs state to last across calls: `USE database` (MySQL, MariaDB, ClickHouse), `SET search_path` (PostgreSQL), a time zone, a character set, a lock timeout, user variables (`SET @x = 1`). Run the statements with `session_id`; every other call still runs on the shared session, which keeps no state. Only those settings can be set (anything that changes the role, privileges, the read-only mode or the server is refused), the statements are judged exactly as without a session (a read runs read-only, a change is approved), and a connection limited to some databases keeps to them. At most 4 pinned sessions are open for you; one nobody called for ten minutes is closed, and so is one whose connection is edited or whose access drops below `read`. Close it with close_session when done: closing drops the connection and everything it held. A pinned session and a transaction are separate: a call uses one or the other.",
            );
        }
        ToolName::CloseSession => {
            add_property(
                &mut spec.input_schema,
                "session_id",
                string("Close this pinned session (from open_session with `pinned` true) and drop its connection, instead of the connection's shared session."),
            );
            if let Some(required) = spec.input_schema.get_mut("required").and_then(Value::as_array_mut) {
                required.clear();
            }
            spec.description = described(
                tool,
                spec.description,
                " Give `connection_id` for the connection's shared session or `session_id` for one pinned session (exactly one of them). Closing a pinned session drops its connection: every `USE` and `SET` it held is gone.",
            );
            add_property(&mut spec.output_schema, "session_id", string("The pinned session that was closed."));
            if let Some(required) = spec.output_schema.get_mut("required").and_then(Value::as_array_mut) {
                required.retain(|name| name != "connection_id");
            }
        }
        tool if tool.takes_session() => {
            add_property(&mut spec.input_schema, "session_id", string(SESSION_ID));
            spec.description = described(tool, spec.description, PINNED_STATEMENT_TEXT);
        }
        _ => {}
    }
    spec
}

/// The cell window of `execute_query` and `execute_batch`.
const CELL_OFFSET: &str = "Characters to skip at the start of every string cell (default 0, at most 1000000): read a long value in pieces, following the `next cell_char_offset` its marker names; narrow the query to the one row and column first.";
const CELL_LIMIT: &str = "Characters of every string cell to return (default 2048 when only the offset is given, at most 4000). Larger or smaller values are clamped.";

macro_rules! execute_query_text {
    () => {
        concat!("Run exactly one SQL statement. Needs access `read` or more; a statement that changes data \
        needs `read_write` and may be put to the user for approval when the connection allows it. \
        A refusal or a decline is final for this request: do not retry the statement or reword it to get \
        around it, tell the user instead. Multi-statement scripts are refused. At most 1000 rows (default \
        200) and a total size limit are returned; check `truncated`. Adding structure (CREATE TABLE, INDEX, \
        VIEW, SEQUENCE, SCHEMA, TYPE; ALTER TABLE ... ADD COLUMN, CONSTRAINT or INDEX; COMMENT ON) is an \
        ordinary change, approved like an INSERT. Dangerous statements (DROP, TRUNCATE, ALTER TABLE ... \
        DROP, ALTER or MODIFY COLUMN, RENAME, DELETE or UPDATE without WHERE, ...) are refused unless \
        `dangerous` is true, which puts them to the user with the danger shown; only do that when the \
        user asked for it. The MCP server does that on a connection that is not of a production type; on \
        a production one it refuses them and the user has to run the statement themselves in the tablex app.", refusal_text!())
    };
}

/// What `execute_query` also does on a MongoDB connection (appended to `execute_query_text!`).
macro_rules! execute_query_mongo_text {
    () => {
        " On a MongoDB connection the statement is ONE mongosh-style command instead of SQL, e.g. \
        db.orders.find({status: \"paid\"}).sort({created: -1}).limit(20), db.getCollection('orders').getIndexes(), \
        db.orders.aggregate([...]), show collections, db.getSiblingDB('other').orders.countDocuments({}). Reads \
        (find, findOne, count*, distinct, aggregate without $out or $merge, getIndexes, stats, explain, \
        show dbs/collections, db.version()) need `read`; each document comes back as one row of relaxed \
        Extended JSON. insert*, update*, replaceOne, delete*, bulkWrite, findOneAnd* and createIndex need \
        `read_write` and the user's approval. dropIndex(es), drop, renameCollection, updateMany or deleteMany \
        with an empty filter and aggregate with $out or $merge are dangerous (refused unless `dangerous` is true). \
        runCommand and createUser are never run: the user runs them in the tablex app. `database` is the \
        database to run in (db.getSiblingDB overrides it; `use` switches nothing); no other JavaScript runs."
    };
}

macro_rules! execute_query_dynamodb_text {
    () => {
        " On a DynamoDB connection the statement is one PartiQL SELECT, INSERT, UPDATE or DELETE (no LIMIT and no EXPLAIN; \
        double quotes around names), or SHOW TABLES, DESCRIBE <table> or DROP TABLE <table>. An INSERT is \
        INSERT INTO \"t\" VALUE {'pk': 'a'}; UPDATE and DELETE name the whole key. DELETE and DROP TABLE are \
        dangerous. A SELECT without = on the partition key of the table or of an index reads the whole table (a \
        Scan): the result's `read` and `notes` say so, and when a read stopped early. A result with more rows has \
        `next_token`: send it back with the same statement. An attribute an item does not have is MISSING, not NULL."
    };
}

macro_rules! execute_batch_text {
    () => {
        concat!("Run several SQL statements in order on one connection, in one call. Needs access `read` or \
        more; the script is split into statements and each is judged like execute_query: if one \
        changes data the connection needs `read_write` and the user is asked ONCE to approve all the \
        changes of the script together, before anything runs. A script with a statement that is not \
        allowed (a dangerous one, which a script never runs: DROP, TRUNCATE, ALTER ... DROP, DELETE or \
        UPDATE without WHERE ...; adding structure such as CREATE TABLE or ALTER TABLE ... ADD COLUMN is an \
        ordinary change; a blocked function; BEGIN, COMMIT, SET ...) is refused as a whole before anything runs, and so is one \
        the user cannot review. A refusal or a decline is final for this request: do not retry it or \
        reword it to get around it, tell the user instead. At most 50 statements. The result has one \
        entry per statement that ran (rows, affected rows or the error, with the limits of \
        execute_query and a total size limit for all rows); it stops at the first statement that \
        fails unless `continue_on_error` is true, and `skipped` counts the ones not run. Statements \
        that ran before a failure stay applied.", refusal_text!())
    };
}

fn spec_for(tool: ToolName, transactions: bool) -> ToolSpec {
    let connection = ("connection_id", string(CONNECTION_ID));
    let database = |text: &str| ("database", string(text));
    match tool {
        ToolName::ListConnections => ToolSpec {
            name: tool.as_str(),
            description: "List the saved connections with their type and the access you have on each. \
                A connection with access `off` is listed by name only and cannot be opened or used \
                until the user enables agent access for it.",
            input_schema: object(vec![], &[]),
            output_schema: object(
                vec![(
                    "connections",
                    array(
                        object(
                            vec![
                                ("id", string("Connection id.")),
                                ("name", string("Display name.")),
                                ("kind", string_enum(&KINDS, "Database engine.")),
                                ("connection_type", string("Connection type name, e.g. Development or Production.")),
                                ("read_only", boolean("The connection type refuses writes.")),
                                ("production", boolean("A production connection.")),
                                ("access", string_enum(&ACCESS_LEVELS, "What you may do now.")),
                                ("configured_access", string_enum(&ACCESS_LEVELS, "The connection's own setting.")),
                                ("group", names("The folders of the user's sidebar the connection is in, outermost first.")),
                                ("endpoint", string("Where the connection goes, as host:port/database (never a user, password or file path).")),
                                ("notes", string("The user's note on the connection.")),
                                ("allowed_databases", names("The only databases you may use on this connection: the user limited them; every database tool names one of them in `database`.")),
                                ("project", string("The Git project the connection belongs to (its name), for a connection that comes from a project folder.")),
                                ("unavailable", string("Why the connection is listed but cannot be used now (a project the user has not trusted yet, an environment variable of the project's file that is not set). Every other tool refuses it with this text; the user can fix it in tablex.")),
                                ("approval", string_enum(&APPROVAL_LEVELS, "Which changes the user is asked about on this connection (their Ask before agent changes level): every, schema_and_dangerous, dangerous, or never (nothing is asked).")),
                                ("production_databases", names("Databases the user marked as production on this connection: a change aimed at one is refused, at every level.")),
                                ("open", boolean("A session is open.")),
                            ],
                            &["id", "name", "access", "open"],
                        ),
                        "Saved connections.",
                    ),
                )],
                &["connections"],
            ),
            example: json!({}),
        },
        ToolName::OpenSession => ToolSpec {
            name: tool.as_str(),
            description: "Connect to a saved connection. Other tools need an open session. \
                Needs agent access `schema_only` or more.",
            input_schema: object(vec![connection.clone()], &["connection_id"]),
            output_schema: object(
                vec![
                    connection.clone(),
                    ("kind", string_enum(&KINDS, "Database engine.")),
                    ("access", string_enum(&ACCESS_LEVELS, "What you may do now.")),
                    ("language", string_enum(&["sql", "redis", "mongo", "other"], "Statement language: `sql` runs with execute_query, `redis` with execute_redis_command, `mongo` with execute_query (mongosh-style commands such as db.orders.find({}) or db.orders.getIndexes()) or with mongo_find, mongo_aggregate and mongo_count; `other` is browse only.")),
                    ("supports_schemas", boolean("Tables live in schemas inside databases.")),
                    ("already_open", boolean("The session was already open.")),
                    ("statement_timeout_secs", integer("Statements are cancelled after this many seconds.")),
                ],
                &["connection_id", "kind", "access", "language", "supports_schemas", "already_open", "statement_timeout_secs"],
            ),
            example: json!({"connection_id": "c1"}),
        },
        ToolName::CloseSession => ToolSpec {
            name: tool.as_str(),
            description: "Close the session of a connection.",
            input_schema: object(vec![connection.clone()], &["connection_id"]),
            output_schema: object(
                vec![connection.clone(), ("closed", boolean("A session was open and is now closed."))],
                &["connection_id", "closed"],
            ),
            example: json!({"connection_id": "c1"}),
        },
        ToolName::ListNamespaces => ToolSpec {
            name: tool.as_str(),
            description: "List databases (no `database` given) or the schemas of a database. \
                Engines without schemas return an empty list for a database.",
            input_schema: object(
                vec![
                    connection.clone(),
                    database("List the schemas of this database; omit to list databases."),
                    ("cursor", string("`next_cursor` of the previous page.")),
                    ("limit", integer("Items per page (default 100, at most 500).")),
                ],
                &["connection_id"],
            ),
            output_schema: object(
                vec![
                    ("namespaces", array(name_item(), "Databases or schemas.")),
                    ("next_cursor", string("Pass as `cursor` for the next page.")),
                ],
                &["namespaces"],
            ),
            example: json!({"connection_id": "c1", "limit": 50}),
        },
        ToolName::ListTables => ToolSpec {
            name: tool.as_str(),
            description: "List the tables and views of a namespace, sorted by name. `database` may be \
                omitted when the connection has a single database; `schema` is needed for engines with schemas.",
            input_schema: object(
                vec![
                    connection.clone(),
                    database("Database name."),
                    ("schema", string("Schema name.")),
                    ("filter", string("Case-insensitive substring of the table name.")),
                    ("cursor", string("`next_cursor` of the previous page.")),
                    ("limit", integer("Items per page (default 100, at most 500).")),
                ],
                &["connection_id"],
            ),
            output_schema: object(
                vec![
                    ("tables", array(name_item(), "Tables and views.")),
                    ("next_cursor", string("Pass as `cursor` for the next page.")),
                ],
                &["tables"],
            ),
            example: json!({"connection_id": "c1", "schema": "public", "database": "app"}),
        },
        ToolName::DescribeTable => ToolSpec {
            name: tool.as_str(),
            description: "Describe a table: columns with type, nullability and comment, primary key, \
                unique columns, indexes, foreign keys and (when the database provides it) the DDL. \
                On a MongoDB connection `table` is the collection (with `database`): it returns its indexes \
                (and the createIndex calls that rebuild them in `ddl`); a collection has no columns. DynamoDB \
                declares the key attributes of a table and its indexes only: with access `read` the others are \
                sampled from up to 100 items and commented `sampled`, below it they are not listed.",
            input_schema: object(
                vec![
                    connection.clone(),
                    ("table", string("Table or view name.")),
                    database("Database name."),
                    ("schema", string("Schema name.")),
                ],
                &["connection_id", "table"],
            ),
            output_schema: object(
                vec![
                    ("name", string("Table name.")),
                    database("Database name."),
                    ("schema", string("Schema name.")),
                    ("columns", array(column_result(), "Columns in table order.")),
                    ("primary_key", names("Primary key columns in key order.")),
                    ("unique_columns", names("Columns that are unique on their own.")),
                    (
                        "indexes",
                        array(
                            object(
                                vec![
                                    ("name", string("Index name.")),
                                    ("columns", names("Indexed columns.")),
                                    ("unique", boolean("A unique index.")),
                                ],
                                &["name", "columns", "unique"],
                            ),
                            "Indexes.",
                        ),
                    ),
                    (
                        "foreign_keys",
                        array(
                            object(
                                vec![
                                    ("name", string("Constraint name.")),
                                    ("columns", names("Referencing columns.")),
                                    ("referenced_table", string("Referenced table.")),
                                    ("referenced_columns", names("Referenced columns.")),
                                    ("on_delete", string("ON DELETE action.")),
                                    ("on_update", string("ON UPDATE action.")),
                                ],
                                &["name", "columns", "referenced_table", "referenced_columns"],
                            ),
                            "Foreign keys.",
                        ),
                    ),
                    ("ddl", string("CREATE statement, cut to a size limit.")),
                    ("ddl_truncated", boolean("The DDL was cut.")),
                ],
                &["name", "columns", "primary_key", "unique_columns", "indexes", "foreign_keys"],
            ),
            example: json!({"connection_id": "c1", "table": "orders"}),
        },
        ToolName::GetSchemaContext => ToolSpec {
            name: tool.as_str(),
            description: "A compact digest of every table of a namespace (columns, keys, foreign keys, \
                comments) sized to `budget`. Stable between calls for the same schema. Over budget it drops \
                comments, then non-key columns of the widest tables, then tables, and says what it omitted. \
                `tables` picks the tables to describe and `max_tables` (1 to 20) caps how many. On a MongoDB \
                connection it needs access `read`: a collection has no declared schema, so its fields and \
                types are read from a sample of 20 documents of each (at most 20 collections). On DynamoDB only \
                key attributes are listed, except for the first 10 tables named in `tables` with access `read`, \
                whose other attributes are sampled from their items.",
            input_schema: object(
                vec![
                    connection.clone(),
                    database("Database name."),
                    ("schema", string("Schema name.")),
                    ("budget", integer("Size limit in tokens (estimated; default 4000).")),
                    ("tables", names("Describe only these tables or collections, by exact name (at most 50).")),
                    ("max_tables", integer("Describe at most this many tables, from 1 to 20 (clamped).")),
                ],
                &["connection_id"],
            ),
            output_schema: object(
                vec![
                    ("text", string("The digest.")),
                    ("estimated_tokens", integer("Estimated size of the digest.")),
                    ("budget", integer("The budget that applied.")),
                    ("tables_total", integer("Tables in the namespace.")),
                    ("tables_included", integer("Tables in the digest.")),
                    ("columns_omitted", integer("Non-key columns dropped.")),
                    ("comments_dropped", boolean("Column comments were dropped.")),
                    ("omitted_tables", names("Tables not in the digest.")),
                    ("within_budget", boolean("The digest fits the budget.")),
                ],
                &[
                    "text", "estimated_tokens", "budget", "tables_total", "tables_included",
                    "columns_omitted", "comments_dropped", "omitted_tables", "within_budget",
                ],
            ),
            example: json!({"connection_id": "c1", "budget": 2000}),
        },
        ToolName::SearchSchema => ToolSpec {
            name: tool.as_str(),
            description: "Find tables and columns by keyword when you do not know the schema: a \
                case-insensitive substring of table names, table comments, column names and column \
                comments (no character is a wildcard). `database` may be omitted when the connection \
                has a single database; without `schema` every schema of the database is searched. When \
                `complete` is false, `notes` says what was not searched or not shown. MongoDB: \
                collection names, and with access `read` the field names of a sample of documents. \
                DynamoDB: table names and key attributes of tables and indexes; no item is read. \
                Kafka and NATS: the names of topics, streams and buckets. Redis has no schema: use \
                SCAN with MATCH through execute_redis_command.",
            input_schema: object(
                vec![
                    connection.clone(),
                    ("keyword", string("Text to look for, at most 128 characters.")),
                    database("Database name."),
                    ("schema", string("Search this schema only.")),
                    ("tables", array(string("Table name."), "Search these tables only, by exact name (at most 50).")),
                    ("limit", integer("Matches to return (default 30, at most 100).")),
                ],
                &["connection_id", "keyword"],
            ),
            output_schema: object(
                vec![
                    (
                        "matches",
                        array(
                            object(
                                vec![
                                    ("schema", string("Schema of the table (NATS: streams, kv or objects).")),
                                    ("table", string("Table, view or collection.")),
                                    ("column", string("Present when the match is a column.")),
                                    ("type", string("Data type of the column.")),
                                    ("comment", string("Comment of the column, or of the table.")),
                                    ("matched", array(string_enum(&["name", "comment"], "Where."), "Where the keyword was found.")),
                                ],
                                &["table", "matched"],
                            ),
                            "Table names first, then column names, then comments.",
                        ),
                    ),
                    ("total_matches", integer("Matches found, those shown included.")),
                    ("tables_searched", integer("Tables whose names, columns and comments were searched.")),
                    ("complete", boolean("Everything was searched and every match is shown.")),
                    ("notes", names("What was not searched or not shown.")),
                ],
                &["matches", "total_matches", "tables_searched", "complete"],
            ),
            example: json!({"connection_id": "c1", "keyword": "email", "limit": 30}),
        },
        ToolName::ExecuteQuery => {
            let mut properties = vec![
                connection.clone(),
                ("statement", string("One SQL statement, or one MongoDB shell command on a MongoDB connection.")),
                database("Database to run in."),
                ("row_limit", integer("Rows to return (default 200, at most 1000).")),
                ("next_token", string("DynamoDB only: the `next_token` of the result before, with the same statement, reads on.")),
                ("dangerous", boolean("Ask the user to approve a dangerous statement.")),
                ("lock_timeout_secs", integer(LOCK_TIMEOUT_TEXT)),
                ("timeout_secs", integer(TIMEOUT_TEXT)),
                ("cell_char_offset", integer(CELL_OFFSET)),
                ("cell_char_limit", integer(CELL_LIMIT)),
            ];
            if transactions {
                properties.push((
                    "transaction_id",
                    string("Run in this open transaction (from begin_transaction) instead of committing by itself; omit `database` then."),
                ));
            }
            ToolSpec {
                name: tool.as_str(),
                description: if transactions {
                    concat!(
                        execute_query_text!(),
                        execute_query_mongo_text!(),
                        execute_query_dynamodb_text!(),
                        " With `transaction_id` the statement runs inside that transaction: a change is \
                        approved one statement at a time and is NOT committed until commit_transaction."
                    )
                } else {
                    concat!(execute_query_text!(), execute_query_mongo_text!(), execute_query_dynamodb_text!())
                },
                input_schema: object(properties, &["connection_id", "statement"]),
                output_schema: statement_output(),
                example: json!({"connection_id": "c1", "statement": "SELECT id, name FROM users ORDER BY id", "row_limit": 50}),
            }
        }
        ToolName::ExecuteBatch => {
            let mut properties = vec![
                connection.clone(),
                ("script", string("The statements, separated by `;`.")),
                database("Database to run in."),
                ("row_limit", integer("Rows to return per statement (default 200, at most 1000).")),
                ("continue_on_error", boolean("Go on with the next statement after one fails (default: stop at the first failure).")),
                ("lock_timeout_secs", integer(LOCK_TIMEOUT_TEXT)),
                ("timeout_secs", integer(TIMEOUT_TEXT)),
                ("cell_char_offset", integer(CELL_OFFSET)),
                ("cell_char_limit", integer(CELL_LIMIT)),
            ];
            if transactions {
                properties.push((
                    "use_transaction",
                    boolean("Run the whole script in a transaction of its own: committed when every statement succeeds, rolled back when one fails. Not with `continue_on_error` or `transaction_id`."),
                ));
                properties.push((
                    "transaction_id",
                    string("Run the script inside this open transaction (from begin_transaction) instead of committing by itself; omit `database` then. Not with `use_transaction` or `continue_on_error`."),
                ));
            }
            ToolSpec {
                name: tool.as_str(),
                description: if transactions {
                    concat!(
                        execute_batch_text!(),
                        " With `use_transaction` the script is one transaction on a PostgreSQL, MySQL, MariaDB, SQLite, DuckDB, SQL Server, Oracle, Db2 or Firebird \
                        connection: it is committed when every statement succeeded, and when one fails \
                        everything is rolled back (`transaction` is `rolled_back`, and the failed \
                        statement is named); the user approves the changes once, with the script. With \
                        `transaction_id` it runs inside that open transaction and is not committed until \
                        commit_transaction."
                    )
                } else {
                    execute_batch_text!()
                },
                input_schema: object(properties, &["connection_id", "script"]),
                output_schema: object(
                    vec![
                        ("statement_count", integer("Statements in the script.")),
                        (
                            "statements",
                            array(
                                object(
                                    vec![
                                        ("index", integer("Position in the script, from 1.")),
                                        ("statement", string("The start of the statement.")),
                                        ("ok", boolean("The statement ran without an error.")),
                                        ("result", statement_output()),
                                        (
                                            "error",
                                            object(
                                                vec![
                                                    ("code", string("Error code.")),
                                                    ("message", string("What went wrong.")),
                                                ],
                                                &["code", "message"],
                                            ),
                                        ),
                                    ],
                                    &["index", "statement", "ok"],
                                ),
                                "One entry for each statement that ran, in order; the last is the one that failed, when one did.",
                            ),
                        ),
                        ("skipped", integer("Statements that were not run because an earlier one failed.")),
                        ("ok", boolean("Every statement ran and none failed.")),
                        (
                            "transaction",
                            string_enum(&["committed", "rolled_back"], "How the transaction of `use_transaction` ended."),
                        ),
                        ("changes", integer("Write statements that took effect (none when the transaction was rolled back).")),
                        ("affected_rows", integer("Rows changed by those statements; present when `changes` is above zero and every count is known (DynamoDB does not say how many items a DELETE removed).")),
                        ("elapsed_ms", integer("Time the script took.")),
                    ],
                    &["statement_count", "statements", "skipped", "ok", "changes", "elapsed_ms"],
                ),
                example: json!({"connection_id": "c1", "script": "INSERT INTO items (name) VALUES ('a'); UPDATE orders SET status = 'paid' WHERE id = 1", "continue_on_error": false}),
            }
        }
        ToolName::ExplainQuery => ToolSpec {
            name: tool.as_str(),
            description: "Show the execution plan of one SQL statement (EXPLAIN, never ANALYZE; the statement \
                is not executed). Needs access `read` or more. Pass the statement without EXPLAIN. On Oracle the server \
                writes the plan into PLAN_TABLE, so there it needs access `read_write` and the user's approval; \
                SQL Server, Db2, Firebird, Elasticsearch, Kafka and DynamoDB have no plan statement an agent may run (the call is refused).",
            input_schema: object(
                vec![
                    connection.clone(),
                    ("statement", string("The statement to explain, without EXPLAIN.")),
                    database("Database to run in."),
                    ("timeout_secs", integer(TIMEOUT_TEXT)),
                ],
                &["connection_id", "statement"],
            ),
            output_schema: statement_output(),
            example: json!({"connection_id": "c1", "statement": "SELECT * FROM orders WHERE user_id = 1"}),
        },
        ToolName::MongoInsert => ToolSpec {
            name: tool.as_str(),
            description: concat!("Insert documents into a collection of a MongoDB connection. Needs access \
                `read_write` and the user's permission to change data through this front end; the user is \
                asked to approve the exact command before anything is sent. A refusal or a decline is \
                final for this request: do not retry it or reword it to get around it, tell the user \
                instead. At least 1 and at most 1000 documents, inserted in order (the first failure stops \
                the rest). `documents` are JSON documents as in mongo_find; typed values use Extended \
                JSON. Not available inside a transaction. The result has the number inserted (`n`) and \
                any `write_errors`.", refusal_text!()),
            input_schema: object(
                vec![
                    connection,
                    database("Database name."),
                    ("collection", string("Collection name.")),
                    ("documents", array(document(MONGO_JSON), "The documents to insert (1 to 1000).")),
                ],
                &["connection_id", "database", "collection", "documents"],
            ),
            output_schema: mongo_write_output(),
            example: json!({"connection_id": "c3", "database": "shop", "collection": "items", "documents": [{"sku": "a-1", "stock": 4}]}),
        },
        ToolName::MongoUpdate => ToolSpec {
            name: tool.as_str(),
            description: concat!("Update documents of a collection of a MongoDB connection. Needs access \
                `read_write` and the user's permission to change data through this front end; the user is \
                asked to approve the exact command before anything is sent. A refusal or a decline is \
                final for this request: do not retry it or reword it to get around it, tell the user \
                instead. `filter` selects the documents (required; one that matches every document or cannot be checked (empty, `_id: {$exists: true}`, `$where`, `$expr`, a complementary `$or`) is refused unless \
                `allow_all` is true, and the MCP server refuses it then on a production connection). Give `update` (update operators such as $set) or `pipeline` \
                (an update pipeline), not both. Only the first match is updated unless `many` is true; \
                `upsert` inserts a document when nothing matches. Not available inside a transaction. The \
                result has `n` (matched), `n_modified`, `upserted` and any `write_errors`.", refusal_text!()),
            input_schema: object(
                vec![
                    connection,
                    database("Database name."),
                    ("collection", string("Collection name.")),
                    ("filter", document(MONGO_JSON)),
                    ("update", document("Update operators, e.g. {\"$set\": {\"status\": \"paid\"}}.")),
                    ("pipeline", array(document("One stage, e.g. {\"$set\": {\"total\": {\"$sum\": \"$lines\"}}}."), "An update pipeline, instead of `update`.")),
                    ("many", boolean("Update every matching document, not only the first (default false).")),
                    ("upsert", boolean("Insert a document when nothing matches (default false).")),
                    ("allow_all", boolean("Allow a `filter` that matches every document or cannot be checked (empty, `$where`, `$expr`, `_id: {$exists: true}`, a complementary `$or`).")),
                ],
                &["connection_id", "database", "collection", "filter"],
            ),
            output_schema: mongo_write_output(),
            example: json!({"connection_id": "c3", "database": "shop", "collection": "orders", "filter": {"status": "open"}, "update": {"$set": {"status": "paid"}}, "many": true, "upsert": false}),
        },
        ToolName::MongoDelete => ToolSpec {
            name: tool.as_str(),
            description: concat!("Delete documents from a collection of a MongoDB connection. Needs access \
                `read_write` and the user's permission to change data through this front end; the user is \
                asked to approve the exact command before anything is sent. A refusal or a decline is \
                final for this request: do not retry it or reword it to get around it, tell the user \
                instead. `filter` selects the documents (required; one that matches every document or cannot be checked (empty, `_id: {$exists: true}`, `$where`, `$expr`, a complementary `$or`) is refused unless \
                `allow_all` is true, and the MCP server refuses it then on a production connection). Only the first match is deleted unless `many` is true. Not \
                available inside a transaction. The result has the number deleted (`n`) and any \
                `write_errors`.", refusal_text!()),
            input_schema: object(
                vec![
                    connection,
                    database("Database name."),
                    ("collection", string("Collection name.")),
                    ("filter", document(MONGO_JSON)),
                    ("many", boolean("Delete every matching document, not only the first (default false).")),
                    ("allow_all", boolean("Allow a `filter` that matches every document or cannot be checked (empty, `$where`, `$expr`, `_id: {$exists: true}`, a complementary `$or`).")),
                ],
                &["connection_id", "database", "collection", "filter"],
            ),
            output_schema: mongo_write_output(),
            example: json!({"connection_id": "c3", "database": "shop", "collection": "orders", "filter": {"status": "cancelled"}, "many": true}),
        },
        ToolName::NatsRead => ToolSpec {
            name: tool.as_str(),
            description: "Read a NATS server (core NATS, JetStream, Key-Value buckets and Object stores). Read-only: browsing reads \
                through an ephemeral consumer that is deleted again, so nothing is left on the server. Needs access `read` or more. \
                `kind` is `info` (the server, its version, JetStream usage and limits), `streams`, `buckets` or `stores` (one row each), \
                `stream_info` (the configuration, state and cluster of the stream `name`), `consumers` (of the stream `name`), `messages` \
                (of the stream `name`: `start` is `last` (default, the newest, oldest first), `first`, `seq` (with `seq`) or `time` (with \
                `time`, RFC 3339 or unix milliseconds); `subject` filters, wildcards allowed; `before_seq` pages back from the newest), \
                `keys` (the live keys of the bucket `name` with their values; `subject` is a key pattern such as `app.*`; \
                `include_deleted` adds deleted and purged ones; `after_seq`, the last row's `revision`, asks for the next page), `key` (one key of the bucket with its value, revision and operation), \
                `key_history` (every revision of a key) and `objects` (the objects of the store `name`: size, modified, digest). \
                Payloads come as text: JSON stays JSON (`format` says json, text or base64). At most 1000 rows (default 200) and a total \
                size limit are returned; check `truncated`.",
            input_schema: object(
                vec![
                    connection,
                    ("kind", string_enum(&["info", "streams", "buckets", "stores", "stream_info", "consumers", "messages", "keys", "key", "key_history", "objects"], "What to read.")),
                    ("name", string("The stream, bucket or object store.")),
                    ("subject", string("`messages`: a subject filter (`orders.*`, `orders.>`). `keys`: a key pattern.")),
                    ("key", string("`key` and `key_history`: the key.")),
                    ("start", string_enum(&["last", "first", "seq", "time"], "`messages`: where to start (default `last`).")),
                    ("seq", integer("`messages` with `start` seq: the stream sequence to start at.")),
                    ("time", string("`messages` with `start` time: RFC 3339 (2024-05-01T12:00:00Z) or unix milliseconds, as text.")),
                    ("before_seq", integer("`messages` with `start` last: only the messages before this sequence (the page before the newest one).")),
                    ("include_deleted", boolean("`keys`: also list the keys whose last operation is a delete or a purge.")),
                    ("after_seq", integer("`keys`: only the keys after this revision; the `revision` of the last row asks for the next page when `truncated`.")),
                    ("limit", integer("Rows to return (default 200, at most 1000).")),
                ],
                &["connection_id", "kind"],
            ),
            output_schema: statement_output(),
            example: json!({"connection_id": "c5", "kind": "messages", "name": "orders", "subject": "orders.paid", "limit": 20}),
        },
        ToolName::NatsWrite => ToolSpec {
            name: tool.as_str(),
            description: concat!("Change a NATS server. Needs access `read_write` and the user's permission to change data through this \
                front end; whether the user is asked first depends on their approval level (list_connections: `approval`; by default only \
                dangerous changes are asked about), and the question shows the exact change. A field the kind does not use is refused. A refusal or a decline is final for this \
                request: do not retry it or reword it to get around it, tell the user instead. `kind` is `publish` (`subject`, `data`, \
                `headers`; never to the server\'s own `$JS.`, `$KV.`, `$O.` or `$SYS.` subjects, which the other kinds change with their own approval (a JetStream API imported under a custom prefix is not detected: do not publish to one), and never with a `Nats-Rollup` header (use `stream_purge`); `jetstream` true waits for a stream to store it), `kv_put` (`name` bucket, `key`, `data`; it overwrites the key\'s current value, the earlier one stays in the history up to the bucket\'s limit), `kv_create_bucket`, \
                `object_create_store`, `stream_create` and `consumer_create` (`config` is the server's own JSON, e.g. {\"subjects\": \
                [\"orders.>\"], \"storage\": \"file\"}; a bucket takes `history`, `max_age_secs`, `max_bytes`, `storage`, `replicas`), and the \
                changes that delete or overwrite data, which need `dangerous` true and are put to the user as dangerous: `kv_delete`, \
                `kv_purge` (with the key's history), `stream_purge` (all of the stream, or the messages of `subject`; `seq` removes only \
                those below it, `keep` leaves the newest so many), \
                `stream_delete_message` (`seq`), `stream_update` (`config`), `stream_delete`, `consumer_delete` (`item` is the consumer), \
                `kv_delete_bucket`, `object_delete` (`item` is the object) and `object_delete_store`. File uploads and downloads of an \
                object store are not offered. A `stream_create` whose `config` has `mirror`, `sources` or `republish`, and a `consumer_create` with `deliver_subject`, need \
                `dangerous` too. `kv_put` needs `data` (empty text writes an empty value). \
                The result has the rows affected (messages purged, 1, or 0 for a `jetstream` publish the stream already had).", refusal_text!()),
            input_schema: object(
                vec![
                    connection,
                    ("kind", string_enum(&["publish", "kv_put", "kv_delete", "kv_purge", "stream_create", "stream_update", "stream_delete", "stream_purge", "stream_delete_message", "consumer_create", "consumer_delete", "kv_create_bucket", "kv_delete_bucket", "object_delete", "object_create_store", "object_delete_store"], "What to change.")),
                    ("name", string("The stream, bucket or object store.")),
                    ("subject", string("`publish`: the subject to send to (no wildcards). `stream_purge`: only the messages of this subject.")),
                    ("key", string("The key of a bucket.")),
                    ("data", string("The message body or the value, as text.")),
                    ("headers", document("`publish`: message headers, {\"Name\": \"value\"}.")),
                    ("seq", integer("`stream_delete_message`: the stream sequence of the message. `stream_purge`: remove only what is below it.")),
                    ("keep", integer("`stream_purge`: leave the newest so many messages (not with `seq`).")),
                    ("revision", integer("`kv_put`: write only if the key still has this revision (from `key` or `keys`).")),
                    ("item", string("`consumer_delete`: the consumer. `object_delete`: the object.")),
                    ("config", document("A stream or consumer configuration (the server's JSON), or the options of a bucket or a store.")),
                    ("jetstream", boolean("`publish`: wait for a stream to store the message.")),
                    ("dangerous", boolean("Allow a change that deletes or overwrites data; the user is asked to approve it as a dangerous change.")),
                ],
                &["connection_id", "kind"],
            ),
            output_schema: object(
                vec![
                    ("affected", integer("What the change did: messages purged, or 1.")),
                    ("elapsed_ms", integer("Time the change took.")),
                ],
                &["affected", "elapsed_ms"],
            ),
            example: json!({"connection_id": "c5", "kind": "kv_put", "name": "cfg", "key": "app.theme", "data": "dark"}),
        },
        ToolName::ListRoutines => ToolSpec {
            name: tool.as_str(),
            description: "List the functions, procedures, triggers or events of a namespace, sorted by name. \
                `database` may be omitted when the connection has a single database; `schema` is needed for \
                engines with schemas. Each item has a `ref` to pass to get_routine_source. A database without \
                objects of that kind returns an empty list. SQL databases only.",
            input_schema: object(
                vec![
                    connection.clone(),
                    ("kind", string_enum(&ROUTINE_KINDS, "Which objects to list.")),
                    database("Database name."),
                    ("schema", string("Schema name.")),
                    ("filter", string("Case-insensitive substring of the name.")),
                    ("cursor", string("`next_cursor` of the previous page.")),
                    ("limit", integer("Items per page (default 100, at most 500).")),
                ],
                &["connection_id", "kind"],
            ),
            output_schema: object(
                vec![
                    (
                        "routines",
                        array(
                            object(
                                vec![
                                    ("name", string("Object name.")),
                                    ("kind", string_enum(&ROUTINE_KINDS, "Kind of object.")),
                                    ("arguments", string("Input argument types (PostgreSQL overloads).")),
                                    ("table", string("The table of a trigger.")),
                                    ("ref", routine_ref()),
                                ],
                                &["name", "kind", "ref"],
                            ),
                            "Functions, procedures, triggers or events.",
                        ),
                    ),
                    ("next_cursor", string("Pass as `cursor` for the next page.")),
                ],
                &["routines"],
            ),
            example: json!({"connection_id": "c1", "kind": "function", "schema": "public", "database": "app"}),
        },
        ToolName::GetRoutineSource => ToolSpec {
            name: tool.as_str(),
            description: "The CREATE statement or source text of one function, procedure, trigger or event. Pass \
                the `ref` from list_routines, or `kind` and `name` (with `database` and `schema` as for \
                list_tables, `arguments` for a PostgreSQL overload, `table` for a trigger). The source is cut to a \
                size limit. SQL databases only.",
            input_schema: object(
                vec![
                    connection.clone(),
                    ("ref", routine_ref()),
                    ("kind", string_enum(&ROUTINE_KINDS, "Kind of object, when no `ref` is given.")),
                    ("name", string("Object name, when no `ref` is given.")),
                    database("Database name."),
                    ("schema", string("Schema name.")),
                    ("arguments", string("Input argument types of a PostgreSQL overload, e.g. `integer, text`.")),
                    ("table", string("The table of a trigger.")),
                ],
                &["connection_id"],
            ),
            output_schema: object(
                vec![
                    ("kind", string_enum(&ROUTINE_KINDS, "Kind of object.")),
                    ("name", string("Object name.")),
                    ("source", string("The CREATE statement or source text.")),
                    ("truncated", boolean("The source was cut.")),
                ],
                &["kind", "name", "source", "truncated"],
            ),
            example: json!({"connection_id": "c1", "kind": "trigger", "name": "audit_orders", "table": "orders", "schema": "public", "database": "app"}),
        },
        ToolName::BeginTransaction => ToolSpec {
            name: tool.as_str(),
            description: concat!("Begin a transaction on a PostgreSQL, MySQL, MariaDB, SQLite, DuckDB, SQL Server, Oracle, Db2 or Firebird connection, on a session of its own. \
                Needs access `read_write` and the user's permission to change data through this front end. \
                Run statements in it with execute_query and `transaction_id`; nothing a write does is \
                committed until commit_transaction, and the user is asked to approve the commit with the list \
                of changes. One open transaction per connection, a few in all. A transaction is rolled back \
                after 5 minutes without a call on it, and when its connection's session is closed. \
                Always end it with commit_transaction or rollback_transaction.", refusal_text!()),
            input_schema: object(vec![connection.clone()], &["connection_id"]),
            output_schema: object(
                vec![
                    ("transaction_id", string("Pass to execute_query, commit_transaction and rollback_transaction.")),
                    connection.clone(),
                    ("idle_timeout_secs", integer("The transaction is rolled back after this many seconds without a call on it.")),
                ],
                &["transaction_id", "connection_id", "idle_timeout_secs"],
            ),
            example: json!({"connection_id": "c1"}),
        },
        ToolName::CommitTransaction => ToolSpec {
            name: tool.as_str(),
            description: concat!("Commit an open transaction and close its session. When statements changed data the \
                user is asked to approve the commit with the list of those statements; a decline is final: \
                the transaction stays open, nothing is committed, roll it back. A transaction with no changes \
                is committed without asking. A PostgreSQL transaction that hit an error cannot be committed: \
                roll it back.", refusal_text!()),
            input_schema: object(vec![("transaction_id", string("From begin_transaction."))], &["transaction_id"]),
            output_schema: object(
                vec![
                    ("transaction_id", string("The transaction.")),
                    ("committed", boolean("The transaction was committed.")),
                    ("changes", integer("Write statements that were sent in the transaction.")),
                ],
                &["transaction_id", "committed", "changes"],
            ),
            example: json!({"transaction_id": "tx-1"}),
        },
        ToolName::RollbackTransaction => ToolSpec {
            name: tool.as_str(),
            description: "Roll back an open transaction (undoing everything it changed) and close its session. \
                No approval needed. A transaction that is already gone (rolled back after the idle timeout) \
                answers `rolled_back` false.",
            input_schema: object(vec![("transaction_id", string("From begin_transaction."))], &["transaction_id"]),
            output_schema: object(
                vec![
                    ("transaction_id", string("The transaction.")),
                    ("rolled_back", boolean("The transaction was open and is rolled back.")),
                    ("changes", integer("Write statements that were sent in the transaction, all undone.")),
                ],
                &["transaction_id", "rolled_back", "changes"],
            ),
            example: json!({"transaction_id": "tx-1"}),
        },
        ToolName::OpenTable => ToolSpec {
            name: tool.as_str(),
            description: "Show a table, view or MongoDB collection to the user: tablex reveals it in its \
                sidebar and opens it in a data tab, as a double click does. Nothing is read for you and \
                no data is returned: use it when the user should look at the data. Needs access \
                `schema_only` or more, and tablex has to be running; the connection is opened by tablex \
                if needed. The answer means tablex took the request up, not that the table has \
                loaded.",
            input_schema: object(
                vec![
                    connection.clone(),
                    database("Database name (for MongoDB, the database of the collection)."),
                    ("schema", string("Schema name; leave out for a database without schemas (MySQL, MariaDB, SQLite, MongoDB).")),
                    ("object", string("Table, view or collection name.")),
                ],
                &["connection_id", "database", "object"],
            ),
            output_schema: object(
                vec![
                    connection.clone(),
                    ("object", string("The table, view or collection.")),
                    ("requested", boolean("tablex took the request up; the table may still be loading.")),
                ],
                &["connection_id", "object", "requested"],
            ),
            example: json!({"connection_id": "c1", "database": "shop", "schema": "public", "object": "orders"}),
        },
        ToolName::ExecuteAndShow => ToolSpec {
            name: tool.as_str(),
            description: "Put a query in a new editor tab of tablex, where the user sees it, and run it \
                there so the user sees the result. Needs access `read` or more, and tablex has to be \
                running. A query that is run (`run` true, the default) must be a single read; it runs \
                under tablex's own rules, which may ask the user to confirm first or refuse (production \
                or read-only connections), and the user answers in tablex. A query that changes data, a \
                script with several statements or a MongoDB script is not run from here: call with \
                `run` false to only put it in the editor for the user to run, or use execute_query (a \
                dangerous change is put to the user for approval). A MongoDB query that is exactly one \
                `db.<collection>.aggregate([...])` (comments allowed) opens in tablex's aggregation \
                builder, with the pipeline loaded, instead of a script tab; it is run only when it \
                does not write (`$out` and `$merge` are never run from here). On a DuckDB connection the query is never run \
                from here (DuckDB SQL can reach files): it is only put in the editor, and the answer \
                says the user has to run it. No rows are returned: use execute_query when \
                you need the data yourself. The answer means tablex took the request up, not that the \
                query has finished.",
            input_schema: object(
                vec![
                    connection.clone(),
                    ("query", string("The query text for the editor (SQL, a Redis command or a MongoDB script).")),
                    database("Database to open the tab on; leave out for the connection's own database."),
                    ("run", boolean("Run it now (default true); false only puts it in the editor.")),
                ],
                &["connection_id", "query"],
            ),
            output_schema: object(
                vec![
                    connection.clone(),
                    ("shown", boolean("tablex opened the tab with the query in it.")),
                    ("run", boolean("tablex was asked to run it (it may ask the user first).")),
                    ("note", string("Present when the query was put in the editor but not run (DuckDB): the user has to run it.")),
                ],
                &["connection_id", "shown", "run"],
            ),
            example: json!({"connection_id": "c1", "query": "SELECT * FROM orders ORDER BY id DESC LIMIT 20", "database": "shop", "run": true}),
        },
        ToolName::AddConnection => ToolSpec {
            name: tool.as_str(),
            description: concat!("Add a saved connection to tablex. The user is asked to approve every call \
                and sees the name, kind, address and connection type (never the password); a refusal \
                or a decline is final: do not retry it, tell the user. Give either `uri` or the \
                fields (`host`, `port`, `database`, `user`; SQLite and DuckDB: `path`, an absolute file path). \
                The `uri` must not hold a password and only takes routing and TLS options (e.g. \
                sslmode, authSource); give the password as `password`, which is saved in the \
                credential store (without it the connection has none saved and tablex asks for it \
                when connecting). SSH tunnels, proxies and certificate files cannot be set up here. \
                DynamoDB takes a `uri` only, dynamodb://ACCESS_KEY_ID@region, with the secret access key as \
                `password`; an AWS profile, another endpoint and temporary keys are set up in the app. \
                `connection_type` is the id or name of one of the user's connection types (default \
                development). The new connection has no access setting of its own: what you may do on \
                it is what the user's settings give its type (see `agent_access` in the answer, often \
                `off`). The name must not be in use (case-insensitive). tablex does not need to be \
                running; a running one reloads its connections. The driver for the kind need not be \
                installed yet.", refusal_text!()),
            input_schema: object(
                vec![
                    ("name", string("Display name, at most 128 characters, one line; not used by another connection.")),
                    ("kind", string_enum(&KINDS, "Database engine.")),
                    ("uri", string("Connection URI without a password, instead of the fields (e.g. postgresql://app@db.local:5432/shop).")),
                    ("host", string("Host name or address (not SQLite or DuckDB).")),
                    ("port", integer("Port, 1 to 65535; leave out for the engine's default.")),
                    ("database", string("Database name (Redis: the database number).")),
                    ("user", string("User name.")),
                    ("path", string("SQLite or DuckDB: absolute path of the database file.")),
                    ("password", string("Password to save in the credential store; never shown to the user or logged.")),
                    ("connection_type", string("Id or name of a connection type; default development.")),
                    ("ssl", boolean("Encrypt the connection with TLS (true: `require`, on MongoDB `verify_full`) or not (false: `disable`); not SQLite or DuckDB. For the finer choice use `options.tls`; the two must agree when both are given.")),
                    (
                        "options",
                        object(
                            vec![
                                (
                                    "tls",
                                    string_enum(
                                        &["disable", "require", "verify_full"],
                                        "TLS mode (not SQLite or DuckDB). MongoDB takes only disable and verify_full.",
                                    ),
                                ),
                                ("ssl", boolean("The same as the request's `ssl`.")),
                            ],
                            &[],
                        ),
                    ),
                ],
                &["name", "kind"],
            ),
            output_schema: connection_change_output(),
            example: json!({"name": "local-pg", "kind": "postgresql", "host": "localhost", "port": 5432, "database": "shop", "user": "app", "password": "s3cret", "connection_type": "development", "options": {"tls": "require"}}),
        },
        ToolName::DuplicateConnection => ToolSpec {
            name: tool.as_str(),
            description: concat!("Copy a saved connection under a new name. The user is asked to approve every \
                call; a refusal or a decline is final. The copy has the same address, options and \
                type and its saved password (when the original has one); it does not get the \
                original's own access setting, so what you may do on it follows its connection type, \
                and the call is refused when that would be more than you may do on the original. The \
                copy's SSH tunnel secrets are not copied. The name must not be in use \
                (case-insensitive).", refusal_text!()),
            input_schema: object(
                vec![
                    connection.clone(),
                    ("name", string("Display name of the copy, at most 128 characters, one line.")),
                ],
                &["connection_id", "name"],
            ),
            output_schema: connection_change_output(),
            example: json!({"connection_id": "c1", "name": "local-pg copy"}),
        },
        ToolName::RemoveConnection => ToolSpec {
            name: tool.as_str(),
            description: concat!("Remove a saved connection from tablex, with its saved passwords and pinned \
                objects, and close your session on it. The user is asked to approve every call, and \
                the question says when the connection is a production one; a refusal or a decline is \
                final. It cannot be undone.", refusal_text!()),
            input_schema: object(vec![connection.clone()], &["connection_id"]),
            output_schema: connection_change_output(),
            example: json!({"connection_id": "c1"}),
        },
        ToolName::UpdateConnection => ToolSpec {
            name: tool.as_str(),
            description: concat!("Change the saved user name and/or password of a connection (`connection_id`), \
                or of every saved connection to a server (`host`, with `port` and `kind` to narrow): for a \
                rotated credential. Nothing else can be changed, never the address, type, access or options. \
                The user is asked to approve every call and sees each connection and its old and new user \
                name (never the password); a refusal or a decline is final: do not retry it, tell the user. \
                Without `user` the saved user name stays. SQLite and DuckDB files, connections that sign in \
                another way (a token, an NKey, a certificate, an API key) and, for a password, connections that \
                do not save theirs are refused, or listed in `skipped` when selected by `host`; a DynamoDB \
                connection is changed by `connection_id` only (`user` is its access key id); `host` also \
                skips connections through an SSH tunnel or proxy (change those by `connection_id`) and finds nothing \
                on a host where every connection has agent access `off`. Check `connections` in the answer: one can fail while \
                others are changed.", refusal_text!()),
            input_schema: object(
                vec![
                    ("connection_id", string("The connection to change; not with `host`.")),
                    ("host", string("Change every saved connection to this host.")),
                    ("port", integer("With `host`: only connections on this port.")),
                    ("kind", string_enum(&KINDS, "With `host`: only connections of this engine.")),
                    ("user", string("New user name.")),
                    ("password", string("New password, saved in the credential store; never shown to the user or logged.")),
                ],
                &[],
            ),
            output_schema: object(
                vec![
                    (
                        "connections",
                        array(
                            object(
                                vec![
                                    ("connection_id", string("Connection id (unchanged).")),
                                    ("name", string("Connection name.")),
                                    ("changed", names("What was saved: user, password.")),
                                    ("error", string("Why this connection failed.")),
                                ],
                                &["connection_id", "name", "changed"],
                            ),
                            "Each connection that was to change.",
                        ),
                    ),
                    (
                        "skipped",
                        array(
                            object(
                                vec![
                                    ("connection_id", string("Connection id.")),
                                    ("name", string("Connection name.")),
                                    ("reason", string("Why it was left alone.")),
                                ],
                                &["connection_id", "name", "reason"],
                            ),
                            "Connections to the host that sign in another way.",
                        ),
                    ),
                    ("app_notified", boolean("The running tablex was told to reload its connections.")),
                    ("warning", string("Something to tell the user about the change.")),
                ],
                &["connections", "app_notified"],
            ),
            example: json!({"connection_id": "c1", "password": "s3cret"}),
        },
        ToolName::ListProcesses => ToolSpec {
            name: tool.as_str(),
            description: "List the sessions a database server is running now, as the user's Process List shows them: \
                id, user, database, client, state, seconds, what it waits on and the statement (cut; a statement \
                that mentions a credential is not shown). PostgreSQL, MySQL, MariaDB, ClickHouse, SQL Server, \
                Oracle and Db2 (SQLite and DuckDB have no other sessions). Needs access `read` and an open \
                session. The list is one sample at `sampled_at`; durations are the server's own. Use an `id` \
                with kill_process.",
            input_schema: object(
                vec![
                    connection.clone(),
                    database("Only the sessions in this database (PostgreSQL, MySQL, MariaDB, SQL Server, ClickHouse)."),
                    ("limit", integer("Sessions to return (default 100, at most 500).")),
                ],
                &["connection_id"],
            ),
            output_schema: object(
                vec![
                    connection.clone(),
                    ("kind", string_enum(&KINDS, "Database engine.")),
                    (
                        "processes",
                        array(
                            object(
                                vec![
                                    ("id", string("What kill_process takes: a number; `sid,serial#` on Oracle; a query id on ClickHouse.")),
                                    ("user", string("The login of the session.")),
                                    ("database", string("The database it is in.")),
                                    ("client", string("Where it connects from.")),
                                    ("state", string("As the server says it (active, idle, Sleep, ...).")),
                                    ("seconds", json!({"type": "number", "description": "How long it has been at it, when the server says."})),
                                    ("wait", string("What it waits on, when it waits.")),
                                    ("query", string("The statement it runs, cut; not shown when it mentions a credential.")),
                                    ("own", boolean("The session this tool itself runs on.")),
                                ],
                                &["id", "own"],
                            ),
                            "The sessions.",
                        ),
                    ),
                    ("count", integer("Sessions returned.")),
                    ("truncated", boolean("More sessions exist than were returned.")),
                    ("sampled_at", integer("Unix time of the read, in seconds.")),
                    ("note", string("What the list leaves out or needs on this server.")),
                ],
                &["connection_id", "kind", "processes", "count", "truncated", "sampled_at"],
            ),
            example: json!({"connection_id": "c1", "database": "app", "limit": 50}),
        },
        ToolName::ServerStats => ToolSpec {
            name: tool.as_str(),
            description: "One snapshot of the numbers that say how a database server is doing (sessions, \
                transactions or queries, cache, memory, locks, uptime; the ones the Server Dashboard charts), as \
                name, value and unit. Needs access `read` and an open session. PostgreSQL, MySQL, MariaDB, \
                ClickHouse, SQL Server, Oracle, Db2, MongoDB and Redis (not SQLite or DuckDB). A name ending in \
                `_total` is a counter that grows since the server started: a rate needs two calls, so take \
                `sampled_at` of both and divide the difference of the counter by the difference of the times. \
                Other names are levels read now; units are `count`, `bytes`, `seconds`, `percent` and `counter`. \
                Where the server replicates it also gives `replication_*` numbers (replicas connected, whether this \
                server is a replica, `replication_lag_seconds`, stopped threads, members that are down), read-only; \
                what could not be read (a missing privilege, a server that does not replicate) is told in `note`.",
            input_schema: object(vec![connection.clone()], &["connection_id"]),
            output_schema: object(
                vec![
                    connection.clone(),
                    ("kind", string_enum(&KINDS, "Database engine.")),
                    (
                        "stats",
                        array(
                            object(
                                vec![
                                    ("name", string("What the number is, e.g. `sessions_active`, `commits_total`.")),
                                    ("value", json!({"type": "number", "description": "The number."})),
                                    ("unit", string_enum(&["count", "bytes", "seconds", "percent", "counter"], "Its unit.")),
                                ],
                                &["name", "value", "unit"],
                            ),
                            "The numbers.",
                        ),
                    ),
                    ("sampled_at", integer("Unix time of the read, in seconds.")),
                    ("note", string("What the numbers need or leave out on this server.")),
                ],
                &["connection_id", "kind", "stats", "sampled_at"],
            ),
            example: json!({"connection_id": "c1"}),
        },
        ToolName::KillProcess => ToolSpec {
            name: tool.as_str(),
            description: concat!("Cancel the statement another session is running (`cancel`) or end that session (`terminate`), \
                by the `id` list_processes gave. PostgreSQL, MySQL, MariaDB and Oracle have both; ClickHouse only `cancel`; SQL \
                Server and Db2 only `terminate`. Needs access `read_write` (so never on a production connection), an open session \
                and the user's approval of this exact action every time; on a connection limited to some databases it is not \
                available. Never the session this tool runs on. A decline is final: do not ask again, tell the user instead. \
                Check with list_processes that the id is the session you mean first: ids are reused.", refusal_text!()),
            input_schema: object(
                vec![
                    connection.clone(),
                    ("id", string("The `id` of a session from list_processes.")),
                    ("mode", string_enum(&["cancel", "terminate"], "`cancel` stops the running statement; `terminate` ends the session. Left out: `cancel` where the server has it, else the one it has.")),
                ],
                &["connection_id", "id"],
            ),
            output_schema: object(
                vec![
                    connection.clone(),
                    ("id", string("The session.")),
                    ("mode", string_enum(&["cancel", "terminate"], "What was done.")),
                    ("done", boolean("The server accepted it.")),
                    ("note", string("Why not, when it was not done.")),
                ],
                &["connection_id", "id", "mode", "done"],
            ),
            example: json!({"connection_id": "c1", "id": "4242", "mode": "cancel"}),
        },
        ToolName::GetAgentSettings => ToolSpec {
            name: tool.as_str(),
            description: "Read how the user's tablex settings ask about agent changes: the global \
                level (`global.level`), where a question goes (`ask_in`), the longest wait for an \
                approval, each connection type's and each sidebar folder's level and agent access, and \
                for every connection the level that applies, which layer it comes from (`source`: \
                connection, folder, type or global), its agent access and its production databases. \
                Nothing secret is in it. Read this before update_agent_settings: it gives the ids and \
                names to use.",
            input_schema: object(vec![], &[]),
            output_schema: document("The settings, as described."),
            example: json!({}),
        },
        ToolName::UpdateAgentSettings => ToolSpec {
            name: tool.as_str(),
            description: concat!("Change how tablex asks about agent changes, for the user, in one call. \
                Work out the plan with get_agent_settings first and confirm it with the user in chat. \
                A change that only makes tablex ask more or allow less is applied at once. A change that \
                loosens protection (a level that asks less, more agent access, a production database \
                removed, `ask_in` client_only, a longer or no wait) is put to the user in the tablex \
                app, which must be running, as a before and after list; the call is refused, and nothing \
                changes, when it is not, or when they decline or do not answer. One call is one \
                approval for all of its changes, and one loosening change makes the whole call a \
                loosening one. Prefer setting a connection type or a folder to setting many connections. \
                `level` is every, schema_and_dangerous, dangerous, never or default (clears it); \
                `never` is not allowed for `global` or for a Production type or connection. \
                `agent_access` is off, schema, read, read_write or default. ", refusal_text!()),
            input_schema: object(
                vec![
                    (
                        "global",
                        object(
                            vec![
                                ("level", string_enum(&["every", "schema_and_dangerous", "dangerous"], "The level for every connection that sets none itself.")),
                                ("ask_in", string_enum(&["client_then_app", "app_only", "client_only"], "Where a question goes: the MCP client else the tablex app, only the app, or only the client.")),
                                ("approval_wait_minutes", integer("The longest wait for an approval: 5, 10, 15, 30, or 0 for no limit.")),
                            ],
                            &[],
                        ),
                    ),
                    (
                        "connection_types",
                        array(
                            object(
                                vec![
                                    ("connection_type", string("The type's id or name.")),
                                    ("level", string("every, schema_and_dangerous, dangerous, never or default.")),
                                    ("agent_access", string("off, schema, read, read_write or default (a type has no default: give a level).")),
                                ],
                                &["connection_type"],
                            ),
                            "Changes to connection types (Development, Test, Production, the user's own).",
                        ),
                    ),
                    (
                        "folders",
                        array(
                            object(
                                vec![
                                    ("folder", string("The sidebar folder's id or name.")),
                                    ("level", string("every, schema_and_dangerous, dangerous, never or default.")),
                                ],
                                &["folder"],
                            ),
                            "Changes to sidebar folders: every connection in one without a level of its own follows it.",
                        ),
                    ),
                    (
                        "connections",
                        array(
                            object(
                                vec![
                                    ("connection", string("The connection's id or name.")),
                                    ("level", string("every, schema_and_dangerous, dangerous, never or default.")),
                                    ("agent_access", string("off, schema, read, read_write or default.")),
                                    ("production_databases", array(string("A database name."), "The databases that count as production: a change aimed at one is refused, at every level. An empty list clears it.")),
                                ],
                                &["connection"],
                            ),
                            "Changes to single connections.",
                        ),
                    ),
                ],
                &[],
            ),
            output_schema: object(
                vec![
                    ("status", string_enum(&["applied", "unchanged"], "applied, or unchanged when everything was already as asked.")),
                    ("approved_by_user", boolean("The user approved it in the tablex app (a loosening change).")),
                    ("changes", names("What changed, one line each: before -> after.")),
                ],
                &["status", "approved_by_user", "changes"],
            ),
            example: json!({"connection_types": [{"connection_type": "Test", "level": "never"}]}),
        },
        ToolName::GetDdl => ToolSpec {
            name: tool.as_str(),
            description: "The statement that creates one object, as the server or the driver prints it (the same text the app's \
                DDL tab shows): a table, view or materialized view (with its constraints, indexes and comments where the \
                database gives them), a function, procedure, trigger, event, sequence, type or Oracle package, or an index. \
                `kind` left out means a table. An index needs `table`; a trigger takes `table` too (MySQL, MariaDB, \
                SQLite and others name triggers inside their table). PostgreSQL overloads of a function: `arguments`. \
                An index is given as the driver prints it (PostgreSQL, SQL Server and SQLite a `CREATE INDEX`; MySQL and \
                MariaDB the index clause of `CREATE TABLE`); where the driver has no text for it (Oracle) a `CREATE INDEX` is \
                composed from its columns, and `note` says so. On MongoDB `kind` is `collection` (or left out): the \
                collection's options (capped, time series, view source and pipeline), its validator and its indexes, as \
                JSON text (`format` is `json`). Redis has no objects with a DDL. Needs access `schema_only` or more; \
                it reads the catalog, never data. A DynamoDB table is its CreateTable request as JSON, what else is \
                known of it in `note`; no item is read. The text is scrubbed of secrets and cut to a byte limit (`truncated`).",
            input_schema: object(
                vec![
                    connection.clone(),
                    ("name", string("The object's name (a collection's name on MongoDB).")),
                    ("kind", string_enum(&DDL_KINDS, "What it is. Left out: a table (a collection on MongoDB).")),
                    database("Database name; required when the connection has several."),
                    ("schema", string("Schema name, on databases that have schemas (PostgreSQL, SQL Server, Oracle, Db2, DuckDB).")),
                    ("table", string("The table of an index or a trigger.")),
                    ("arguments", string("PostgreSQL function or procedure overloads: the input argument types, e.g. `integer, text`.")),
                ],
                &["connection_id", "name"],
            ),
            output_schema: object(
                vec![
                    ("kind", string_enum(&DDL_KINDS, "What was read.")),
                    ("name", string("The object's name.")),
                    ("ddl", string("The statement, or on MongoDB the JSON text of its options, validator and indexes.")),
                    ("format", string_enum(&["sql", "json", "text"], "What `ddl` is.")),
                    ("truncated", boolean("The text was cut to the byte limit.")),
                    ("note", string("How the text was made when the server does not print it.")),
                ],
                &["kind", "name", "ddl", "format", "truncated"],
            ),
            example: json!({"connection_id": "c1", "name": "orders", "kind": "table", "database": "shop", "schema": "public"}),
        },
        ToolName::ObjectDependencies => ToolSpec {
            name: tool.as_str(),
            description: "What a table, view, materialized view, collection or column uses and what uses it, graded as the app's \
                Dependencies dialog grades it. `used_by` lists the views, routines, triggers and tables with a foreign key that \
                depend on the object; `uses` lists what a view reads and where its foreign keys point; `related` lists the columns of \
                the same name in other tables (with `column`). `certain`: the server's own record (a foreign key, `pg_depend`, \
                `VIEW_TABLE_USAGE`, `sys.sql_expression_dependencies`, `ALL_DEPENDENCIES`, `SYSCAT.TABDEP`, a trigger's table, a \
                MongoDB view's `viewOn` and `$lookup`); `likely`: a definition that names the object with its schema or a column of it; \
                `possible`: a definition that holds the bare name as a word, a column of the same name. SQL connections and MongoDB \
                (views and `$lookup`, `$graphLookup`, `$unionWith` in a view's pipeline); Redis has no dependencies. Needs access `read` \
                (it runs catalog queries) and reads only definitions, never data. A definition may be stored text, so a possible item \
                can be wrong: check it with get_ddl or get_routine_source before relying on it. The statements of the app's history \
                are query_history's.",
            input_schema: object(
                vec![
                    connection.clone(),
                    ("name", string("The table, view, materialized view or collection.")),
                    database("Database name; required when the connection has several."),
                    ("schema", string("Schema name, on databases that have schemas (PostgreSQL, SQL Server, Oracle, Db2, DuckDB).")),
                    ("column", string("A column of the table or view: only what involves it (not on MongoDB).")),
                    ("min_grade", string_enum(&["certain", "likely", "possible"], "Only items at least this sure (default `possible`: all).")),
                ],
                &["connection_id", "name"],
            ),
            output_schema: object(
                vec![
                    connection.clone(),
                    ("kind", string_enum(&KINDS, "Database engine.")),
                    ("name", string("The object.")),
                    ("object_kind", string_enum(&["table", "view", "materialized_view", "collection"], "What it is.")),
                    ("column", string("The column asked about.")),
                    (
                        "items",
                        array(
                            object(
                                vec![
                                    ("direction", string_enum(&["uses", "used_by", "related"], "`uses`: the object depends on it; `used_by`: it depends on the object; `related`: a column of the same name.")),
                                    ("kind", string_enum(&["foreign_key", "table", "view", "materialized_view", "routine", "trigger", "column", "collection"], "What it is.")),
                                    ("grade", string_enum(&["certain", "likely", "possible"], "How sure the answer is.")),
                                    ("schema", string("Its schema or database.")),
                                    ("name", string("Its name.")),
                                    ("detail", string("The columns of a foreign key, the column of the same name, how a MongoDB view reads it.")),
                                ],
                                &["direction", "kind", "grade", "name"],
                            ),
                            "Surest first, `uses` before `used_by` before `related`.",
                        ),
                    ),
                    ("count", integer("Items returned.")),
                    ("truncated", boolean("More items exist than were returned.")),
                    ("notes", names("What could not be read: a catalog view the server lacks, the table's description.")),
                ],
                &["connection_id", "kind", "name", "object_kind", "items", "count", "truncated"],
            ),
            example: json!({"connection_id": "c1", "name": "orders", "database": "shop", "schema": "public", "column": "total", "min_grade": "likely"}),
        },
        ToolName::QueryHistory => ToolSpec {
            name: tool.as_str(),
            description: "Search the history of the statements the user ran in the tablex app (Query History), newest first: \
                the statement, the connection and database, when it ran, whether it failed and why, how long it took and how \
                many rows it gave. Use it to find how the user already asked for something, or what was run on a table. \
                Read only, and local: it does not touch a database server. Without `connection_id` it searches every \
                connection whose access is `read` or more; with one it needs access `read` on it, and a connection limited to \
                some databases shows only those. Passwords and secrets are hidden (`'***'`) and long statements are cut. \
                `text` takes words that must all be in the statement, the table or the error; `since` and `until` are UTC \
                dates or times such as `2026-12-01` or `2026-12-01T09:30:00Z`.",
            input_schema: object(
                vec![
                    ("connection_id", string("Only this connection's runs (from list_connections). Left out: every connection you may read.")),
                    ("text", string("Words that must all be in the statement, the table or the error (any case).")),
                    database("Only runs in this database."),
                    ("kind", string_enum(&["query", "data_change", "schema_change", "redis_command"], "Only this kind of statement.")),
                    ("status", string_enum(&["ok", "failed"], "Only the runs that worked, or only the ones that failed.")),
                    ("since", string("From this UTC date or time, e.g. `2026-12-01` or `2026-12-01T09:30:00Z`.")),
                    ("until", string("Before this UTC date or time.")),
                    ("limit", integer("Runs to return (default 20, at most 100).")),
                ],
                &[],
            ),
            output_schema: object(
                vec![
                    (
                        "runs",
                        array(
                            object(
                                vec![
                                    ("connection_id", string("The connection.")),
                                    ("connection_name", string("Its name when the statement ran.")),
                                    ("database", string("The database it ran in.")),
                                    ("collection", string("The table or collection it was about, when the app recorded one.")),
                                    ("statement", string("The statement as the app kept it, scrubbed of secrets and cut.")),
                                    ("at", string("When it ran, UTC.")),
                                    ("status", string_enum(&["ok", "failed"], "Whether it worked.")),
                                    ("error", string("Why it failed.")),
                                    ("duration_ms", integer("How long it took.")),
                                    ("result_count", integer("Rows or documents it gave.")),
                                    ("kind", string("query, data_change, schema_change or redis_command.")),
                                ],
                                &["connection_id", "database", "statement", "at", "status", "result_count"],
                            ),
                            "The runs, newest first.",
                        ),
                    ),
                    ("count", integer("Runs returned.")),
                    ("truncated", boolean("More runs match than were returned.")),
                    ("note", string("Why the answer is empty or narrower than asked.")),
                ],
                &["runs", "count", "truncated"],
            ),
            example: json!({"connection_id": "c1", "text": "orders", "status": "ok", "since": "2026-12-01", "limit": 10}),
        },
        ToolName::ListSnippets => ToolSpec {
            name: tool.as_str(),
            description: "List the user's snippets of the SQL editor (Snippets in the tablex app): a name, the prefix the user types \
                to insert it, and the first line of its body. Read only and local; it needs no connection. Read one with get_snippet. \
                Snippets that come from a project folder are not listed.",
            input_schema: object(
                vec![
                    ("text", string("Words that must all be in the name or the prefix (any case).")),
                    ("limit", integer("Snippets to return (default 50, at most 200).")),
                ],
                &[],
            ),
            output_schema: object(
                vec![
                    (
                        "snippets",
                        array(
                            object(
                                vec![
                                    ("id", string("What get_snippet takes (the prefix does too).")),
                                    ("name", string("The snippet's name.")),
                                    ("prefix", string("What is typed in the editor to insert it.")),
                                    ("preview", string("The first line of the body, cut.")),
                                ],
                                &["id", "name", "prefix", "preview"],
                            ),
                            "The snippets, by name.",
                        ),
                    ),
                    ("count", integer("Snippets returned.")),
                    ("truncated", boolean("More snippets match than were returned.")),
                ],
                &["snippets", "count", "truncated"],
            ),
            example: json!({"text": "select", "limit": 20}),
        },
        ToolName::GetSnippet => ToolSpec {
            name: tool.as_str(),
            description: "Read one snippet of the SQL editor by its `id` or `prefix` from list_snippets: the name and the body, where \
                `${1:placeholder}`, `$1` and `$0` mark where the caret stops in the editor. Read only and local. Secrets are hidden \
                and a long body is cut.",
            input_schema: object(vec![("snippet", string("The `id` or the `prefix` of a snippet from list_snippets."))], &["snippet"]),
            output_schema: object(
                vec![
                    ("id", string("The snippet's id.")),
                    ("name", string("Its name.")),
                    ("prefix", string("What is typed in the editor to insert it.")),
                    ("body", string("The text of the snippet.")),
                    ("truncated", boolean("The text was cut to the byte limit.")),
                ],
                &["id", "name", "prefix", "body", "truncated"],
            ),
            example: json!({"snippet": "sel"}),
        },
        ToolName::ListDashboards => ToolSpec {
            name: tool.as_str(),
            description: "List the user's dashboards (Dashboards in the tablex app: a grid of widgets, each a saved read query shown as a \
                chart, a number or a table): the name, the project it belongs to, how many widgets and filters it has and how often it \
                refreshes. Read only and local; it needs no connection and runs no widget. Read one with get_dashboard.",
            input_schema: object(
                vec![
                    ("text", string("Words that must all be in the name or the project's name (any case).")),
                    ("limit", integer("Dashboards to return (default 50, at most 200).")),
                ],
                &[],
            ),
            output_schema: object(
                vec![
                    (
                        "dashboards",
                        array(
                            object(
                                vec![
                                    ("id", string("What get_dashboard takes (the name does too).")),
                                    ("name", string("The dashboard's name.")),
                                    ("project", string("The Git project it is kept in, absent for the app's own.")),
                                    ("widgets", integer("Widgets on the grid.")),
                                    ("filters", integer("Shared filters.")),
                                    ("refresh", string("`off`, `30s`, `1m`, `5m` or `15m`.")),
                                ],
                                &["id", "name", "widgets", "filters", "refresh"],
                            ),
                            "The dashboards, by name.",
                        ),
                    ),
                    ("count", integer("Dashboards returned.")),
                    ("truncated", boolean("More dashboards match than were returned.")),
                ],
                &["dashboards", "count", "truncated"],
            ),
            example: json!({"text": "sales", "limit": 20}),
        },
        ToolName::GetDashboard => ToolSpec {
            name: tool.as_str(),
            description: "Read the definition of one dashboard by its `id` or name from list_dashboards: its filters and each widget's \
                connection, database, query text, view, columns, row limit, refresh and place on the 12 column grid. Read only and local: \
                it runs no query and returns no data. Secrets in a query are hidden and a long query is cut. Run a widget's query yourself \
                with execute_query on its connection (in a project dashboard `connection` is the slug of a project connection).",
            input_schema: object(vec![("dashboard", string("The `id` or the name of a dashboard from list_dashboards."))], &["dashboard"]),
            output_schema: object(
                vec![
                    ("id", string("The dashboard's id.")),
                    ("name", string("Its name.")),
                    ("project", string("The Git project it is kept in, absent for the app's own.")),
                    ("refresh", string("`off`, `30s`, `1m`, `5m` or `15m`.")),
                    ("newer_format", boolean("The file is of a newer format than this build reads fully.")),
                    (
                        "filters",
                        array(
                            object(
                                vec![
                                    ("name", string("What a query writes: `:name` (SQL) or `${name}` (MongoDB, Redis).")),
                                    ("type", string("`text`, `number`, `date`, `date_range` or `choice`.")),
                                    ("default", string("The value it starts with.")),
                                    ("choices", array(string("A choice."), "The choices of a `choice` filter.")),
                                ],
                                &["name", "type", "default", "choices"],
                            ),
                            "The shared filters.",
                        ),
                    ),
                    (
                        "widgets",
                        array(
                            object(
                                vec![
                                    ("id", string("The widget's id.")),
                                    ("title", string("Its title.")),
                                    ("connection", string("The saved connection it reads.")),
                                    ("database", string("The database it reads.")),
                                    ("query", string("The read: SQL, a MongoDB find or aggregate, or a Redis command.")),
                                    ("view", string("`number`, `line`, `bar`, `area`, `pie` or `table`.")),
                                    ("limit", integer("Rows it keeps.")),
                                    ("refresh", string("Its own refresh; empty follows the dashboard.")),
                                    ("x", string("The category or time column.")),
                                    ("y", array(string("A value column."), "The value columns.")),
                                    ("group", string("One series per value of this column.")),
                                    ("value", string("The column of a number.")),
                                    ("aggregate", string("`none`, `count`, `sum`, `avg`, `min` or `max`.")),
                                    ("column", integer("Grid column of its left edge (0 to 11).")),
                                    ("row", integer("Grid row of its top edge.")),
                                    ("width", integer("Columns wide.")),
                                    ("height", integer("Rows tall.")),
                                ],
                                &["id", "title", "connection", "database", "query", "view", "limit", "refresh", "x", "y", "group", "value", "aggregate", "column", "row", "width", "height"],
                            ),
                            "The widgets.",
                        ),
                    ),
                ],
                &["id", "name", "refresh", "newer_format", "filters", "widgets"],
            ),
            example: json!({"dashboard": "sales-overview"}),
        },
        ToolName::GenerateCode => ToolSpec {
            name: tool.as_str(),
            description: "Write a table or view as a type of a programming language, from the columns the database reports, the \
                way the app's Generate Code dialog does: a Rust struct (serde), a Go struct (db and json tags), a TypeScript \
                interface, a Python dataclass or pydantic model, a Java record, a C# record or a Kotlin data class. Column types \
                of every SQL engine are mapped (nullable columns become `Option<T>`, `*T`, `T | null`, `Optional[T]`, `T?`), \
                field names follow `naming` (default: the language's own style) and reserved words are escaped. The result is \
                the code, the name of the type and the file name it would have; the shipped templates are used, not the user's \
                edited ones. Needs access `schema_only` or more; it reads the columns, never data, except on DynamoDB, \
                where with access `read` the attributes that are no key are sampled from items (below it the type \
                has the key attributes only). Not for MongoDB (a collection \
                declares no columns: use get_schema_context) or Redis.",
            input_schema: object(
                vec![
                    connection.clone(),
                    ("table", string("The table or view.")),
                    (
                        "language",
                        string_enum(
                            &["rust", "go", "typescript", "python_dataclass", "python_pydantic", "java", "csharp", "kotlin"],
                            "The language to write.",
                        ),
                    ),
                    (
                        "naming",
                        string_enum(
                            &["language", "as_is", "snake", "camel", "pascal"],
                            "How fields are named: the language's own style (default), the column name unchanged, snake_case, camelCase or PascalCase.",
                        ),
                    ),
                    database("Database name; required when the connection has several."),
                    ("schema", string("Schema name, on databases that have schemas (PostgreSQL, SQL Server, Oracle, Db2, DuckDB).")),
                ],
                &["connection_id", "table", "language"],
            ),
            output_schema: object(
                vec![
                    (
                        "language",
                        string_enum(
                            &["rust", "go", "typescript", "python_dataclass", "python_pydantic", "java", "csharp", "kotlin"],
                            "The language written.",
                        ),
                    ),
                    ("type_name", string("The name of the type.")),
                    ("file_name", string("What a file with the code would be called.")),
                    ("columns", integer("Columns written.")),
                    ("code", string("The code.")),
                    ("truncated", boolean("The code was cut to the byte limit.")),
                ],
                &["language", "type_name", "file_name", "columns", "code", "truncated"],
            ),
            example: json!({"connection_id": "c1", "table": "orders", "language": "rust", "naming": "snake", "database": "shop", "schema": "public"}),
        },
        ToolName::ExecuteRedisCommand => ToolSpec {
            name: tool.as_str(),
            description: concat!("Run one Redis command line on a Redis connection. Reads need access `read`; a command \
                that changes data needs `read_write` and may be put to the user for approval when the connection \
                allows it. A refusal or a decline is final for this request: do not retry the command or reword it \
                to get around it, tell the user instead. Some commands (KEYS, CONFIG, EVAL, FLUSHALL, ...) are \
                never allowed. FLUSHDB is dangerous: see execute_query.", refusal_text!()),
            input_schema: object(
                vec![
                    connection,
                    ("command", string("One command, e.g. `GET user:1`.")),
                    database("Redis database index, e.g. 0."),
                    ("row_limit", integer("Rows to return (default 200, at most 1000).")),
                    ("dangerous", boolean("Ask the user to approve a dangerous command.")),
                ],
                &["connection_id", "command"],
            ),
            output_schema: statement_output(),
            example: json!({"connection_id": "c2", "command": "SCAN 0 MATCH user:* COUNT 100", "database": "0"}),
        },
        ToolName::MongoFind => ToolSpec {
            name: tool.as_str(),
            description: "Query a collection of a MongoDB connection (find). Read-only: it never changes data. \
                Needs access `read` or more. `database` and `collection` are required (list_namespaces and \
                list_tables name them). `filter`, `projection` and `sort` are JSON documents as in the MongoDB \
                shell; typed values use Extended JSON, e.g. {\"_id\": {\"$oid\": \"...\"}} or \
                {\"created\": {\"$gte\": {\"$date\": \"2024-01-31T00:00:00Z\"}}}. The key order of `sort` is \
                kept. Documents come back as relaxed Extended JSON. At most 1000 documents (default 200) and a \
                total size limit are returned; check `truncated`, and narrow the filter or the projection rather \
                than reading everything.",
            input_schema: object(
                vec![
                    connection,
                    database("Database name."),
                    ("collection", string("Collection name.")),
                    ("filter", document(MONGO_JSON)),
                    ("projection", document("Fields to return, e.g. {\"name\": 1, \"_id\": 0}.")),
                    ("sort", document("Sort order, e.g. {\"created_at\": -1}.")),
                    ("skip", integer("Documents to skip (default 0).")),
                    ("limit", integer("Documents to return (at least 1; default 200, at most 1000).")),
                ],
                &["connection_id", "database", "collection"],
            ),
            output_schema: documents_output(),
            example: json!({"connection_id": "c3", "database": "shop", "collection": "orders", "filter": {"status": "paid"}, "projection": {"customer": 1, "total": 1}, "sort": {"created_at": -1}, "skip": 0, "limit": 20}),
        },
        ToolName::MongoAggregate => ToolSpec {
            name: tool.as_str(),
            description: "Run an aggregation pipeline on a collection of a MongoDB connection. Read-only: a \
                pipeline with a $out or $merge stage is refused, and nothing is ever written. Needs access \
                `read` or more. `pipeline` is the stages in order, as JSON documents (typed values use \
                Extended JSON, as in mongo_find). A final $limit is added, so at most 1000 documents (default \
                200) and a total size limit are returned; check `truncated`.",
            input_schema: object(
                vec![
                    connection,
                    database("Database name."),
                    ("collection", string("Collection name.")),
                    ("pipeline", array(document("One stage, e.g. {\"$match\": {\"status\": \"paid\"}}."), "The pipeline stages, in order.")),
                    ("limit", integer("Documents to return (at least 1; default 200, at most 1000).")),
                ],
                &["connection_id", "database", "collection", "pipeline"],
            ),
            output_schema: documents_output(),
            example: json!({"connection_id": "c3", "database": "shop", "collection": "orders", "pipeline": [{"$match": {"status": "paid"}}, {"$group": {"_id": "$customer", "total": {"$sum": "$total"}}}, {"$sort": {"total": -1}}], "limit": 10}),
        },
        ToolName::MongoGridfsList => ToolSpec {
            name: tool.as_str(),
            description: "List the GridFS files of a MongoDB database: the buckets it has (a `<name>.files` collection with its \
                `<name>.chunks`) and a page of the files of one of them, read from the files collection. Read-only: file contents \
                are never read. Needs access `read` or more. `bucket` defaults to `fs`. `name` keeps the files whose name contains \
                it (case-insensitive, literal text); `sort` is `name` (default), `size` or `date`; `skip` and `limit` page the \
                result (default 200 files, at most 1000). Each file is `_id`, `filename`, `length` (bytes), `chunkSize`, \
                `uploadDate`, `contentType` and `metadata`; `total` is how many files match.",
            input_schema: object(
                vec![
                    connection,
                    database("Database name."),
                    ("bucket", string("Bucket name (default `fs`).")),
                    ("name", string("Keep the files whose name contains this text.")),
                    ("sort", string_enum(&["name", "size", "date"], "What to sort by (default `name`).")),
                    ("descending", boolean("Sort the other way round (default false).")),
                    ("skip", integer("Files to skip (default 0).")),
                    ("limit", integer("Files to return (at least 1; default 200, at most 1000).")),
                ],
                &["connection_id", "database"],
            ),
            output_schema: object(
                vec![
                    ("buckets", array(string("A bucket name."), "The GridFS buckets of the database.")),
                    ("bucket", string("The bucket the files are of.")),
                    ("files", array(document("One file as relaxed Extended JSON."), "The files of the page.")),
                    ("file_count", integer("Files returned.")),
                    ("total", integer("Files that match the name filter, when the server counted them.")),
                    ("truncated", boolean("More files exist than were returned.")),
                    ("truncation", string_enum(&["row_limit", "byte_limit"], "Why the result was cut.")),
                    ("limit", integer("The file limit that applied.")),
                    ("elapsed_ms", integer("Time the query took.")),
                ],
                &["buckets", "bucket", "files", "file_count", "truncated", "limit", "elapsed_ms"],
            ),
            example: json!({"connection_id": "c3", "database": "shop", "bucket": "fs", "name": "invoice", "sort": "date", "descending": true, "limit": 20}),
        },
        ToolName::MongoCount => ToolSpec {
            name: tool.as_str(),
            description: "Count the documents of a collection of a MongoDB connection that match `filter` (all of \
                them when it is omitted). Read-only. Needs access `read` or more. The filter is a JSON \
                document, as in mongo_find.",
            input_schema: object(
                vec![
                    connection,
                    database("Database name."),
                    ("collection", string("Collection name.")),
                    ("filter", document(MONGO_JSON)),
                ],
                &["connection_id", "database", "collection"],
            ),
            output_schema: object(
                vec![
                    ("count", integer("Documents that match.")),
                    ("elapsed_ms", integer("Time the query took.")),
                ],
                &["count", "elapsed_ms"],
            ),
            example: json!({"connection_id": "c3", "database": "shop", "collection": "orders", "filter": {"status": "paid"}}),
        },
    }
}

/// Checks `value` against `schema` (the subset above), strictly: a `null` is
/// valid only where the schema's `type` lists `null`. Use it for outputs (a
/// real client's validator treats an explicit `null` for an optional property
/// as a violation). `Err` carries a message with the path of the first
/// violation.
pub fn validate(schema: &Value, value: &Value) -> Result<(), String> {
    check(schema, value, "$", false)
}

/// Like [`validate`], for requests: a client that writes an explicit `null`
/// for an optional property means "not given", so that is accepted.
pub fn validate_request(schema: &Value, value: &Value) -> Result<(), String> {
    check(schema, value, "$", true)
}

fn type_matches(expected: &str, value: &Value) -> bool {
    match expected {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        _ => false,
    }
}

fn check(schema: &Value, value: &Value, path: &str, null_is_absent: bool) -> Result<(), String> {
    if let Some(options) = schema.get("anyOf").and_then(Value::as_array) {
        return if options
            .iter()
            .any(|option| check(option, value, path, null_is_absent).is_ok())
        {
            Ok(())
        } else {
            Err(format!("{path}: matches none of the allowed shapes"))
        };
    }
    match schema.get("type") {
        Some(Value::String(expected)) if !type_matches(expected, value) => {
            return Err(format!(
                "{path}: expected {expected}, got {}",
                kind_of(value)
            ));
        }
        Some(Value::Array(expected))
            if !expected
                .iter()
                .filter_map(Value::as_str)
                .any(|expected| type_matches(expected, value)) =>
        {
            return Err(format!("{path}: unexpected {}", kind_of(value)));
        }
        _ => {}
    }
    if let Some(allowed) = schema.get("enum").and_then(Value::as_array) {
        if !allowed.contains(value) {
            let list: Vec<String> = allowed.iter().map(|v| v.to_string()).collect();
            return Err(format!("{path}: must be one of {}", list.join(", ")));
        }
    }
    if let (Some(fields), Some(properties)) = (
        value.as_object(),
        schema.get("properties").and_then(Value::as_object),
    ) {
        for required in schema
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            let nullable = properties
                .get(required)
                .and_then(|property| property.get("type"))
                .and_then(Value::as_array)
                .is_some_and(|types| types.iter().any(|kind| kind == "null"));
            if !fields.contains_key(required) && !nullable {
                return Err(format!("{path}: missing required field `{required}`"));
            }
        }
        let is_required = |name: &str| {
            schema
                .get("required")
                .and_then(Value::as_array)
                .is_some_and(|names| names.iter().any(|n| n == name))
        };
        for (name, field) in fields {
            match properties.get(name) {
                // The schema sent to a model has no null for optional properties (it would count
                // against the provider's union limit); in a request, an explicit null from a
                // client that writes one means "not given". Outputs never get this leniency.
                Some(_) if null_is_absent && field.is_null() && !is_required(name) => {}
                Some(property) => {
                    check(property, field, &format!("{path}.{name}"), null_is_absent)?;
                }
                None if schema.get("additionalProperties") == Some(&Value::Bool(false)) => {
                    return Err(format!("{path}: unknown field `{name}`"));
                }
                None => {}
            }
        }
    }
    if let (Some(items), Some(item_schema)) = (value.as_array(), schema.get("items")) {
        for (index, item) in items.iter().enumerate() {
            check(
                item_schema,
                item,
                &format!("{path}[{index}]"),
                null_is_absent,
            )?;
        }
    }
    Ok(())
}

fn kind_of(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::*;
    use engine_driver_api::sql::{SchemaObjectKind, SchemaObjectRef};

    const ALLOWED_KEYWORDS: &[&str] = &[
        "type",
        "properties",
        "required",
        "additionalProperties",
        "items",
        "enum",
        "description",
    ];

    fn walk(schema: &Value, path: &str, visit: &mut impl FnMut(&Value, &str)) {
        visit(schema, path);
        if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
            for (name, property) in properties {
                walk(property, &format!("{path}.{name}"), visit);
            }
        }
        if let Some(items) = schema.get("items") {
            walk(items, &format!("{path}[]"), visit);
        }
    }

    #[test]
    fn schemas_stay_inside_the_strict_tool_use_subset() {
        for spec in tool_specs() {
            for (label, schema) in [
                ("input", &spec.input_schema),
                ("output", &spec.output_schema),
            ] {
                assert_eq!(schema["type"], "object", "{} {label}", spec.name);
                walk(schema, "$", &mut |node, path| {
                    let object = node
                        .as_object()
                        .unwrap_or_else(|| panic!("{} {path}", spec.name));
                    for key in object.keys() {
                        assert!(
                            ALLOWED_KEYWORDS.contains(&key.as_str()),
                            "{} {label} {path}: keyword `{key}` is outside the strict subset",
                            spec.name
                        );
                    }
                    // A MongoDB document has no fixed keys: only the MongoDB tools take or return
                    // one, and they are never sent as strict tools (see `strict_tools`).
                    let free_form = node["type"] == "object"
                        && node.get("properties").is_none()
                        && (spec.name.starts_with("mongo_") || spec.name == "nats_write" || spec.name == "get_agent_settings");
                    if free_form {
                        assert!(node.get("additionalProperties").is_none(), "{} {label} {path}", spec.name);
                    } else if node["type"] == "object" {
                        assert_eq!(
                            node["additionalProperties"], false,
                            "{} {label} {path}",
                            spec.name
                        );
                        let properties = node["properties"].as_object().unwrap();
                        for required in node["required"].as_array().unwrap() {
                            assert!(
                                properties.contains_key(required.as_str().unwrap()),
                                "{} {label} {path}",
                                spec.name
                            );
                        }
                    }
                    if node["type"] == "array" {
                        assert!(node.get("items").is_some(), "{} {label} {path}", spec.name);
                    }
                });
            }
        }
    }

    #[test]
    fn the_schemas_name_every_kind_of_connection() {
        assert_eq!(KINDS, crate::ports::ConnectionKind::ALL.map(crate::ports::ConnectionKind::driver_id));
    }

    #[test]
    fn tool_names_are_stable_and_unique() {
        let names: Vec<&str> = tool_specs().iter().map(|spec| spec.name).collect();
        assert_eq!(
            names,
            [
                "list_connections",
                "open_session",
                "close_session",
                "list_namespaces",
                "list_tables",
                "describe_table",
                "get_schema_context",
                "search_schema",
                "execute_query",
                "execute_batch",
                "explain_query",
                "execute_redis_command",
                "mongo_find",
                "mongo_aggregate",
                "mongo_count",
                "mongo_gridfs_list",
                "mongo_insert",
                "mongo_update",
                "mongo_delete",
                "nats_read",
                "nats_write",
                "list_routines",
                "get_routine_source",
                "begin_transaction",
                "commit_transaction",
                "rollback_transaction",
                "open_table",
                "execute_and_show",
                "add_connection",
                "duplicate_connection",
                "remove_connection",
                "update_connection",
                "get_agent_settings",
                "update_agent_settings",
                "list_processes",
                "kill_process",
                "server_stats",
                "get_ddl",
                "object_dependencies",
                "query_history",
                "list_snippets",
                "get_snippet",
                "list_dashboards",
                "get_dashboard",
                "generate_code",
            ]
        );
        // Off by default: neither the tools nor `transaction_id` exist for the model.
        let plain = tool_specs_for(false, false, false, false, false);
        assert_eq!(plain.len(), 23);
        assert_eq!(tool_specs_for(true, false, false, false, false).len(), 26);
        let with_app: Vec<_> = tool_specs_for(false, true, false, false, false).iter().map(|spec| spec.name).collect();
        assert_eq!(with_app.len(), 25);
        assert_eq!(&with_app[23..], ["open_table", "execute_and_show"]);
        let with_admin: Vec<_> = tool_specs_for(false, false, true, false, false).iter().map(|spec| spec.name).collect();
        assert_eq!(with_admin.len(), 29);
        assert_eq!(
            &with_admin[23..],
            ["add_connection", "duplicate_connection", "remove_connection", "update_connection", "get_agent_settings", "update_agent_settings"]
        );
        let with_server: Vec<_> = tool_specs_for(false, false, false, false, true).iter().map(|spec| spec.name).collect();
        assert_eq!(&with_server[23..], ["list_processes", "kill_process", "server_stats", "get_ddl", "object_dependencies", "query_history", "list_snippets", "get_snippet", "list_dashboards", "get_dashboard", "generate_code"]);
        assert_eq!(tool_specs_for(true, true, true, false, true).len(), 45);
        let execute = plain.iter().find(|spec| spec.name == "execute_query").unwrap();
        assert!(execute.input_schema["properties"].get("transaction_id").is_none());
        assert!(!execute.description.contains("transaction"));
        // The batch tool has no transaction parameters without them either.
        let batch = plain.iter().find(|spec| spec.name == "execute_batch").unwrap();
        for name in ["use_transaction", "transaction_id"] {
            assert!(batch.input_schema["properties"].get(name).is_none(), "{name}");
        }
        assert!(!batch.description.contains("transaction"));
        for name in ["use_transaction", "transaction_id"] {
            assert!(spec(ToolName::ExecuteBatch).input_schema["properties"].get(name).is_some(), "{name}");
        }
        assert!(spec(ToolName::ExecuteQuery).input_schema["properties"]
            .get("transaction_id")
            .is_some());
        for tool in ToolName::ALL {
            assert_eq!(ToolName::parse(tool.as_str()), Some(tool));
        }
        assert_eq!(ToolName::parse("drop_database"), None);
    }

    fn parses<T: serde::de::DeserializeOwned>(value: Value) {
        serde_json::from_value::<T>(value).expect("the example parses into its request type");
    }

    #[test]
    fn every_schema_validates_its_own_example_and_the_request_type_parses_it() {
        for spec in tool_specs() {
            validate_request(&spec.input_schema, &spec.example)
                .unwrap_or_else(|e| panic!("{}: {e}", spec.name));
            let example = spec.example.clone();
            match ToolName::parse(spec.name).unwrap() {
                ToolName::ListConnections => parses::<ListConnectionsRequest>(example),
                ToolName::OpenSession => parses::<OpenSessionRequest>(example),
                ToolName::CloseSession => parses::<CloseSessionRequest>(example),
                ToolName::ListNamespaces => parses::<ListNamespacesRequest>(example),
                ToolName::ListTables => parses::<ListTablesRequest>(example),
                ToolName::DescribeTable => parses::<DescribeTableRequest>(example),
                ToolName::GetSchemaContext => parses::<GetSchemaContextRequest>(example),
                ToolName::SearchSchema => parses::<SearchSchemaRequest>(example),
                ToolName::ExecuteQuery => parses::<ExecuteQueryRequest>(example),
                ToolName::ExecuteBatch => parses::<ExecuteBatchRequest>(example),
                ToolName::ExplainQuery => parses::<ExplainQueryRequest>(example),
                ToolName::ExecuteRedisCommand => parses::<ExecuteRedisCommandRequest>(example),
                ToolName::MongoFind => parses::<MongoFindRequest>(example),
                ToolName::MongoAggregate => parses::<MongoAggregateRequest>(example),
                ToolName::MongoCount => parses::<MongoCountRequest>(example),
                ToolName::MongoGridfsList => parses::<MongoGridfsListRequest>(example),
                ToolName::MongoInsert => parses::<MongoInsertRequest>(example),
                ToolName::MongoUpdate => parses::<MongoUpdateRequest>(example),
                ToolName::MongoDelete => parses::<MongoDeleteRequest>(example),
                ToolName::NatsRead => parses::<NatsReadRequest>(example),
                ToolName::NatsWrite => parses::<NatsWriteRequest>(example),
                ToolName::ListRoutines => parses::<ListRoutinesRequest>(example),
                ToolName::GetRoutineSource => parses::<GetRoutineSourceRequest>(example),
                ToolName::BeginTransaction => parses::<ConnectionRequest>(example),
                ToolName::CommitTransaction | ToolName::RollbackTransaction => {
                    parses::<TransactionRequest>(example)
                }
                ToolName::OpenTable => parses::<OpenTableRequest>(example),
                ToolName::ExecuteAndShow => parses::<ExecuteAndShowRequest>(example),
                ToolName::AddConnection => parses::<AddConnectionRequest>(example),
                ToolName::DuplicateConnection => parses::<DuplicateConnectionRequest>(example),
                ToolName::RemoveConnection => parses::<ConnectionRequest>(example),
                ToolName::UpdateConnection => parses::<UpdateConnectionRequest>(example),
                ToolName::ListProcesses => parses::<ListProcessesRequest>(example),
                ToolName::KillProcess => parses::<KillProcessRequest>(example),
                ToolName::ServerStats => parses::<ConnectionRequest>(example),
                ToolName::GetDdl => parses::<GetDdlRequest>(example),
                ToolName::ObjectDependencies => parses::<ObjectDependenciesRequest>(example),
                ToolName::QueryHistory => parses::<QueryHistoryRequest>(example),
                ToolName::ListSnippets => parses::<ListSnippetsRequest>(example),
                ToolName::GetSnippet => parses::<GetSnippetRequest>(example),
                ToolName::ListDashboards => parses::<ListDashboardsRequest>(example),
                ToolName::GetDashboard => parses::<GetDashboardRequest>(example),
                ToolName::GenerateCode => parses::<GenerateCodeRequest>(example),
                ToolName::GetAgentSettings => parses::<GetAgentSettingsRequest>(example),
                ToolName::UpdateAgentSettings => parses::<UpdateAgentSettingsRequest>(example),
            }
        }
    }

    #[test]
    fn schemas_reject_unknown_fields_missing_fields_and_wrong_types() {
        for spec in tool_specs() {
            let mut with_extra = spec.example.clone();
            with_extra["surprise"] = json!(1);
            let error = validate_request(&spec.input_schema, &with_extra).unwrap_err();
            assert!(
                error.contains("unknown field `surprise`"),
                "{}: {error}",
                spec.name
            );
            for required in spec.input_schema["required"].as_array().unwrap() {
                let name = required.as_str().unwrap();
                let mut without = spec.example.clone();
                without.as_object_mut().unwrap().remove(name);
                let error = validate_request(&spec.input_schema, &without).unwrap_err();
                assert!(
                    error.contains("missing required field"),
                    "{}: {error}",
                    spec.name
                );
            }
            // An optional property may be left out, or sent as null.
            for name in spec.input_schema["properties"].as_object().unwrap().keys() {
                let required = spec.input_schema["required"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r == name);
                if !required && spec.example.get(name).is_some() {
                    let mut without = spec.example.clone();
                    without.as_object_mut().unwrap().remove(name);
                    validate_request(&spec.input_schema, &without).unwrap();
                    // An explicit null from a client means "not given".
                    without[name] = Value::Null;
                    validate_request(&spec.input_schema, &without).unwrap();
                    // ... but the strict form (outputs) does not accept it.
                    assert!(
                        validate(&spec.input_schema, &without).is_err(),
                        "{}: an explicit null for `{name}` passes the strict form",
                        spec.name
                    );
                }
            }
            assert!(validate_request(&spec.input_schema, &json!("text")).is_err());
        }
        let execute = spec(ToolName::ExecuteQuery);
        assert!(validate_request(
            &execute.input_schema,
            &json!({"connection_id": "c", "statement": "s", "database": 5})
        )
        .is_err());
        assert!(validate_request(
            &execute.input_schema,
            &json!({"connection_id": null, "statement": "s"})
        )
        .is_err());
        assert!(validate_request(&execute.input_schema, &json!({"connection_id": "c", "statement": "s", "database": "d", "row_limit": 5, "dangerous": true})).is_ok());
        assert!(validate_request(
            &execute.input_schema,
            &json!({"connection_id": "c", "statement": 5})
        )
        .is_err());
        assert!(validate_request(
            &execute.input_schema,
            &json!({"connection_id": "c", "statement": "x", "row_limit": 1.5})
        )
        .is_err());
        assert!(validate_request(
            &execute.input_schema,
            &json!({"connection_id": "c", "statement": "x", "dangerous": "yes"})
        )
        .is_err());
    }

    #[test]
    fn request_types_agree_with_their_schemas() {
        // A fully populated request serialises to exactly the schema's properties.
        let requests: Vec<(ToolName, Value)> = vec![
            (
                ToolName::ListNamespaces,
                serde_json::to_value(ListNamespacesRequest {
                    connection_id: "c".into(),
                    database: Some("d".into()),
                    cursor: Some("1".into()),
                    limit: Some(5),
                })
                .unwrap(),
            ),
            (
                ToolName::ListTables,
                serde_json::to_value(ListTablesRequest {
                    connection_id: "c".into(),
                    database: Some("d".into()),
                    schema: Some("s".into()),
                    filter: Some("f".into()),
                    cursor: Some("1".into()),
                    limit: Some(5),
                })
                .unwrap(),
            ),
            (
                ToolName::DescribeTable,
                serde_json::to_value(DescribeTableRequest {
                    connection_id: "c".into(),
                    table: "t".into(),
                    database: Some("d".into()),
                    schema: Some("s".into()),
                })
                .unwrap(),
            ),
            (
                ToolName::GetSchemaContext,
                serde_json::to_value(GetSchemaContextRequest {
                    connection_id: "c".into(),
                    database: Some("d".into()),
                    schema: Some("s".into()),
                    budget: Some(10),
                    tables: Some(vec!["t".into()]),
                    max_tables: Some(5),
                })
                .unwrap(),
            ),
            (
                ToolName::SearchSchema,
                serde_json::to_value(SearchSchemaRequest {
                    connection_id: "c".into(),
                    keyword: "k".into(),
                    database: Some("d".into()),
                    schema: Some("s".into()),
                    tables: Some(vec!["t".into()]),
                    limit: Some(5),
                })
                .unwrap(),
            ),
            (
                ToolName::ExecuteQuery,
                serde_json::to_value(ExecuteQueryRequest {
                    connection_id: "c".into(),
                    statement: "s".into(),
                    database: Some("d".into()),
                    row_limit: Some(1),
                    next_token: Some("t".into()),
                    dangerous: Some(true),
                    transaction_id: Some("tx-1".into()),
                    lock_timeout_secs: Some(5),
                    timeout_secs: Some(60),
                    cell_char_offset: Some(2),
                    cell_char_limit: Some(3),
                })
                .unwrap(),
            ),
            (
                ToolName::ExecuteBatch,
                serde_json::to_value(ExecuteBatchRequest {
                    connection_id: "c".into(),
                    script: "s".into(),
                    database: Some("d".into()),
                    row_limit: Some(1),
                    continue_on_error: Some(false),
                    use_transaction: Some(false),
                    transaction_id: Some("tx-1".into()),
                    lock_timeout_secs: Some(5),
                    timeout_secs: Some(60),
                    cell_char_offset: Some(2),
                    cell_char_limit: Some(3),
                })
                .unwrap(),
            ),
            (
                ToolName::ExplainQuery,
                serde_json::to_value(ExplainQueryRequest {
                    connection_id: "c".into(),
                    statement: "s".into(),
                    database: Some("d".into()),
                    timeout_secs: Some(60),
                })
                .unwrap(),
            ),
            (
                ToolName::ListRoutines,
                serde_json::to_value(ListRoutinesRequest {
                    connection_id: "c".into(),
                    kind: RoutineKind::Function,
                    database: Some("d".into()),
                    schema: Some("s".into()),
                    filter: Some("f".into()),
                    cursor: Some("1".into()),
                    limit: Some(5),
                })
                .unwrap(),
            ),
            (
                ToolName::GetRoutineSource,
                serde_json::to_value(GetRoutineSourceRequest {
                    connection_id: "c".into(),
                    reference: Some(SchemaObjectRef {
                        database: Some("d".into()),
                        schema: Some("s".into()),
                        kind: SchemaObjectKind::Trigger,
                        name: "n".into(),
                        arguments: Some("integer".into()),
                        table: Some("t".into()),
                        identity: Some("23".into()),
                    }),
                    kind: Some(RoutineKind::Trigger),
                    name: Some("n".into()),
                    database: Some("d".into()),
                    schema: Some("s".into()),
                    arguments: Some("integer".into()),
                    table: Some("t".into()),
                })
                .unwrap(),
            ),
            (
                ToolName::ExecuteRedisCommand,
                serde_json::to_value(ExecuteRedisCommandRequest {
                    connection_id: "c".into(),
                    command: "x".into(),
                    database: Some("0".into()),
                    row_limit: Some(1),
                    dangerous: Some(true),
                })
                .unwrap(),
            ),
            (
                ToolName::MongoFind,
                serde_json::to_value(MongoFindRequest {
                    connection_id: "c".into(),
                    database: "shop".into(),
                    collection: "orders".into(),
                    filter: Some(Map::new()),
                    projection: Some(Map::new()),
                    sort: Some(Map::new()),
                    skip: Some(1),
                    limit: Some(1),
                })
                .unwrap(),
            ),
            (
                ToolName::MongoAggregate,
                serde_json::to_value(MongoAggregateRequest {
                    connection_id: "c".into(),
                    database: "shop".into(),
                    collection: "orders".into(),
                    pipeline: vec![Map::new()],
                    limit: Some(1),
                })
                .unwrap(),
            ),
            (
                ToolName::MongoGridfsList,
                serde_json::to_value(MongoGridfsListRequest {
                    connection_id: "c".into(),
                    database: "shop".into(),
                    bucket: Some("fs".into()),
                    name: Some("a".into()),
                    sort: Some("size".into()),
                    descending: Some(true),
                    skip: Some(0),
                    limit: Some(1),
                })
                .unwrap(),
            ),
            (
                ToolName::MongoCount,
                serde_json::to_value(MongoCountRequest {
                    connection_id: "c".into(),
                    database: "shop".into(),
                    collection: "orders".into(),
                    filter: Some(Map::new()),
                })
                .unwrap(),
            ),
            (
                ToolName::MongoInsert,
                serde_json::to_value(MongoInsertRequest {
                    connection_id: "c".into(),
                    database: "shop".into(),
                    collection: "items".into(),
                    documents: vec![Map::new()],
                })
                .unwrap(),
            ),
            (
                ToolName::MongoUpdate,
                serde_json::to_value(MongoUpdateRequest {
                    connection_id: "c".into(),
                    database: "shop".into(),
                    collection: "orders".into(),
                    filter: Map::new(),
                    update: Some(Map::new()),
                    pipeline: Some(vec![Map::new()]),
                    many: Some(true),
                    upsert: Some(true),
                    allow_all: Some(true),
                })
                .unwrap(),
            ),
            (
                ToolName::MongoDelete,
                serde_json::to_value(MongoDeleteRequest {
                    connection_id: "c".into(),
                    database: "shop".into(),
                    collection: "orders".into(),
                    filter: Map::new(),
                    many: Some(true),
                    allow_all: Some(true),
                })
                .unwrap(),
            ),
            (
                ToolName::NatsRead,
                serde_json::to_value(NatsReadRequest {
                    connection_id: "c".into(),
                    kind: "messages".into(),
                    name: Some("orders".into()),
                    subject: Some("orders.*".into()),
                    key: Some("k".into()),
                    start: Some("seq".into()),
                    seq: Some(1),
                    time: Some("2024-05-01T12:00:00Z".into()),
                    before_seq: Some(9),
                    include_deleted: Some(true),
                    after_seq: Some(2),
                    limit: Some(1),
                })
                .unwrap(),
            ),
            (
                ToolName::NatsWrite,
                serde_json::to_value(NatsWriteRequest {
                    connection_id: "c".into(),
                    kind: "publish".into(),
                    name: Some("orders".into()),
                    subject: Some("orders.new".into()),
                    key: Some("k".into()),
                    data: Some("{}".into()),
                    headers: Some(Map::new()),
                    seq: Some(1),
                    keep: Some(1),
                    revision: Some(1),
                    item: Some("x".into()),
                    config: Some(Map::new()),
                    jetstream: Some(true),
                    dangerous: Some(true),
                })
                .unwrap(),
            ),
            (
                ToolName::GetDdl,
                serde_json::to_value(GetDdlRequest {
                    connection_id: "c".into(),
                    name: "n".into(),
                    kind: Some(DdlKind::Index),
                    database: Some("d".into()),
                    schema: Some("s".into()),
                    table: Some("t".into()),
                    arguments: Some("integer".into()),
                })
                .unwrap(),
            ),
            (
                ToolName::ObjectDependencies,
                serde_json::to_value(ObjectDependenciesRequest {
                    connection_id: "c".into(),
                    name: "n".into(),
                    database: Some("d".into()),
                    schema: Some("s".into()),
                    column: Some("col".into()),
                    min_grade: Some(crate::dependencies::Grade::Likely),
                })
                .unwrap(),
            ),
            (
                ToolName::QueryHistory,
                serde_json::to_value(QueryHistoryRequest {
                    connection_id: Some("c".into()),
                    text: Some("t".into()),
                    database: Some("d".into()),
                    kind: Some("query".into()),
                    status: Some("ok".into()),
                    since: Some("2026-12-01".into()),
                    until: Some("2026-12-02".into()),
                    limit: Some(5),
                })
                .unwrap(),
            ),
            (
                ToolName::ListSnippets,
                serde_json::to_value(ListSnippetsRequest { text: Some("t".into()), limit: Some(5) }).unwrap(),
            ),
            (
                ToolName::GetSnippet,
                serde_json::to_value(GetSnippetRequest { snippet: "s".into() }).unwrap(),
            ),
            (
                ToolName::ListDashboards,
                serde_json::to_value(ListDashboardsRequest { text: Some("t".into()), limit: Some(5) }).unwrap(),
            ),
            (
                ToolName::GetDashboard,
                serde_json::to_value(GetDashboardRequest { dashboard: "d".into() }).unwrap(),
            ),
            (
                ToolName::GenerateCode,
                serde_json::to_value(GenerateCodeRequest {
                    connection_id: "c".into(),
                    table: "t".into(),
                    language: crate::codegen::Language::CSharp,
                    naming: Some(crate::codegen::Naming::AsIs),
                    database: Some("d".into()),
                    schema: Some("s".into()),
                })
                .unwrap(),
            ),
        ];
        for (tool, request) in requests {
            let spec = spec(tool);
            validate_request(&spec.input_schema, &request)
                .unwrap_or_else(|e| panic!("{}: {e}", spec.name));
            let mut have: Vec<&String> = request.as_object().unwrap().keys().collect();
            // `session_id` is read from the arguments by the layer, not by the typed requests.
            let mut want: Vec<&String> = spec.input_schema["properties"]
                .as_object()
                .unwrap()
                .keys()
                .filter(|name| name.as_str() != "session_id")
                .collect();
            have.sort();
            want.sort();
            assert_eq!(have, want, "{}", spec.name);
        }
    }
}
