use engine_driver_kit::sql::{classify, Keyword, SqlLexOptions};

use crate::{ExplainDialect, ExplainError, ExplainMode, ExplainStatement, PlanFormat};

/// Wrap `statement` in the dialect's EXPLAIN syntax.
///
/// The text is lexed with the driver kit's classifier using `lex`
/// ([`ExplainDialect::default_lex_options`], adjusted for the session's `sql_mode`),
/// so a `;` inside a literal, comment, dollar quote or MySQL executable comment
/// (`/*! ... */`) is seen exactly as the server sees it; anything but a single
/// statement is refused. Surrounding whitespace and a trailing `;` are dropped;
/// comments inside the statement's span are kept.
///
/// `read_only` is the caller's verdict on the statement: `Analyze` executes it, so
/// it is refused unless the caller says it is read-only.
///
/// | dialect | `Estimate` | `Analyze` |
/// |---|---|---|
/// | PostgreSQL | `EXPLAIN (FORMAT JSON) s` | `EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) s` |
/// | MySQL | `EXPLAIN FORMAT=JSON s` | `EXPLAIN ANALYZE s` (tree text, 8.0.18+) |
/// | MariaDB | `EXPLAIN FORMAT=JSON s` | `ANALYZE FORMAT=JSON s` |
/// | SQLite | `EXPLAIN QUERY PLAN s` | refused |
/// | ClickHouse | `EXPLAIN json = 1, actions = 1, indexes = 1 s` | refused |
/// | DuckDB | `EXPLAIN (FORMAT JSON) s` | `EXPLAIN ANALYZE (FORMAT JSON) s` |
/// | Oracle | `EXPLAIN PLAN SET STATEMENT_ID = '…' FOR s;` then a `SELECT` of the `PLAN_TABLE` rows | refused |
/// | Db2 | `EXPLAIN PLAN SET QUERYTAG = '…' FOR s;` then a `SELECT` of the `EXPLAIN_*` rows (see [`explain_sql_in`]) | refused |
/// | Trino | `EXPLAIN (FORMAT JSON) s` | refused |
/// | Firebird | `s` itself, which is not run: the plan is the driver's `describe_object` answer for it ([`PlanFormat::Describe`]) | refused |
pub fn explain_sql(
    dialect: ExplainDialect,
    mode: ExplainMode,
    statement: &str,
    read_only: bool,
    lex: &SqlLexOptions,
) -> Result<ExplainStatement, ExplainError> {
    explain_sql_in(dialect, mode, statement, read_only, lex, DB2_DEFAULT_TABLES)
}

/// The schema of Db2's server-wide explain tables (`SYSPROC.SYSINSTALLOBJECTS('EXPLAIN', 'C', NULL, NULL)` makes them).
pub const DB2_DEFAULT_TABLES: &str = "SYSTOOLS";

/// [`explain_sql`] that says where Db2's `EXPLAIN_*` tables are: `db2_tables` is the schema the statement's `SELECT` reads
/// them from (the connected user's own, else [`DB2_DEFAULT_TABLES`]; the `EXPLAIN` statement itself writes to the same ones). Other
/// dialects ignore it.
pub fn explain_sql_in(
    dialect: ExplainDialect,
    mode: ExplainMode,
    statement: &str,
    read_only: bool,
    lex: &SqlLexOptions,
    db2_tables: &str,
) -> Result<ExplainStatement, ExplainError> {
    let classified = classify(statement, lex);
    if classified.is_empty() {
        return Err(ExplainError::EmptyStatement);
    }
    let single = classified.single().ok_or(ExplainError::MultipleStatements)?;
    if matches!(single.keyword, Some(Keyword::Explain | Keyword::Describe | Keyword::Analyze)) {
        let word = single.keyword_range.as_ref().map_or("", |r| &statement[r.clone()]);
        return Err(ExplainError::AlreadyExplain(word.to_ascii_uppercase()));
    }
    if mode == ExplainMode::Analyze {
        if !dialect.supports_analyze() {
            return Err(ExplainError::AnalyzeUnsupported(dialect));
        }
        if !read_only {
            return Err(ExplainError::AnalyzeRequiresReadOnly);
        }
    }

    let body = statement[single.range.clone()].trim();
    if dialect == ExplainDialect::Firebird {
        return Ok(ExplainStatement { sql: body.to_owned(), format: PlanFormat::Describe });
    }
    if dialect == ExplainDialect::Oracle {
        return Ok(ExplainStatement { sql: oracle_script(body), format: PlanFormat::Rows });
    }
    if dialect == ExplainDialect::Db2 {
        return Ok(ExplainStatement { sql: db2_script(body, db2_tables), format: PlanFormat::Rows });
    }
    let (prefix, format) = match (dialect, mode) {
        (ExplainDialect::Postgres, ExplainMode::Estimate) => ("EXPLAIN (FORMAT JSON)", PlanFormat::Json),
        (ExplainDialect::Postgres, ExplainMode::Analyze) => {
            ("EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON)", PlanFormat::Json)
        }
        (ExplainDialect::MySql, ExplainMode::Estimate) | (ExplainDialect::MariaDb, ExplainMode::Estimate) => {
            ("EXPLAIN FORMAT=JSON", PlanFormat::Json)
        }
        (ExplainDialect::MySql, ExplainMode::Analyze) => ("EXPLAIN ANALYZE", PlanFormat::Tree),
        (ExplainDialect::MariaDb, ExplainMode::Analyze) => ("ANALYZE FORMAT=JSON", PlanFormat::Json),
        (ExplainDialect::Sqlite, _) => ("EXPLAIN QUERY PLAN", PlanFormat::Rows),
        (ExplainDialect::ClickHouse, _) => ("EXPLAIN json = 1, actions = 1, indexes = 1", PlanFormat::Json),
        (ExplainDialect::DuckDb, ExplainMode::Estimate) => ("EXPLAIN (FORMAT JSON)", PlanFormat::Json),
        (ExplainDialect::DuckDb, ExplainMode::Analyze) => ("EXPLAIN ANALYZE (FORMAT JSON)", PlanFormat::Json),
        (ExplainDialect::Trino, _) => ("EXPLAIN (FORMAT JSON)", PlanFormat::Json),
        (ExplainDialect::Oracle | ExplainDialect::Db2 | ExplainDialect::Firebird, _) => unreachable!("built above"),
    };
    Ok(ExplainStatement { sql: format!("{prefix} {body}"), format })
}

/// The id the plan's rows are filed under (`PLAN_TABLE` is private to the session since 12c).
pub(crate) const ORACLE_STATEMENT_ID: &str = "tablex_plan";

/// Two statements for the driver's script run, whose page is the rows of the last one: the plan of `body` is written to
/// `PLAN_TABLE` (nothing is executed), then its newest rows are read back. `plan_id` picks the last plan of the id, so rows
/// of earlier explains in the session are not mixed in and nothing has to be deleted.
fn oracle_script(body: &str) -> String {
    format!(
        "EXPLAIN PLAN SET STATEMENT_ID = '{ORACLE_STATEMENT_ID}' FOR {body};\n\
         SELECT id, parent_id, operation, options, object_owner, object_name, cost, cardinality, bytes, \
         access_predicates, filter_predicates FROM plan_table \
         WHERE statement_id = '{ORACLE_STATEMENT_ID}' \
         AND plan_id = (SELECT MAX(plan_id) FROM plan_table WHERE statement_id = '{ORACLE_STATEMENT_ID}') ORDER BY id"
    )
}

/// The tag the plan's rows are filed under in Db2's `EXPLAIN_STATEMENT` (the plan of the newest row with it is the one read back).
const DB2_QUERY_TAG: &str = "tablex_plan";

fn db2_quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Db2's explain tables are written by `EXPLAIN PLAN` (the statement is not executed) and read back with a `SELECT` whose columns are
/// the ones the Oracle rows have (`id`, `parent_id`, `operation`, ...): an operator's parent is the operator its output stream
/// goes to, its object the data object (table or index) that streams into it, its cardinality the rows of its output stream (the
/// `RETURN`'s: of its input), and the predicates split into the ones that locate rows (start / stop keys, joins) and the rest.
/// Only own plans are touched: the plans an earlier run left with the tag are deleted first (the tables cascade), when the tables are
/// the user's own (`SYSTOOLS` is shared, and the user may not delete from it).
fn db2_script(body: &str, tables: &str) -> String {
    let schema = db2_quoted(tables);
    let tag = DB2_QUERY_TAG;
    let clean = if tables == DB2_DEFAULT_TABLES {
        String::new()
    } else {
        format!(
            "DELETE FROM {schema}.EXPLAIN_INSTANCE WHERE EXPLAIN_REQUESTER = SESSION_USER AND EXPLAIN_TIME IN \
             (SELECT EXPLAIN_TIME FROM {schema}.EXPLAIN_STATEMENT WHERE EXPLAIN_REQUESTER = SESSION_USER AND QUERYTAG = '{tag}');\n"
        )
    };
    format!(
        "{clean}EXPLAIN PLAN SET QUERYTAG = '{tag}' FOR {body};\n\
         WITH k AS (SELECT EXPLAIN_REQUESTER AS r, EXPLAIN_TIME AS t FROM {schema}.EXPLAIN_STATEMENT \
           WHERE QUERYTAG = '{tag}' AND EXPLAIN_LEVEL = 'P' AND EXPLAIN_REQUESTER = SESSION_USER ORDER BY EXPLAIN_TIME DESC FETCH FIRST 1 ROW ONLY), \
         o AS (SELECT x.OPERATOR_ID, x.OPERATOR_TYPE, x.TOTAL_COST FROM {schema}.EXPLAIN_OPERATOR x \
           JOIN k ON x.EXPLAIN_REQUESTER = k.r AND x.EXPLAIN_TIME = k.t), \
         s AS (SELECT x.SOURCE_TYPE, x.SOURCE_ID, x.TARGET_TYPE, x.TARGET_ID, x.OBJECT_SCHEMA, x.OBJECT_NAME, x.STREAM_COUNT FROM {schema}.EXPLAIN_STREAM x \
           JOIN k ON x.EXPLAIN_REQUESTER = k.r AND x.EXPLAIN_TIME = k.t), \
         p AS (SELECT x.OPERATOR_ID, x.HOW_APPLIED, x.PREDICATE_ID, VARCHAR(x.PREDICATE_TEXT, 500) AS TXT FROM {schema}.EXPLAIN_PREDICATE x \
           JOIN k ON x.EXPLAIN_REQUESTER = k.r AND x.EXPLAIN_TIME = k.t) \
         SELECT o.OPERATOR_ID AS id, \
           (SELECT MIN(s.TARGET_ID) FROM s WHERE s.SOURCE_TYPE = 'O' AND s.SOURCE_ID = o.OPERATOR_ID AND s.TARGET_TYPE = 'O') AS parent_id, \
           o.OPERATOR_TYPE AS operation, \
           (SELECT MIN(s.OBJECT_SCHEMA) FROM s WHERE s.SOURCE_TYPE = 'D' AND s.TARGET_ID = o.OPERATOR_ID) AS object_owner, \
           (SELECT MIN(s.OBJECT_NAME) FROM s WHERE s.SOURCE_TYPE = 'D' AND s.TARGET_ID = o.OPERATOR_ID) AS object_name, \
           o.TOTAL_COST AS cost, \
           COALESCE((SELECT MAX(s.STREAM_COUNT) FROM s WHERE s.SOURCE_TYPE = 'O' AND s.SOURCE_ID = o.OPERATOR_ID), \
             (SELECT MAX(s.STREAM_COUNT) FROM s WHERE s.TARGET_TYPE = 'O' AND s.TARGET_ID = o.OPERATOR_ID)) AS cardinality, \
           (SELECT LISTAGG(p.TXT, ' AND ') WITHIN GROUP (ORDER BY p.PREDICATE_ID) FROM p \
             WHERE p.OPERATOR_ID = o.OPERATOR_ID AND p.HOW_APPLIED IN ('START', 'STOP', 'JOIN')) AS access_predicates, \
           (SELECT LISTAGG(p.TXT, ' AND ') WITHIN GROUP (ORDER BY p.PREDICATE_ID) FROM p \
             WHERE p.OPERATOR_ID = o.OPERATOR_ID AND p.HOW_APPLIED NOT IN ('START', 'STOP', 'JOIN')) AS filter_predicates \
         FROM o ORDER BY o.OPERATOR_ID"
    )
}
