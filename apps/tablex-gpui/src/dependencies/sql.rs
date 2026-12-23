//! The catalog reads that find what depends on an object, per dialect. Every statement answers rows of six texts:
//! `direction` (`uses`, `used_by`, `related`), `kind` (`table`, `view`, `matview`, `routine`, `trigger`, `column`), `schema`, `name`,
//! `how` (`catalog`: the server's own dependency record, `text`: the definition holds the name, `name`: only the name is the same) and
//! `text` (the definition, or the column name for `column`).
//!
//! Plain SELECTs on system catalogs, the same ones the sidebar and Schema Compare read; nothing is written. A statement that is not
//! `required` reads a catalog view some servers lack (MySQL before 8.0.13, MariaDB: `VIEW_TABLE_USAGE`): when it fails the dialog says
//! what is missing and goes on with the text search.

use super::Subject;
use crate::connections::ConnectionKind;
use crate::sql_ddl::{dialect_for, literal};
use crate::sql_table::SqlDialect;

/// What a failed read leaves the dialog without.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gap {
    /// The server's dependency catalog: definitions are searched as text instead.
    CatalogViews,
    /// The columns of the same name in other tables.
    SameName,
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

/// The most rows a statement keeps (the dialog lists what a person can read).
const LIMIT: u32 = 500;

/// Every statement that answers `subject`, in the order they run.
pub fn queries(subject: &Subject) -> Vec<Query> {
    let Some(dialect) = dialect_for(subject.kind) else { return Vec::new() };
    let lit = |text: &str| literal(dialect, text);
    let (place, name) = (lit(&subject.place), lit(&subject.name));
    let like = lit(&format!("%{}%", subject.name));
    let column = subject.column.as_deref().map(lit);
    let column_like = subject.column.as_deref().map(|column| lit(&format!("%{column}%")));
    let mut out = match subject.kind {
        ConnectionKind::Postgres => postgres(subject, &like, column.as_deref(), column_like.as_deref()),
        ConnectionKind::Mysql | ConnectionKind::Mariadb => mysql(subject, &place, &name, &like),
        ConnectionKind::Sqlite => sqlite(subject, &name, &like),
        ConnectionKind::Duckdb => duckdb(subject, &place, &name, &like),
        ConnectionKind::Clickhouse => clickhouse(subject, &place, &name),
        ConnectionKind::Mssql => mssql(subject, &place, column.as_deref()),
        ConnectionKind::Oracle => oracle(subject, &place, &name),
        ConnectionKind::Db2 => db2(subject, &place, &name),
        ConnectionKind::Firebird => firebird(subject, &name),
        ConnectionKind::Trino => trino(subject, &place, &name, &like),
        // N/A: CQL records no dependency between a table, a view and a routine (a table's materialized views and indexes are in its
        // properties); an index of Elasticsearch has its aliases and data stream in `describe_object`, and no other object depends on it.
        // Nor does anything depend on a DynamoDB table: its indexes are in its properties.
        ConnectionKind::Mongodb | ConnectionKind::Redis | ConnectionKind::Cassandra | ConnectionKind::Elasticsearch | ConnectionKind::Kafka | ConnectionKind::Nats | ConnectionKind::Dynamodb => return Vec::new(),
    };
    if let Some(column) = &column {
        out.push(optional(same_name(subject.kind, &place, &name, column), Gap::SameName));
    }
    out
}

fn postgres(subject: &Subject, like: &str, column: Option<&str>, column_like: Option<&str>) -> Vec<Query> {
    let quote = SqlDialect::for_kind(subject.kind);
    let target = literal_regclass(quote, &subject.place, &subject.name);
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
fn literal_regclass(dialect: SqlDialect, schema: &str, name: &str) -> String {
    let qualified = if schema.is_empty() { dialect.quote(name) } else { format!("{}.{}", dialect.quote(schema), dialect.quote(name)) };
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
fn sqlite(subject: &Subject, name: &str, like: &str) -> Vec<Query> {
    let master = if subject.place.is_empty() { "sqlite_master".to_owned() } else { format!("{}.sqlite_master", SqlDialect::SQLITE.quote(&subject.place)) };
    let place = literal(dialect_for(subject.kind).expect("SQLite has a dialect"), &subject.place);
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
        ConnectionKind::Postgres | ConnectionKind::Duckdb => format!(
            "SELECT 'related', 'column', table_schema, table_name, 'name', column_name FROM information_schema.columns \
             WHERE column_name = {column} AND NOT (table_schema = {place} AND table_name = {name}) AND table_schema NOT IN ('pg_catalog', 'information_schema') LIMIT {LIMIT}"
        ),
        ConnectionKind::Mysql | ConnectionKind::Mariadb => format!(
            "SELECT 'related', 'column', TABLE_SCHEMA, TABLE_NAME, 'name', COLUMN_NAME FROM information_schema.COLUMNS \
             WHERE COLUMN_NAME = {column} AND NOT (TABLE_SCHEMA = {place} AND TABLE_NAME = {name}) AND TABLE_SCHEMA NOT IN ('mysql', 'sys', 'information_schema', 'performance_schema') LIMIT {LIMIT}"
        ),
        ConnectionKind::Sqlite => format!(
            "SELECT 'related', 'column', {place}, m.name, 'name', p.name FROM sqlite_master m, pragma_table_info(m.name) p \
             WHERE m.type = 'table' AND p.name = {column} COLLATE NOCASE AND m.name <> {name} LIMIT {LIMIT}"
        ),
        ConnectionKind::Clickhouse => format!(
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
        ConnectionKind::Mongodb | ConnectionKind::Redis | ConnectionKind::Cassandra | ConnectionKind::Elasticsearch | ConnectionKind::Kafka | ConnectionKind::Nats | ConnectionKind::Dynamodb => String::new(),
    }
}
