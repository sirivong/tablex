//! `object_dependencies`: what a table, view or column uses, what uses it, and which columns
//! elsewhere share its name, graded **certain**, **likely** or **possible** as the app's
//! Dependencies dialog grades them. Pure text and parsing; nothing here talks to a server.
//!
//! * `queries`: the catalog reads per dialect, each answering rows of `direction, kind, schema,
//!   name, how, text`;
//! * the model (`Item`, `Grade`), how the rows and the table's own description (foreign keys in and
//!   out, triggers) become items, and the text search the grading rests on;
//! * `mongo_items`: a MongoDB view's source collection and the `$lookup` of its pipeline.
//!
//! The grade is how much is known: a foreign key or a row of the server's dependency catalog
//! (`pg_depend`, `VIEW_TABLE_USAGE`, `sys.sql_expression_dependencies`, `ALL_DEPENDENCIES`, a
//! trigger's own table) is **certain**; a definition that names the object with its schema, or that
//! names a column of a table the catalog says it depends on, is **likely**; a definition that holds
//! the bare name as a word, and a column of the same name elsewhere, are **possible**.
//!
//! **Drift risk.** The statements and the grading are the ones of the app's Dependencies dialog
//! (`apps/tablex-gpui/src/dependencies`), which cannot be linked from here (it is built on the app's
//! own connection kinds and SQL dialect types). A test in the app compares both lists of
//! statements per dialect, so a change to one fails until the other follows. The history of
//! statements the dialog also searches is `query_history`'s, a separate tool.

use crate::error::AgentError;
use crate::ports::ConnectionKind;
use crate::processes::literal_of;
use engine_driver_api::sql::{TableForeignKey, TableProperties};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// How sure the answer is. Ordered from the surest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Grade {
    Certain,
    Likely,
    Possible,
}

/// Where an item stands to the subject.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    /// The subject uses it (the tables a view reads, the tables a foreign key points at).
    Uses,
    /// It uses the subject (a view, a routine, a trigger, a table with a foreign key to it).
    UsedBy,
    /// Not a dependency: a column of the same name in another table.
    Related,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    ForeignKey,
    Table,
    View,
    MaterializedView,
    Routine,
    Trigger,
    Column,
    /// A MongoDB collection.
    Collection,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub direction: Direction,
    pub kind: Kind,
    pub grade: Grade,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub schema: String,
    pub name: String,
    /// What a person reads after the name: the columns of a foreign key, the column of the same name.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

/// What the dependencies are asked of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subject {
    pub kind: ConnectionKind,
    /// The namespace the server's catalog names it by: the schema (PostgreSQL, SQL Server, Oracle,
    /// Db2, DuckDB, Trino; SQLite's `main`; none for Firebird, which has no schemas), the database for MySQL, MariaDB and ClickHouse.
    pub place: String,
    pub name: String,
    pub is_view: bool,
    /// A column of the object: the lineage of that column.
    pub column: Option<String>,
}

/// Whether the catalog names a table by its database (and not by a schema of the database).
pub fn names_by_database(kind: ConnectionKind) -> bool {
    matches!(kind, ConnectionKind::MySql | ConnectionKind::MariaDb | ConnectionKind::ClickHouse)
}

/// What a failed read leaves the answer without.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gap {
    /// The server's dependency catalog: definitions are searched as text instead.
    CatalogViews,
    /// The columns of the same name in other tables.
    SameName,
}

impl Gap {
    pub const fn lost(self) -> &'static str {
        match self {
            Self::CatalogViews => "the server's dependency catalog could not be read: definitions were searched as text instead (fewer certain items)",
            Self::SameName => "the columns of the same name in other tables could not be read",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    pub sql: String,
    /// A failure of this read fails the whole answer; else it is noted as a [`Gap`] and the rest is shown.
    pub gap: Option<Gap>,
}

fn required(sql: String) -> Query {
    Query { sql, gap: None }
}

fn optional(sql: String, gap: Gap) -> Query {
    Query { sql, gap: Some(gap) }
}

/// The most rows a statement keeps.
const LIMIT: u32 = 500;

fn double_quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Every statement that answers `subject`, in the order they run. A name that cannot be put in a
/// string literal safely (a quote, a backslash, a control character) is refused.
pub fn queries(subject: &Subject) -> Result<Vec<Query>, AgentError> {
    let literal = |text: &str| literal_of(subject.kind, text);
    let (place, name) = (literal(&subject.place)?, literal(&subject.name)?);
    let like = literal(&format!("%{}%", subject.name))?;
    let column = subject.column.as_deref().map(literal).transpose()?;
    let column_like = subject.column.as_deref().map(|column| literal(&format!("%{column}%"))).transpose()?;
    let mut out = match subject.kind {
        ConnectionKind::PostgreSql => postgres(subject, &like, column.as_deref(), column_like.as_deref()),
        ConnectionKind::MySql | ConnectionKind::MariaDb => mysql(subject, &place, &name, &like),
        ConnectionKind::Sqlite => sqlite(subject, &place, &name, &like),
        ConnectionKind::DuckDb => duckdb(subject, &place, &name, &like),
        ConnectionKind::ClickHouse => clickhouse(subject, &place, &name),
        ConnectionKind::Mssql => mssql(subject, &place, column.as_deref()),
        ConnectionKind::Oracle => oracle(subject, &place, &name),
        ConnectionKind::Db2 => db2(subject, &place, &name),
        ConnectionKind::Firebird => firebird(subject, &name),
        ConnectionKind::Trino => trino(subject, &place, &name, &like),
        // N/A: CQL records no dependencies between tables, views and routines (a materialized view and an index are in the
        // table's `describe_object`); neither do Elasticsearch and OpenSearch (an alias and a data stream are in the index's),
        // and DynamoDB has nothing that refers to a table.
        ConnectionKind::MongoDb | ConnectionKind::Redis | ConnectionKind::Cassandra | ConnectionKind::Elasticsearch | ConnectionKind::Kafka | ConnectionKind::Nats | ConnectionKind::Dynamodb => return Ok(Vec::new()),
    };
    if let Some(column) = &column {
        out.push(optional(same_name(subject.kind, &place, &name, column), Gap::SameName));
    }
    Ok(out)
}

fn postgres(subject: &Subject, like: &str, column: Option<&str>, column_like: Option<&str>) -> Vec<Query> {
    let target = literal_regclass(&subject.place, &subject.name);
    // The column's attribute number: a view that reads it has a dependency row on it.
    let column_filter = column.map_or(String::new(), |column| format!(" AND d.refobjsubid = (SELECT a.attnum FROM pg_attribute a WHERE a.attrelid = to_regclass({target}) AND a.attname = {column})"));
    let mut out = vec![required(format!(
        "SELECT DISTINCT 'used_by', CASE c.relkind WHEN 'm' THEN 'matview' ELSE 'view' END, n.nspname, c.relname, 'catalog', pg_get_viewdef(c.oid) \
         FROM pg_depend d JOIN pg_rewrite r ON r.oid = d.objid JOIN pg_class c ON c.oid = r.ev_class JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE d.classid = 'pg_rewrite'::regclass AND d.refclassid = 'pg_class'::regclass AND d.refobjid = to_regclass({target}) AND c.oid <> d.refobjid{column_filter} LIMIT {LIMIT}"
    ))];
    // Functions and procedures that name it in their body (a function's dependencies are not recorded).
    let column_like = column_like.map(|column_like| format!(" AND p.prosrc ILIKE {column_like}")).unwrap_or_default();
    out.push(required(format!(
        "SELECT 'used_by', 'routine', n.nspname, p.proname || '(' || pg_get_function_identity_arguments(p.oid) || ')', 'text', pg_get_functiondef(p.oid) \
         FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
         WHERE p.prokind IN ('f', 'p') AND n.nspname NOT IN ('pg_catalog', 'information_schema') AND p.prosrc ILIKE {like}{column_like} LIMIT {LIMIT}"
    )));
    if subject.is_view {
        out.push(required(format!(
            "SELECT DISTINCT 'uses', CASE c2.relkind WHEN 'v' THEN 'view' WHEN 'm' THEN 'matview' ELSE 'table' END, n2.nspname, c2.relname, 'catalog', '' \
             FROM pg_rewrite r JOIN pg_depend d ON d.objid = r.oid AND d.classid = 'pg_rewrite'::regclass AND d.refclassid = 'pg_class'::regclass \
             JOIN pg_class c2 ON c2.oid = d.refobjid JOIN pg_namespace n2 ON n2.oid = c2.relnamespace \
             WHERE r.ev_class = to_regclass({target}) AND c2.oid <> r.ev_class LIMIT {LIMIT}"
        )));
    }
    out
}

/// `'"public"."orders"'`: the quoted name as a string literal for `to_regclass`.
fn literal_regclass(schema: &str, name: &str) -> String {
    let qualified = if schema.is_empty() { double_quote(name) } else { format!("{}.{}", double_quote(schema), double_quote(name)) };
    format!("'{}'", qualified.replace('\'', "''"))
}

fn mysql(subject: &Subject, place: &str, name: &str, like: &str) -> Vec<Query> {
    let mut out = vec![
        optional(
            format!(
                "SELECT 'used_by', 'view', u.VIEW_SCHEMA, u.VIEW_NAME, 'catalog', COALESCE(v.VIEW_DEFINITION, '') \
                 FROM information_schema.VIEW_TABLE_USAGE u LEFT JOIN information_schema.VIEWS v ON v.TABLE_SCHEMA = u.VIEW_SCHEMA AND v.TABLE_NAME = u.VIEW_NAME \
                 WHERE u.TABLE_SCHEMA = {place} AND u.TABLE_NAME = {name} LIMIT {LIMIT}"
            ),
            Gap::CatalogViews,
        ),
        required(format!(
            "SELECT 'used_by', 'view', TABLE_SCHEMA, TABLE_NAME, 'text', COALESCE(VIEW_DEFINITION, '') FROM information_schema.VIEWS \
             WHERE VIEW_DEFINITION LIKE {like} AND NOT (TABLE_SCHEMA = {place} AND TABLE_NAME = {name}) LIMIT {LIMIT}"
        )),
        required(format!(
            "SELECT 'used_by', 'trigger', TRIGGER_SCHEMA, TRIGGER_NAME, CASE WHEN EVENT_OBJECT_SCHEMA = {place} AND EVENT_OBJECT_TABLE = {name} THEN 'catalog' ELSE 'text' END, COALESCE(ACTION_STATEMENT, '') \
             FROM information_schema.TRIGGERS WHERE (EVENT_OBJECT_SCHEMA = {place} AND EVENT_OBJECT_TABLE = {name}) OR ACTION_STATEMENT LIKE {like} LIMIT {LIMIT}"
        )),
        required(format!(
            "SELECT 'used_by', 'routine', ROUTINE_SCHEMA, ROUTINE_NAME, 'text', COALESCE(ROUTINE_DEFINITION, '') FROM information_schema.ROUTINES \
             WHERE ROUTINE_DEFINITION LIKE {like} LIMIT {LIMIT}"
        )),
    ];
    if subject.is_view {
        out.push(optional(
            format!("SELECT 'uses', 'table', TABLE_SCHEMA, TABLE_NAME, 'catalog', '' FROM information_schema.VIEW_TABLE_USAGE WHERE VIEW_SCHEMA = {place} AND VIEW_NAME = {name} LIMIT {LIMIT}"),
            Gap::CatalogViews,
        ));
        out.push(required(format!(
            "SELECT 'uses', CASE t.TABLE_TYPE WHEN 'VIEW' THEN 'view' ELSE 'table' END, t.TABLE_SCHEMA, t.TABLE_NAME, 'text', COALESCE(v.VIEW_DEFINITION, '') \
             FROM information_schema.VIEWS v JOIN information_schema.TABLES t ON t.TABLE_SCHEMA = v.TABLE_SCHEMA AND v.VIEW_DEFINITION LIKE CONCAT('%', t.TABLE_NAME, '%') \
             WHERE v.TABLE_SCHEMA = {place} AND v.TABLE_NAME = {name} AND t.TABLE_NAME <> {name} LIMIT {LIMIT}"
        )));
    }
    out
}

/// SQLite's one catalog, `sqlite_master`, holds the SQL of every view and trigger: a trigger on the table is certain, the rest is text.
fn sqlite(subject: &Subject, place: &str, name: &str, like: &str) -> Vec<Query> {
    let master = if subject.place.is_empty() { "sqlite_master".to_owned() } else { format!("{}.sqlite_master", double_quote(&subject.place)) };
    let mut out = vec![required(format!(
        "SELECT 'used_by', CASE type WHEN 'view' THEN 'view' ELSE 'trigger' END, {place}, name, CASE WHEN type = 'trigger' AND tbl_name = {name} THEN 'catalog' ELSE 'text' END, COALESCE(sql, '') \
         FROM {master} WHERE type IN ('view', 'trigger') AND name <> {name} AND (tbl_name = {name} OR sql LIKE {like}) LIMIT {LIMIT}"
    ))];
    if subject.is_view {
        out.push(required(format!(
            "SELECT 'uses', CASE m.type WHEN 'view' THEN 'view' ELSE 'table' END, {place}, m.name, 'text', COALESCE(v.sql, '') \
             FROM {master} v JOIN {master} m ON m.type IN ('table', 'view') AND m.name <> v.name AND v.sql LIKE '%' || m.name || '%' \
             WHERE v.type = 'view' AND v.name = {name} LIMIT {LIMIT}"
        )));
    }
    out
}

fn duckdb(subject: &Subject, place: &str, name: &str, like: &str) -> Vec<Query> {
    let mut out = vec![required(format!(
        "SELECT 'used_by', 'view', schema_name, view_name, 'text', COALESCE(sql, '') FROM duckdb_views() \
         WHERE NOT internal AND sql ILIKE {like} AND NOT (schema_name = {place} AND view_name = {name}) LIMIT {LIMIT}"
    ))];
    if subject.is_view {
        out.push(required(format!(
            "SELECT 'uses', 'table', t.schema_name, t.table_name, 'text', COALESCE(v.sql, '') FROM duckdb_views() v JOIN duckdb_tables() t ON v.sql ILIKE '%' || t.table_name || '%' \
             WHERE v.schema_name = {place} AND v.view_name = {name} AND NOT t.internal LIMIT {LIMIT}"
        )));
        out.push(required(format!(
            "SELECT 'uses', 'view', v2.schema_name, v2.view_name, 'text', COALESCE(v.sql, '') FROM duckdb_views() v JOIN duckdb_views() v2 ON v.sql ILIKE '%' || v2.view_name || '%' \
             AND NOT (v2.schema_name = v.schema_name AND v2.view_name = v.view_name) WHERE v.schema_name = {place} AND v.view_name = {name} AND NOT v2.internal LIMIT {LIMIT}"
        )));
    }
    out
}

fn clickhouse(subject: &Subject, place: &str, name: &str) -> Vec<Query> {
    let mut out = vec![
        optional(
            format!(
                "SELECT 'used_by', 'view', dep_db, dep_table, 'catalog', '' FROM system.tables ARRAY JOIN dependencies_database AS dep_db, dependencies_table AS dep_table \
                 WHERE database = {place} AND name = {name} LIMIT {LIMIT}"
            ),
            Gap::CatalogViews,
        ),
        required(format!(
            "SELECT 'used_by', if(engine = 'MaterializedView', 'matview', 'view'), database, name, 'text', create_table_query FROM system.tables \
             WHERE engine IN ('View', 'MaterializedView', 'LiveView', 'WindowView') AND positionCaseInsensitive(create_table_query, {name}) > 0 AND NOT (database = {place} AND name = {name}) LIMIT {LIMIT}"
        )),
    ];
    if subject.is_view {
        out.push(optional(
            format!(
                "SELECT 'uses', 'table', database, name, 'catalog', '' FROM system.tables ARRAY JOIN dependencies_database AS dep_db, dependencies_table AS dep_table \
                 WHERE dep_db = {place} AND dep_table = {name} LIMIT {LIMIT}"
            ),
            Gap::CatalogViews,
        ));
        out.push(required(format!(
            "SELECT 'uses', if(t.engine LIKE '%View', 'view', 'table'), t.database, t.name, 'text', v.create_table_query FROM system.tables v INNER JOIN system.tables t ON t.database = v.database \
             WHERE v.database = {place} AND v.name = {name} AND t.name != v.name AND positionCaseInsensitive(v.create_table_query, t.name) > 0 LIMIT {LIMIT}"
        )));
    }
    out
}

/// `[schema].[name]` as a string literal for `OBJECT_ID`.
fn bracketed(subject: &Subject) -> String {
    let bracket = |part: &str| format!("[{}]", part.replace(']', "]]"));
    let qualified = if subject.place.is_empty() { bracket(&subject.name) } else { format!("{}.{}", bracket(&subject.place), bracket(&subject.name)) };
    format!("N'{}'", qualified.replace('\'', "''"))
}

fn mssql(subject: &Subject, place: &str, column: Option<&str>) -> Vec<Query> {
    let object = format!("OBJECT_ID({})", bracketed(subject));
    // The server records a column only for a schema-bound object (`referenced_minor_id` is 0 for the table as a whole): the text of what
    // depends on the table then says whether it names the column.
    let column_filter = column.map_or(String::new(), |column| format!(" AND d.referenced_minor_id IN (0, COLUMNPROPERTY({object}, {column}, 'ColumnId'))"));
    let mut out = vec![
        required(format!(
            "SELECT DISTINCT TOP {LIMIT} 'used_by', CASE o.type WHEN 'V' THEN 'view' WHEN 'TR' THEN 'trigger' ELSE 'routine' END, SCHEMA_NAME(o.schema_id), o.name, 'catalog', ISNULL(OBJECT_DEFINITION(o.object_id), '') \
             FROM sys.sql_expression_dependencies d JOIN sys.objects o ON o.object_id = d.referencing_id WHERE d.referenced_id = {object}{column_filter}"
        )),
        required(format!(
            "SELECT TOP {LIMIT} 'used_by', 'trigger', SCHEMA_NAME(o.schema_id), t.name, 'catalog', ISNULL(OBJECT_DEFINITION(t.object_id), '') \
             FROM sys.triggers t JOIN sys.objects o ON o.object_id = t.object_id WHERE t.parent_id = {object}"
        )),
    ];
    if subject.is_view {
        out.push(required(format!(
            "SELECT DISTINCT TOP {LIMIT} 'uses', CASE o.type WHEN 'V' THEN 'view' WHEN 'U' THEN 'table' ELSE 'routine' END, ISNULL(d.referenced_schema_name, {place}), d.referenced_entity_name, 'catalog', '' \
             FROM sys.sql_expression_dependencies d LEFT JOIN sys.objects o ON o.object_id = d.referenced_id WHERE d.referencing_id = {object} AND d.referenced_entity_name IS NOT NULL"
        )));
    }
    out
}

fn oracle(subject: &Subject, place: &str, name: &str) -> Vec<Query> {
    let mut out = vec![
        required(format!(
            "SELECT 'used_by', CASE type WHEN 'VIEW' THEN 'view' WHEN 'MATERIALIZED VIEW' THEN 'matview' WHEN 'TRIGGER' THEN 'trigger' ELSE 'routine' END, owner, name, 'catalog', '' \
             FROM all_dependencies WHERE referenced_owner = {place} AND referenced_name = {name} AND type <> 'SYNONYM' AND ROWNUM <= {LIMIT}"
        )),
        required(format!("SELECT 'used_by', 'trigger', owner, trigger_name, 'catalog', '' FROM all_triggers WHERE table_owner = {place} AND table_name = {name} AND ROWNUM <= {LIMIT}")),
    ];
    if subject.is_view {
        out.push(required(format!(
            "SELECT 'uses', CASE referenced_type WHEN 'VIEW' THEN 'view' WHEN 'MATERIALIZED VIEW' THEN 'matview' WHEN 'TABLE' THEN 'table' ELSE 'routine' END, referenced_owner, referenced_name, 'catalog', '' \
             FROM all_dependencies WHERE owner = {place} AND name = {name} AND referenced_type IN ('TABLE', 'VIEW', 'MATERIALIZED VIEW') AND ROWNUM <= {LIMIT}"
        )));
    }
    out
}

/// Db2 records what a view, a materialized query table or a routine reads in `SYSCAT.TABDEP` and
/// `SYSCAT.ROUTINEDEP`, and a table's triggers in `SYSCAT.TRIGGERS`.
fn db2(subject: &Subject, place: &str, name: &str) -> Vec<Query> {
    let mut out = vec![
        required(format!(
            "SELECT 'used_by', CASE dtype WHEN 'V' THEN 'view' WHEN 'S' THEN 'matview' ELSE 'routine' END, tabschema, tabname, 'catalog', '' \
             FROM syscat.tabdep WHERE bschema = {place} AND bname = {name} FETCH FIRST {LIMIT} ROWS ONLY"
        )),
        required(format!(
            "SELECT 'used_by', 'routine', routineschema, specificname, 'catalog', '' \
             FROM syscat.routinedep WHERE bschema = {place} AND bname = {name} FETCH FIRST {LIMIT} ROWS ONLY"
        )),
        required(format!("SELECT 'used_by', 'trigger', trigschema, trigname, 'catalog', '' FROM syscat.triggers WHERE tabschema = {place} AND tabname = {name} FETCH FIRST {LIMIT} ROWS ONLY")),
    ];
    if subject.is_view {
        out.push(required(format!(
            "SELECT 'uses', CASE btype WHEN 'V' THEN 'view' WHEN 'S' THEN 'matview' WHEN 'T' THEN 'table' ELSE 'routine' END, bschema, bname, 'catalog', '' \
             FROM syscat.tabdep WHERE tabschema = {place} AND tabname = {name} AND btype IN ('T', 'V', 'S') FETCH FIRST {LIMIT} ROWS ONLY"
        )));
    }
    out
}

/// Firebird records what a view, a procedure, a function or a package reads in `RDB$DEPENDENCIES` (a table or view is
/// type 0 or 1 there, whichever of them it is: `RDB$RELATIONS` says), and a table's triggers in `RDB$TRIGGERS`. Names are
/// `CHAR`, so they are trimmed; there is no schema.
fn firebird(subject: &Subject, name: &str) -> Vec<Query> {
    let mut out = vec![
        required(format!(
            // A `CASE` of literals is typed CHAR of the longest one, so its answer is trimmed.
            "SELECT DISTINCT 'used_by', TRIM(CASE WHEN d.RDB$DEPENDENT_TYPE = 1 THEN 'view' ELSE 'routine' END), '', TRIM(d.RDB$DEPENDENT_NAME), 'catalog', '' \
             FROM RDB$DEPENDENCIES d WHERE d.RDB$DEPENDED_ON_NAME = {name} AND d.RDB$DEPENDED_ON_TYPE IN (0, 1) AND d.RDB$DEPENDENT_TYPE IN (1, 5, 18) \
             AND d.RDB$DEPENDENT_NAME <> {name} FETCH FIRST {LIMIT} ROWS ONLY"
        )),
        required(format!(
            "SELECT 'used_by', 'trigger', '', TRIM(RDB$TRIGGER_NAME), 'catalog', '' FROM RDB$TRIGGERS WHERE RDB$RELATION_NAME = {name} \
             AND COALESCE(RDB$SYSTEM_FLAG, 0) = 0 FETCH FIRST {LIMIT} ROWS ONLY"
        )),
    ];
    if subject.is_view {
        out.push(required(format!(
            "SELECT DISTINCT 'uses', TRIM(CASE WHEN d.RDB$DEPENDED_ON_TYPE = 5 THEN 'routine' WHEN r.RDB$VIEW_BLR IS NOT NULL THEN 'view' ELSE 'table' END), '', \
             TRIM(d.RDB$DEPENDED_ON_NAME), 'catalog', '' FROM RDB$DEPENDENCIES d LEFT JOIN RDB$RELATIONS r ON r.RDB$RELATION_NAME = d.RDB$DEPENDED_ON_NAME \
             WHERE d.RDB$DEPENDENT_NAME = {name} AND d.RDB$DEPENDENT_TYPE = 1 AND d.RDB$DEPENDED_ON_TYPE IN (0, 1, 5) \
             AND d.RDB$DEPENDED_ON_NAME <> {name} FETCH FIRST {LIMIT} ROWS ONLY"
        )));
    }
    out
}

/// Trino records no dependencies: what reads the table is found by the text of the views of the catalog the statement runs in
/// (`information_schema.views`), which is as far as a name goes (a view in another catalog is not seen).
fn trino(subject: &Subject, place: &str, name: &str, like: &str) -> Vec<Query> {
    let mut out = vec![required(format!(
        "SELECT 'used_by', 'view', table_schema, table_name, 'text', COALESCE(view_definition, '') FROM information_schema.views \
         WHERE lower(view_definition) LIKE lower({like}) AND NOT (table_schema = {place} AND table_name = {name}) LIMIT {LIMIT}"
    ))];
    if subject.is_view {
        out.push(required(format!(
            "SELECT 'uses', CASE t.table_type WHEN 'VIEW' THEN 'view' ELSE 'table' END, t.table_schema, t.table_name, 'text', COALESCE(v.view_definition, '') \
             FROM information_schema.views v JOIN information_schema.tables t ON t.table_schema <> 'information_schema' \
             AND lower(v.view_definition) LIKE '%' || lower(t.table_name) || '%' \
             WHERE v.table_schema = {place} AND v.table_name = {name} AND NOT (t.table_schema = v.table_schema AND t.table_name = v.table_name) LIMIT {LIMIT}"
        )));
    }
    out
}

/// Columns of the same name in other tables: only the name is the same.
fn same_name(kind: ConnectionKind, place: &str, name: &str, column: &str) -> String {
    match kind {
        ConnectionKind::PostgreSql | ConnectionKind::DuckDb => format!(
            "SELECT 'related', 'column', table_schema, table_name, 'name', column_name FROM information_schema.columns \
             WHERE column_name = {column} AND NOT (table_schema = {place} AND table_name = {name}) AND table_schema NOT IN ('pg_catalog', 'information_schema') LIMIT {LIMIT}"
        ),
        ConnectionKind::MySql | ConnectionKind::MariaDb => format!(
            "SELECT 'related', 'column', TABLE_SCHEMA, TABLE_NAME, 'name', COLUMN_NAME FROM information_schema.COLUMNS \
             WHERE COLUMN_NAME = {column} AND NOT (TABLE_SCHEMA = {place} AND TABLE_NAME = {name}) AND TABLE_SCHEMA NOT IN ('mysql', 'sys', 'information_schema', 'performance_schema') LIMIT {LIMIT}"
        ),
        ConnectionKind::Sqlite => format!(
            "SELECT 'related', 'column', {place}, m.name, 'name', p.name FROM sqlite_master m, pragma_table_info(m.name) p \
             WHERE m.type = 'table' AND p.name = {column} COLLATE NOCASE AND m.name <> {name} LIMIT {LIMIT}"
        ),
        ConnectionKind::ClickHouse => format!(
            "SELECT 'related', 'column', database, table, 'name', name FROM system.columns \
             WHERE name = {column} AND NOT (database = {place} AND table = {name}) AND database NOT IN ('system', 'information_schema', 'INFORMATION_SCHEMA') LIMIT {LIMIT}"
        ),
        ConnectionKind::Mssql => format!(
            "SELECT TOP {LIMIT} 'related', 'column', TABLE_SCHEMA, TABLE_NAME, 'name', COLUMN_NAME FROM INFORMATION_SCHEMA.COLUMNS \
             WHERE COLUMN_NAME = {column} AND NOT (TABLE_SCHEMA = {place} AND TABLE_NAME = {name})"
        ),
        ConnectionKind::Oracle => format!(
            "SELECT 'related', 'column', owner, table_name, 'name', column_name FROM all_tab_columns \
             WHERE column_name = {column} AND NOT (owner = {place} AND table_name = {name}) AND owner NOT IN ('SYS', 'SYSTEM') AND ROWNUM <= {LIMIT}"
        ),
        ConnectionKind::Db2 => format!(
            "SELECT 'related', 'column', tabschema, tabname, 'name', colname FROM syscat.columns \
             WHERE colname = {column} AND NOT (tabschema = {place} AND tabname = {name}) AND tabschema NOT LIKE 'SYS%' FETCH FIRST {LIMIT} ROWS ONLY"
        ),
        ConnectionKind::Trino => format!(
            "SELECT 'related', 'column', table_schema, table_name, 'name', column_name FROM information_schema.columns \
             WHERE column_name = {column} AND NOT (table_schema = {place} AND table_name = {name}) AND table_schema <> 'information_schema' LIMIT {LIMIT}"
        ),
        ConnectionKind::Firebird => format!(
            "SELECT DISTINCT 'related', 'column', '', TRIM(f.RDB$RELATION_NAME), 'name', TRIM(f.RDB$FIELD_NAME) FROM RDB$RELATION_FIELDS f \
             JOIN RDB$RELATIONS r ON r.RDB$RELATION_NAME = f.RDB$RELATION_NAME WHERE f.RDB$FIELD_NAME = {column} AND f.RDB$RELATION_NAME <> {name} \
             AND COALESCE(r.RDB$SYSTEM_FLAG, 0) = 0 FETCH FIRST {LIMIT} ROWS ONLY"
        ),
        ConnectionKind::MongoDb | ConnectionKind::Redis | ConnectionKind::Cassandra | ConnectionKind::Elasticsearch | ConnectionKind::Kafka | ConnectionKind::Nats | ConnectionKind::Dynamodb => String::new(),
    }
}

// ------------------------------------------------------------------------------------ grading

/// Whether `c` can be part of a name (so a name is a word of a text only between others).
fn is_name_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$' || c == '#'
}

/// Where `word` is a whole word of `text` (case-insensitive; a quote, a bracket or a dot is not part of a word): the byte offsets of each.
fn word_positions(text: &str, word: &str) -> Vec<usize> {
    if word.is_empty() {
        return Vec::new();
    }
    let (text, word) = (text.to_lowercase(), word.to_lowercase());
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(at) = text[from..].find(&word) {
        let start = from + at;
        let end = start + word.len();
        let before = text[..start].chars().next_back().is_none_or(|c| !is_name_char(c));
        let after = text[end..].chars().next().is_none_or(|c| !is_name_char(c));
        if before && after {
            found.push(start);
        }
        from = start + text[start..].chars().next().map_or(1, char::len_utf8);
    }
    found
}

/// Whether `word` is a whole word of `text`.
pub fn mentions(text: &str, word: &str) -> bool {
    !word_positions(text, word).is_empty()
}

/// Whether `text` writes `name` after `place` and a dot (`public.orders`, `"public"."orders"`, `` `shop`.`orders` ``, `[dbo].[orders]`).
pub fn mentions_qualified(text: &str, place: &str, name: &str) -> bool {
    if place.is_empty() {
        return false;
    }
    let lower = text.to_lowercase();
    let place = place.to_lowercase();
    word_positions(text, name).into_iter().any(|at| {
        let before = lower[..at].trim_end_matches(['"', '`', '[', ']']);
        let Some(before) = before.strip_suffix('.') else { return false };
        let before = before.trim_end_matches(['"', '`', '[', ']']);
        before.ends_with(&place) && before[..before.len() - place.len()].chars().next_back().is_none_or(|c| !is_name_char(c))
    })
}

/// How sure a definition `text` makes it that it names `name` of `place`; `None` when it does not name it at all.
fn text_grade(text: &str, place: &str, name: &str) -> Option<Grade> {
    if !mentions(text, name) {
        None
    } else if mentions_qualified(text, place, name) {
        Some(Grade::Likely)
    } else {
        Some(Grade::Possible)
    }
}

fn kind_of(word: &str) -> Option<Kind> {
    Some(match word {
        "table" => Kind::Table,
        "view" => Kind::View,
        "matview" => Kind::MaterializedView,
        "routine" => Kind::Routine,
        "trigger" => Kind::Trigger,
        "column" => Kind::Column,
        _ => return None,
    })
}

/// A cell the server answered, `None` when it is empty or NULL.
fn cell(row: &[String], at: usize) -> &str {
    match row.get(at).map(String::as_str) {
        Some("NULL") | None => "",
        Some(text) => text,
    }
}

/// PostgreSQL's definition of a function ends `...FROM orders$function$`: the tag is part of no name, and `$` is a name character (Oracle's
/// `V$SESSION`), so the tags (`$$`, `$function$`, `$body$`) are blanked before a name is looked for. The text of every other engine is
/// left as it is.
fn blank_dollar_quotes(kind: ConnectionKind, text: &str) -> String {
    if kind != ConnectionKind::PostgreSql || !text.contains('$') {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < chars.len() {
        if chars[at] == '$' {
            let tag = chars[at + 1..].iter().take_while(|c| c.is_alphanumeric() || **c == '_').count();
            if chars.get(at + 1 + tag) == Some(&'$') && !chars.get(at + 1).is_some_and(char::is_ascii_digit) {
                out.extend(std::iter::repeat_n(' ', tag + 2));
                at += tag + 2;
                continue;
            }
        }
        out.push(chars[at]);
        at += 1;
    }
    out
}

/// The items of the rows the queries answered (`direction, kind, schema, name, how, text`). A row that does not have those six
/// parts, or names a kind this does not know, is left out.
pub fn items_from_rows(subject: &Subject, rows: &[Vec<String>]) -> Vec<Item> {
    let mut items = Vec::new();
    for row in rows {
        let direction = match cell(row, 0) {
            "uses" => Direction::Uses,
            "used_by" => Direction::UsedBy,
            "related" => Direction::Related,
            _ => continue,
        };
        let Some(kind) = kind_of(cell(row, 1)) else { continue };
        let (schema, name, how) = (cell(row, 2), cell(row, 3), cell(row, 4));
        let text = &blank_dollar_quotes(subject.kind, cell(row, 5));
        if name.is_empty() {
            continue;
        }
        let grade = match (how, direction) {
            ("catalog", _) => Grade::Certain,
            // Another column of the same name: nothing links them but the name.
            ("name", _) => Grade::Possible,
            // A definition that holds the name of the thing it uses.
            ("text", Direction::Uses) => match text_grade(text, schema, name) {
                Some(grade) => grade,
                None => continue,
            },
            // A definition that holds the name of the subject.
            ("text", _) => match text_grade(text, &subject.place, &subject.name) {
                Some(grade) => grade,
                None => continue,
            },
            _ => continue,
        };
        let detail = if kind == Kind::Column { text.to_owned() } else { String::new() };
        let mut item = Item { direction, kind, grade, schema: schema.to_owned(), name: name.to_owned(), detail };
        // A column of the subject: only what names it, and only as sure as the text says.
        if let (Some(column), Direction::UsedBy) = (&subject.column, direction) {
            match refine_for_column(&item, column, text) {
                Some(grade) => item.grade = grade,
                None => continue,
            }
        }
        items.push(item);
    }
    items
}

/// The grade of a dependent of a table for one of its columns: its text names the column (at most likely: the table is what the
/// catalog knows), or selects everything (possible), or is unknown (possible). `None`: its text does not name the column.
fn refine_for_column(item: &Item, column: &str, text: &str) -> Option<Grade> {
    if item.kind == Kind::Column {
        return Some(item.grade);
    }
    if text.trim().is_empty() {
        return Some(Grade::Possible);
    }
    if mentions(text, column) {
        return Some(item.grade.max(Grade::Likely));
    }
    // `SELECT *` (or `t.*`) reads every column, the one asked about included.
    selects_everything(text).then_some(Grade::Possible)
}

/// Whether `text` has a wildcard in a select list (`SELECT *`, `t.*`, `a, *`): not `count(*)`, a product or a comment.
fn selects_everything(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    chars.iter().enumerate().any(|(at, &ch)| {
        if ch != '*' {
            return false;
        }
        let before = chars[..at].iter().rposition(|c| !c.is_whitespace());
        let previous = before.map(|position| chars[position]);
        let next = chars[at + 1..].iter().find(|c| !c.is_whitespace()).copied();
        // `/* ... */` and `count(*)`.
        if previous == Some('/') || next == Some('/') || previous == Some('(') || next == Some(')') {
            return false;
        }
        match previous {
            Some('.' | ',') => true,
            // A word before it is a keyword of a select list, or the left side of a product (`a * b`).
            Some(c) if is_name_char(c) => {
                let end = before.map_or(0, |position| position + 1);
                let start = chars[..end].iter().rposition(|c| !is_name_char(*c)).map_or(0, |position| position + 1);
                let word: String = chars[start..end].iter().collect::<String>().to_lowercase();
                matches!(word.as_str(), "select" | "distinct" | "all")
            }
            _ => false,
        }
    })
}

/// `schema.table` or `table` as (schema, table); the schema is `fallback` when the name has none.
fn split_qualified(text: &str, fallback: &str) -> (String, String) {
    let stripped = |part: &str| part.trim_matches(['"', '`', '[', ']']).to_owned();
    match text.rsplit_once('.') {
        Some((schema, table)) => (stripped(schema), stripped(table)),
        None => (fallback.to_owned(), stripped(text)),
    }
}

fn columns_text(columns: &[String]) -> String {
    columns.join(", ")
}

/// The foreign keys and triggers of the table, as the driver describes them: the ones that point out of the subject (it uses the table
/// they point at), the ones that point at it, and its own triggers. Certain: the server says so. For a column, only what involves it.
pub fn items_from_properties(subject: &Subject, properties: &TableProperties) -> Vec<Item> {
    let mut items = Vec::new();
    let involves = |columns: &[String]| subject.column.as_ref().is_none_or(|column| columns.iter().any(|candidate| candidate.eq_ignore_ascii_case(column)));
    let foreign_key = |fk: &TableForeignKey, direction: Direction| {
        let (table, columns) = match direction {
            Direction::Uses => (fk.referenced_table.as_str(), &fk.referenced_columns),
            _ => (fk.table.as_str(), &fk.columns),
        };
        let (schema, name) = split_qualified(table, &subject.place);
        let detail = match direction {
            Direction::Uses => format!("{} \u{2192} {}({})", columns_text(&fk.columns), name, columns_text(columns)),
            _ => format!("{}({}) \u{2192} {}", name, columns_text(columns), columns_text(&fk.referenced_columns)),
        };
        Item { direction, kind: Kind::ForeignKey, grade: Grade::Certain, schema, name, detail }
    };
    for fk in properties.foreign_keys.iter().flatten().filter(|fk| involves(&fk.columns)) {
        items.push(foreign_key(fk, Direction::Uses));
    }
    for fk in properties.references.iter().flatten().filter(|fk| involves(&fk.referenced_columns)) {
        items.push(foreign_key(fk, Direction::UsedBy));
    }
    for trigger in properties.triggers.iter().flatten() {
        let text = trigger.definition.clone().unwrap_or_default();
        let grade = match &subject.column {
            None => Grade::Certain,
            Some(column) if mentions(&text, column) => Grade::Likely,
            // A trigger of the table that says nothing of the column (or whose text is not known): it may still touch it.
            Some(_) if text.trim().is_empty() || text.contains('*') => Grade::Possible,
            Some(_) => continue,
        };
        let detail = [trigger.timing.clone(), Some(trigger.events.join(" OR "))].into_iter().flatten().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" ");
        items.push(Item { direction: Direction::UsedBy, kind: Kind::Trigger, grade, schema: subject.place.clone(), name: trigger.name.clone(), detail });
    }
    items
}

/// Sorted as the app lists them (uses, used by, related; the surest first; then by kind and name) and without repeats: the same object
/// found twice keeps its surest grade.
pub fn merge(items: impl IntoIterator<Item = Item>) -> Vec<Item> {
    let mut merged: Vec<Item> = Vec::new();
    // A catalog that cannot tell a view from a materialized view says `view` for both: the same object, with the more specific kind kept.
    let same_kind = |a: Kind, b: Kind| a == b || matches!((a, b), (Kind::View, Kind::MaterializedView) | (Kind::MaterializedView, Kind::View));
    // Two foreign keys to one table, and two columns called alike, differ in their detail; a trigger the
    // description and the catalog both name is one trigger (the description says when it fires).
    let same_detail = |a: &Item, b: &Item| a.detail == b.detail || (a.kind == Kind::Trigger && b.kind == Kind::Trigger);
    for item in items {
        match merged.iter_mut().find(|known| known.direction == item.direction && same_kind(known.kind, item.kind) && known.schema == item.schema && known.name == item.name && same_detail(known, &item)) {
            Some(known) => {
                if item.grade < known.grade {
                    known.grade = item.grade;
                }
                if item.kind == Kind::MaterializedView {
                    known.kind = Kind::MaterializedView;
                }
                if known.detail.is_empty() {
                    known.detail = item.detail;
                }
            }
            None => merged.push(item),
        }
    }
    merged.sort_by(|a, b| (a.direction, a.grade, a.kind, &a.schema, &a.name).cmp(&(b.direction, b.grade, b.kind, &b.schema, &b.name)));
    merged
}

// ------------------------------------------------------------------------------------ MongoDB

/// The collections a pipeline reads besides its own: the `from` of `$lookup` and `$graphLookup`, the
/// collection of `$unionWith`, also inside the sub-pipelines of those and of `$facet`.
pub fn pipeline_sources(pipeline: &Value) -> Vec<String> {
    fn walk(stages: &Value, out: &mut Vec<String>) {
        let Some(stages) = stages.as_array() else { return };
        for stage in stages {
            let Some(stage) = stage.as_object() else { continue };
            for (operator, body) in stage {
                match operator.as_str() {
                    "$lookup" | "$graphLookup" => {
                        if let Some(from) = body.get("from").and_then(Value::as_str) {
                            out.push(from.to_owned());
                        }
                        walk(&body["pipeline"], out);
                    }
                    "$unionWith" => {
                        match body {
                            Value::String(name) => out.push(name.clone()),
                            other => {
                                if let Some(name) = other.get("coll").and_then(Value::as_str) {
                                    out.push(name.to_owned());
                                }
                                walk(&other["pipeline"], out);
                            }
                        }
                    }
                    "$facet" => {
                        for branch in body.as_object().into_iter().flat_map(|branches| branches.values()) {
                            walk(branch, out);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    let mut out = Vec::new();
    walk(pipeline, &mut out);
    out.sort();
    out.dedup();
    out
}

/// The items for the collection or view `subject` among `collections` (the documents of `listCollections`, as relaxed Extended
/// JSON): the views whose source or pipeline names it (used by), and for a view the collections its source and pipeline name (uses).
/// A view's `viewOn` and a `$lookup` are recorded by the server, so they are certain.
pub fn mongo_items(database: &str, subject: &str, collections: &[Value]) -> Vec<Item> {
    let kind_of_name = |name: &str| {
        let is_view = collections.iter().any(|found| found["name"].as_str() == Some(name) && found["type"].as_str() == Some("view"));
        if is_view { Kind::View } else { Kind::Collection }
    };
    let sources = |found: &Value| -> Vec<(String, &'static str)> {
        let mut out = Vec::new();
        if let Some(on) = found["options"]["viewOn"].as_str() {
            out.push((on.to_owned(), "view on"));
        }
        for name in pipeline_sources(&found["options"]["pipeline"]) {
            out.push((name, "in its pipeline"));
        }
        out
    };
    let mut items = Vec::new();
    for found in collections {
        let Some(name) = found["name"].as_str() else { continue };
        if found["type"].as_str() != Some("view") {
            continue;
        }
        let read = sources(found);
        for (source, how) in &read {
            if source == subject && name != subject {
                items.push(Item { direction: Direction::UsedBy, kind: Kind::View, grade: Grade::Certain, schema: database.to_owned(), name: name.to_owned(), detail: how.to_string() });
            }
        }
        if name == subject {
            for (source, how) in read {
                items.push(Item { direction: Direction::Uses, kind: kind_of_name(&source), grade: Grade::Certain, schema: database.to_owned(), name: source, detail: how.to_owned() });
            }
        }
    }
    items
}

#[cfg(test)]
mod tests;
