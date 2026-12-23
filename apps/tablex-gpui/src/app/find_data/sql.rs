//! The statements of Find Data (no GPUI, no driver): which columns of a table are searched, the read-only SELECT that finds the
//! rows, and the matcher that tells which cell of a returned row matched (to highlight it).
//!
//! Identifiers are quoted by the connection kind's `DdlDialect`, text literals by `sql_filter::sql_string_literal` (quotes doubled,
//! a backslash too where the server reads it as an escape). A `LIKE` pattern escapes `%`, `_` and the escape character with an
//! explicit `ESCAPE '!'`. The needle is never spliced as anything but a literal.
//!
//! Per dialect (`P` is the needle as a literal):
//!
//! | kind | contains / starts with | case | whole word | regex |
//! |---|---|---|---|---|
//! | PostgreSQL, DuckDB | `ILIKE` / `LIKE` | the operator | `~*` / `~` with `\y` (DuckDB: `regexp_matches`, `\b`) | `~*` / `~`, `regexp_matches` |
//! | MySQL, MariaDB | `LIKE` on `CONVERT(column USING utf8mb4) COLLATE utf8mb4_general_ci` / `_bin` | the collation | `REGEXP` with `\b` | `REGEXP` |
//! | SQLite | `LIKE` (ASCII case-insensitive), `instr` when case matters | `LIKE` / `instr` | the column between spaces | none |
//! | SQL Server | `LIKE` on the column `COLLATE Latin1_General_CI_AS` / `_CS_AS` | the collation | the column between spaces | none |
//! | ClickHouse | `positionCaseInsensitiveUTF8` / `positionUTF8` | the function | `match` with `\b` | `match` |
//!
//! Numeric columns are compared for equality (an index can serve it; a cast would scan) and only when the text is a number; JSON
//! columns are cast to text and searched like text, when asked for.

use std::ops::Range;

use engine_driver_api::sql::TableColumn;

use crate::connections::ConnectionKind;
use crate::sql_ddl::{dialect_for, ident, table_sql, DdlDialect, TableId};
use crate::sql_filter::{escape_like, escape_like_with, is_numeric_literal, sql_national_literal, sql_string_literal, SqlFilterColumnKind, LIKE_ESCAPE};
use crate::sql_table::{BinaryLiteral, SqlDialect};

/// The most rows read of one table.
pub(in crate::app) const ROW_LIMIT: usize = 50;
/// The per-table timeout, in seconds.
pub(in crate::app) const TIMEOUT_SECS: u64 = 5;
/// The longest text of a hit that is kept (the rest is cut off).
const KEEP: usize = 2000;
/// How much of a long cell is shown around the match.
const SNIPPET: usize = 160;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(in crate::app) enum MatchMode {
    #[default]
    Contains,
    WholeWord,
    StartsWith,
    Regex,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(in crate::app) struct SearchOptions {
    pub(in crate::app) text: String,
    pub(in crate::app) mode: MatchMode,
    pub(in crate::app) case_sensitive: bool,
    /// Search JSON columns too (cast to text).
    pub(in crate::app) json: bool,
    /// The server's regular expressions have no `\b` (MySQL 5.7): a whole word is looked for between spaces instead.
    pub(in crate::app) legacy_regex: bool,
}

/// What kind of column is searched, and how.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum ColKind {
    Text,
    Number,
    Json,
}

/// Regular expressions are asked of the server: SQLite and SQL Server have none to ask.
pub(in crate::app) fn supports_regex(kind: ConnectionKind) -> bool {
    matches!(kind, ConnectionKind::Postgres | ConnectionKind::Mysql | ConnectionKind::Mariadb | ConnectionKind::Clickhouse | ConnectionKind::Duckdb | ConnectionKind::Oracle | ConnectionKind::Trino)
}

/// Whether a column of this declared type is searched, and as what. Decided on the base type (`column_type::base_type_head`), never by
/// a word inside the type text: `int4range`, `money`, `enum('internal')`, ClickHouse's `Enum8` and a domain over varchar are not numbers.
pub(in crate::app) fn column_kind(data_type: &str) -> Option<ColKind> {
    use crate::app::results::column_type::{base_type_head, value_kind, ValueKind};
    let head = base_type_head(data_type);
    if head.contains("json") && !head.ends_with("[]") {
        return Some(ColKind::Json);
    }
    match head.as_str() {
        "char" | "varchar" | "character" | "text" | "tinytext" | "mediumtext" | "longtext" | "nvarchar" | "nchar" | "ntext" | "string" | "fixedstring" | "citext" | "name" | "bpchar" | "clob" | "varchar2"
        | "nclob" | "nvarchar2" | "utf8" | "large_utf8" | "national" => Some(ColKind::Text),
        _ => match value_kind(data_type) {
            ValueKind::Integer | ValueKind::Decimal | ValueKind::Float => Some(ColKind::Number),
            _ => None,
        },
    }
}

/// How a column's value is written as a literal in the WHERE of a table tab.
pub(in crate::app) fn filter_kind(type_name: &str) -> SqlFilterColumnKind {
    use crate::app::results::column_type::{column_type_category, ColumnTypeCategory as Category};
    match column_type_category(type_name) {
        Category::Number => SqlFilterColumnKind::Number,
        Category::Boolean => SqlFilterColumnKind::Boolean,
        Category::Temporal => SqlFilterColumnKind::Temporal,
        Category::Text => SqlFilterColumnKind::Text,
        Category::Object if type_name.to_ascii_lowercase().contains("json") => SqlFilterColumnKind::Json,
        Category::Object | Category::Binary | Category::Uuid => SqlFilterColumnKind::Other,
    }
}

/// A column that is searched, and where its value is in the selected row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct SearchColumn {
    pub(in crate::app) name: String,
    pub(in crate::app) kind: ColKind,
    /// Position in the select list.
    pub(in crate::app) at: usize,
}

/// The statement for one table and what its columns mean.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct Plan {
    /// A SELECT, without a closing `;`.
    pub(in crate::app) sql: String,
    /// The primary key (name and declared type), first in the select list.
    pub(in crate::app) key: Vec<(String, String)>,
    pub(in crate::app) columns: Vec<SearchColumn>,
}

fn literal(kind: ConnectionKind, text: &str) -> String {
    sql_string_literal(SqlDialect::for_kind(kind), text)
}

/// The text of `column` as the predicates read it: a cast for what is not text already.
fn as_text(kind: ConnectionKind, column: &str, col: ColKind) -> String {
    // SQL Server: `text` and `ntext` take neither COLLATE nor CONCAT, so every column is cast first.
    if col == ColKind::Text && kind != ConnectionKind::Mssql {
        return column.to_owned();
    }
    match kind {
        ConnectionKind::Mysql | ConnectionKind::Mariadb => format!("CAST({column} AS CHAR)"),
        ConnectionKind::Mssql => format!("CAST({column} AS NVARCHAR(MAX))"),
        ConnectionKind::Clickhouse => format!("toString({column})"),
        // `CAST(json AS VARCHAR)` fails on an object or an array; `json_format` writes any json value out.
        ConnectionKind::Trino if col == ColKind::Json => format!("json_format({column})"),
        // Trino has no `text` type.
        ConnectionKind::Duckdb | ConnectionKind::Trino => format!("CAST({column} AS VARCHAR)"),
        // A JSON column (21c and later) is written out; a number is only compared by value, never as text.
        ConnectionKind::Oracle => format!("JSON_SERIALIZE({column} RETURNING CLOB)"),
        // JSON is text already.
        ConnectionKind::Sqlite => column.to_owned(),
        _ => format!("CAST({column} AS text)"),
    }
}

/// `prefix` + the needle with a pattern's wildcards escaped + `suffix`, as a literal.
fn like_pattern(kind: ConnectionKind, prefix: &str, text: &str, suffix: &str) -> String {
    // ClickHouse has no ESCAPE clause (a syntax error there): its backslash escapes every pattern.
    if kind == ConnectionKind::Clickhouse {
        return literal(kind, &format!("{prefix}{}{suffix}", escape_like_with(text, '\\')));
    }
    let mut escaped = escape_like(text);
    if kind == ConnectionKind::Mssql {
        // `[` starts a character class in T-SQL.
        escaped = escaped.replace('[', "![");
    }
    let pattern = format!("{prefix}{escaped}{suffix}");
    // SQL Server: the subject is cast to `NVARCHAR(MAX)`, so the pattern is national whatever it holds.
    let literal = if kind == ConnectionKind::Mssql { sql_national_literal(&pattern) } else { literal(kind, &pattern) };
    format!("{literal} ESCAPE {}", literal_of_escape(kind))
}

fn literal_of_escape(kind: ConnectionKind) -> String {
    literal(kind, &LIKE_ESCAPE.to_string())
}

/// The collation that decides the case of a comparison (MySQL, MariaDB, SQL Server).
fn collated(kind: ConnectionKind, subject: &str, case_sensitive: bool) -> String {
    match (kind, case_sensitive) {
        // The column is converted first: a collation of another character set (latin1, utf8mb3) cannot be named on it (error 1253).
        (ConnectionKind::Mysql | ConnectionKind::Mariadb, false) => format!("CONVERT({subject} USING utf8mb4) COLLATE utf8mb4_general_ci"),
        (ConnectionKind::Mysql | ConnectionKind::Mariadb, true) => format!("CONVERT({subject} USING utf8mb4) COLLATE utf8mb4_bin"),
        (ConnectionKind::Mssql, false) => format!("{subject} COLLATE Latin1_General_CI_AS"),
        (ConnectionKind::Mssql, true) => format!("{subject} COLLATE Latin1_General_CS_AS"),
        _ => subject.to_owned(),
    }
}

/// The server's `LIKE` (PostgreSQL, DuckDB: `ILIKE` when case does not matter).
fn like(kind: ConnectionKind, subject: &str, pattern: &str, case_sensitive: bool) -> String {
    // Oracle, Db2, Firebird and Trino have no `ILIKE`: both sides are upper-cased (`pattern` is `'literal' ESCAPE '!'`, see `like_pattern`).
    if matches!(kind, ConnectionKind::Oracle | ConnectionKind::Db2 | ConnectionKind::Firebird | ConnectionKind::Trino) && !case_sensitive {
        if let Some((text, escape)) = pattern.rsplit_once(" ESCAPE ") {
            return format!("UPPER({subject}) LIKE UPPER({text}) ESCAPE {escape}");
        }
    }
    let operator = if matches!(kind, ConnectionKind::Postgres | ConnectionKind::Duckdb) && !case_sensitive { "ILIKE" } else { "LIKE" };
    format!("{} {operator} {pattern}", collated(kind, subject, case_sensitive))
}

/// A regular expression the server matches: `(?i)` or the operator's flag says "any case".
fn regex_match(kind: ConnectionKind, subject: &str, pattern: &str, case_sensitive: bool) -> String {
    match kind {
        ConnectionKind::Postgres => format!("{subject} {} {}", if case_sensitive { "~" } else { "~*" }, literal(kind, pattern)),
        ConnectionKind::Mysql | ConnectionKind::Mariadb => format!("{} REGEXP {}", collated(kind, subject, case_sensitive), literal(kind, pattern)),
        ConnectionKind::Clickhouse => {
            let pattern = if case_sensitive { pattern.to_owned() } else { format!("(?i){pattern}") };
            format!("match({subject}, {})", literal(kind, &pattern))
        }
        ConnectionKind::Oracle => format!("REGEXP_LIKE({subject}, {}, '{}')", literal(kind, pattern), if case_sensitive { "c" } else { "i" }),
        // Java's regular expressions: `(?i)` says "any case", `\b` is a word boundary.
        ConnectionKind::Trino => {
            let pattern = if case_sensitive { pattern.to_owned() } else { format!("(?i){pattern}") };
            format!("regexp_like({subject}, {})", literal(kind, &pattern))
        }
        _ => {
            let flags = if case_sensitive { String::new() } else { ", 'i'".to_owned() };
            format!("regexp_matches({subject}, {}{flags})", literal(kind, pattern))
        }
    }
}

/// The condition that says `column` (declared as `col`) holds the needle; `Err` when the dialect cannot say it.
pub(in crate::app) fn predicate(kind: ConnectionKind, column: &str, col: ColKind, options: &SearchOptions) -> Result<Option<String>, String> {
    let text = options.text.as_str();
    let cs = options.case_sensitive;
    if col == ColKind::Number {
        // A number is found by its value (and an index can serve that); a pattern asks for text.
        return Ok((options.mode != MatchMode::Regex && is_numeric_literal(text.trim())).then(|| format!("{column} = {}", text.trim())));
    }
    let subject = as_text(kind, column, col);
    let subject = subject.as_str();
    let sqlite = kind == ConnectionKind::Sqlite;
    let clickhouse = kind == ConnectionKind::Clickhouse;
    Ok(Some(match options.mode {
        MatchMode::Regex => {
            if !supports_regex(kind) {
                return Err("Regular expressions are not supported by this server.".to_owned());
            }
            regex_match(kind, subject, text, cs)
        }
        MatchMode::Contains if clickhouse => format!("{}({subject}, {}) > 0", if cs { "positionUTF8" } else { "positionCaseInsensitiveUTF8" }, literal(kind, text)),
        MatchMode::Contains if sqlite && cs => format!("instr({subject}, {}) > 0", literal(kind, text)),
        MatchMode::Contains => like(kind, subject, &like_pattern(kind, "%", text, "%"), cs),
        MatchMode::StartsWith if clickhouse && cs => format!("startsWith({subject}, {})", literal(kind, text)),
        MatchMode::StartsWith if clickhouse => format!("positionCaseInsensitiveUTF8({subject}, {}) = 1", literal(kind, text)),
        MatchMode::StartsWith if sqlite && cs => format!("instr({subject}, {}) = 1", literal(kind, text)),
        MatchMode::StartsWith => like(kind, subject, &like_pattern(kind, "", text, "%"), cs),
        // A word boundary where the server has regular expressions; else the value with the word between spaces.
        // Oracle's regular expressions have no `\b`: a whole word is looked for between spaces.
        MatchMode::WholeWord if supports_regex(kind) && kind != ConnectionKind::Oracle && !(options.legacy_regex && kind == ConnectionKind::Mysql) => {
            let boundary = if kind == ConnectionKind::Postgres { "\\y" } else { "\\b" };
            regex_match(kind, subject, &format!("{boundary}{}{boundary}", regex::escape(text)), cs)
        }
        MatchMode::WholeWord if sqlite && cs => format!("instr(' ' || {subject} || ' ', {}) > 0", literal(kind, &format!(" {text} "))),
        MatchMode::WholeWord if sqlite => format!("(' ' || {subject} || ' ') LIKE {}", like_pattern(kind, "% ", text, " %")),
        MatchMode::WholeWord => {
            let spaced = match kind {
                ConnectionKind::Mssql => format!("CONCAT(N' ', {subject}, N' ')"),
                // Oracle's, Db2's and Firebird's `CONCAT` take two arguments (Firebird has none): `||` joins.
                ConnectionKind::Oracle | ConnectionKind::Db2 | ConnectionKind::Firebird => format!("(' ' || {subject} || ' ')"),
                _ => format!("CONCAT(' ', {subject}, ' ')"),
            };
            like(kind, &spaced, &like_pattern(kind, "% ", text, " %"), cs)
        }
    }))
}

/// The SELECT that finds the rows of `table` (in `qualifier`'s namespace) whose searched columns hold the needle. `Ok(None)`: the
/// table has no column to search for this needle.
pub(in crate::app) fn plan(kind: ConnectionKind, qualifier: Option<&str>, table: &str, columns: &[TableColumn], options: &SearchOptions) -> Result<Option<Plan>, String> {
    if options.text.is_empty() {
        return Err("Type the text to find.".to_owned());
    }
    if options.text.contains('\0') {
        return Err("The text has a NUL character, which no column can hold.".to_owned());
    }
    let dialect: &dyn DdlDialect = dialect_for(kind).ok_or("This connection has no SQL dialect.")?;
    let quote = |what: &str, name: &str| ident(dialect, what, name).map_err(|error| error.to_string());
    let from = table_sql(dialect, &TableId { schema: qualifier.map(str::to_owned), name: table.to_owned() }).map_err(|error| error.to_string())?;
    let key: Vec<(String, String)> = columns.iter().filter(|column| column.primary_key).map(|column| (column.name.clone(), column.data_type.clone())).collect();
    let mut selected: Vec<&str> = key.iter().map(|(name, _)| name.as_str()).collect();
    let mut searched = Vec::new();
    let mut conditions = Vec::new();
    for column in columns {
        let Some(col) = column_kind(&column.data_type).filter(|col| *col != ColKind::Json || options.json) else { continue };
        let quoted = quote("column", &column.name)?;
        let Some(condition) = predicate(kind, &quoted, col, options)? else { continue };
        let at = match selected.iter().position(|name| *name == column.name) {
            Some(at) => at,
            None => {
                selected.push(&column.name);
                selected.len() - 1
            }
        };
        searched.push(SearchColumn { name: column.name.clone(), kind: col, at });
        conditions.push(condition);
    }
    if conditions.is_empty() {
        return Ok(None);
    }
    let list = selected.iter().map(|name| quote("column", name)).collect::<Result<Vec<_>, _>>()?.join(", ");
    let (top, limit) = match kind {
        ConnectionKind::Mssql => (format!("TOP {ROW_LIMIT} "), String::new()),
        ConnectionKind::Oracle | ConnectionKind::Db2 | ConnectionKind::Firebird => (String::new(), format!("\nFETCH FIRST {ROW_LIMIT} ROWS ONLY")),
        _ => (String::new(), format!("\nLIMIT {ROW_LIMIT}")),
    };
    // ClickHouse stops the query itself when it runs longer than the per-table timeout.
    let settings = if kind == ConnectionKind::Clickhouse { format!("\nSETTINGS max_execution_time = {}", TIMEOUT_SECS) } else { String::new() };
    let sql = format!("SELECT {top}{list}\nFROM {from}\nWHERE {}{limit}{settings}", conditions.join("\n   OR "));
    Ok(Some(Plan { sql, key, columns: searched }))
}

// ---- telling which cell matched --------------------------------------------------------------------------

/// Finds the needle in a cell's text, as the server did, for the highlight. A cell the server matched by a rule this does not know
/// (a collation that ignores accents) has no highlight, and the row still shows.
pub(in crate::app) struct Matcher {
    regex: Option<regex::Regex>,
    number: Option<f64>,
}

impl Matcher {
    pub(in crate::app) fn new(options: &SearchOptions) -> Self {
        let text = regex::escape(&options.text);
        let pattern = match options.mode {
            MatchMode::Contains => text,
            MatchMode::StartsWith => format!("^{text}"),
            MatchMode::WholeWord => format!("\\b{text}\\b"),
            MatchMode::Regex => options.text.clone(),
        };
        let regex = regex::RegexBuilder::new(&pattern).case_insensitive(!options.case_sensitive).build().ok();
        let number = (options.mode != MatchMode::Regex).then(|| options.text.trim().parse::<f64>().ok()).flatten();
        Self { regex, number }
    }

    /// The part of `text` that matched, `col` being the kind of the column it is in.
    pub(in crate::app) fn find(&self, text: &str, col: ColKind) -> Option<Range<usize>> {
        if col == ColKind::Number {
            return (text.trim().parse::<f64>().ok()? == self.number?).then_some(0..text.len());
        }
        self.regex.as_ref()?.find(text).map(|found| found.range())
    }
}

/// One matched cell of a hit, as shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct Cell {
    pub(in crate::app) column: String,
    pub(in crate::app) kind: ColKind,
    /// The text around the match, cut to a few lines of text (with `…` where it was cut).
    pub(in crate::app) text: String,
    /// The match in `text`.
    pub(in crate::app) range: Range<usize>,
    /// The whole value, when it is short enough to keep: what a table tab is filtered by.
    pub(in crate::app) value: Option<String>,
}

/// One row found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct Hit {
    /// The values of the primary key, in the order of the plan's `key`.
    pub(in crate::app) key: Vec<Option<String>>,
    pub(in crate::app) cells: Vec<Cell>,
}

fn floor(text: &str, mut at: usize) -> usize {
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

fn ceil(text: &str, mut at: usize) -> usize {
    while at < text.len() && !text.is_char_boundary(at) {
        at += 1;
    }
    at
}

/// The cell's text around `range`, with its match moved to fit.
fn snippet(text: &str, range: Range<usize>) -> (String, Range<usize>) {
    if text.len() <= SNIPPET {
        return (text.to_owned(), range);
    }
    let start = floor(text, range.start.saturating_sub(SNIPPET / 4));
    let end = ceil(text, (start + SNIPPET).max(range.end).min(text.len()));
    let head = if start > 0 { "\u{2026}" } else { "" };
    let tail = if end < text.len() { "\u{2026}" } else { "" };
    let shown = format!("{head}{}{tail}", &text[start..end]);
    let offset = head.len();
    (shown, range.start - start + offset..range.end.min(end) - start + offset)
}

/// A row of the answer (the select list of `plan`) as a hit.
pub(in crate::app) fn hit(plan: &Plan, matcher: &Matcher, row: &[Option<String>]) -> Hit {
    let key = (0..plan.key.len()).map(|at| row.get(at).cloned().flatten()).collect();
    let cells = plan
        .columns
        .iter()
        .filter_map(|column| {
            let text = row.get(column.at)?.as_deref()?;
            let range = matcher.find(text, column.kind)?;
            let (shown, range) = snippet(text, range);
            let value = (text.len() <= KEEP).then(|| text.to_owned());
            Some(Cell { column: column.name.clone(), kind: column.kind, text: shown, range, value })
        })
        .collect();
    Hit { key, cells }
}

// ---- the schema's columns in one read -------------------------------------------------------------------

/// A query that answers `(table, column, declared type, 1 when it is part of the primary key)` for every table of the namespace, for
/// the servers whose catalog can say it in one go; `None`: the columns are described table by table.
pub(in crate::app) fn columns_query(kind: ConnectionKind, database: &str, schema: &str) -> Option<String> {
    Some(match kind {
        ConnectionKind::Postgres => format!(
            "SELECT c.relname::text, a.attname::text, format_type(a.atttypid, a.atttypmod), (i.indrelid IS NOT NULL)::int\n\
             FROM pg_catalog.pg_attribute a\n\
             JOIN pg_catalog.pg_class c ON c.oid = a.attrelid\n\
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace\n\
             LEFT JOIN pg_catalog.pg_index i ON i.indrelid = c.oid AND i.indisprimary AND a.attnum = ANY (i.indkey)\n\
             WHERE n.nspname = {} AND c.relkind IN ('r', 'p') AND a.attnum > 0 AND NOT a.attisdropped\n\
             ORDER BY c.relname, a.attnum",
            literal(kind, schema)
        ),
        ConnectionKind::Mysql | ConnectionKind::Mariadb => format!(
            "SELECT TABLE_NAME, COLUMN_NAME, COLUMN_TYPE, (COLUMN_KEY = 'PRI')\nFROM information_schema.COLUMNS\nWHERE TABLE_SCHEMA = {}\nORDER BY TABLE_NAME, ORDINAL_POSITION",
            literal(kind, database)
        ),
        // A ClickHouse "primary key" is a sorting key: many rows share it, so it never picks a row.
        ConnectionKind::Clickhouse => format!("SELECT table, name, type, 0\nFROM system.columns\nWHERE database = {}\nORDER BY table, position", literal(kind, database)),
        _ => return None,
    })
}

/// The answer of [`columns_query`] as the columns of each table.
pub(in crate::app) fn parse_columns(rows: &[Vec<Option<String>>]) -> std::collections::HashMap<String, Vec<TableColumn>> {
    let mut tables: std::collections::HashMap<String, Vec<TableColumn>> = std::collections::HashMap::new();
    for row in rows {
        let [Some(table), Some(name), Some(data_type), key] = &row[..] else { continue };
        let primary_key = key.as_deref().is_some_and(|key| key == "1" || key.eq_ignore_ascii_case("true"));
        tables.entry(table.clone()).or_default().push(TableColumn { name: name.clone(), data_type: data_type.clone(), nullable: true, primary_key, ..TableColumn::default() });
    }
    tables
}

/// Whether a server's refusal says the statement ran past its time limit (PostgreSQL, MySQL, MariaDB, ClickHouse).
pub(in crate::app) fn is_timeout_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    ["statement timeout", "max_execution_time", "max_statement_time", "maximum statement execution time", "execution was interrupted", "timeout exceeded", "timed out"].iter().any(|needle| lower.contains(needle))
}

// ---- opening a hit --------------------------------------------------------------------------------------

/// A value as a literal of a WHERE (a number bare, a boolean as a keyword, a byte string as the engine spells one, the rest quoted).
pub(in crate::app) fn value_literal(dialect: SqlDialect, binary: BinaryLiteral, data_type: &str, text: &str) -> Option<String> {
    use crate::app::results::column_type::{column_type_category, ColumnTypeCategory};
    if column_type_category(data_type) == ColumnTypeCategory::Binary {
        // The text of a byte string is `0x` and hex digits.
        let hex = text.strip_prefix("0x").unwrap_or(text);
        return (!hex.is_empty() && hex.len().is_multiple_of(2) && hex.bytes().all(|byte| byte.is_ascii_hexdigit())).then(|| binary.literal(hex));
    }
    Some(match filter_kind(data_type) {
        SqlFilterColumnKind::Number if is_numeric_literal(text) => text.to_owned(),
        SqlFilterColumnKind::Boolean if text.eq_ignore_ascii_case("true") => "TRUE".to_owned(),
        SqlFilterColumnKind::Boolean if text.eq_ignore_ascii_case("false") => "FALSE".to_owned(),
        _ => sql_string_literal(dialect, text),
    })
}

/// The WHERE that picks the row whose primary key holds `values` (a NULL part is `IS NULL`); `None` when there is no key or a name or
/// value cannot be written safely.
pub(in crate::app) fn key_filter(dialect: SqlDialect, binary: BinaryLiteral, key: &[(String, String)], values: &[Option<String>]) -> Option<String> {
    if key.is_empty() || values.len() < key.len() {
        return None;
    }
    let terms = key
        .iter()
        .zip(values)
        .map(|((column, data_type), value)| {
            let quoted = dialect.checked_quote(column).ok()?;
            Some(match value {
                Some(value) => format!("{quoted} = {}", value_literal(dialect, binary, data_type, value)?),
                None => format!("{quoted} IS NULL"),
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some(terms.join(" AND "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, data_type: &str, primary_key: bool) -> TableColumn {
        TableColumn { name: name.into(), data_type: data_type.into(), nullable: true, primary_key, ..TableColumn::default() }
    }

    fn options(text: &str, mode: MatchMode, case_sensitive: bool) -> SearchOptions {
        SearchOptions { text: text.into(), mode, case_sensitive, ..SearchOptions::default() }
    }

    /// The WHERE of the one text column `note` of `kind`.
    fn condition(kind: ConnectionKind, options: &SearchOptions) -> String {
        let columns = [column("id", "integer", true), column("note", "text", false)];
        let sql = plan(kind, Some("main"), "t", &columns, options).unwrap().unwrap().sql;
        let condition = sql.split("\nWHERE ").nth(1).unwrap().split("\nLIMIT").next().unwrap().to_owned();
        // The column is quoted by its dialect: the tables below say `note`.
        condition.replace("\"note\"", "note").replace("`note`", "note").replace("[note]", "note")
    }

    const ALL: [ConnectionKind; 7] =
        [ConnectionKind::Postgres, ConnectionKind::Mysql, ConnectionKind::Mariadb, ConnectionKind::Sqlite, ConnectionKind::Mssql, ConnectionKind::Clickhouse, ConnectionKind::Duckdb];

    #[test]
    fn sql_server_needles_and_key_values_outside_ascii_are_national_literals_once() {
        let mssql = condition(ConnectionKind::Mssql, &options("Đặng", MatchMode::Contains, false));
        assert_eq!(mssql, "CAST(note AS NVARCHAR(MAX)) COLLATE Latin1_General_CI_AS LIKE N'%Đặng%' ESCAPE '!'");
        let word = condition(ConnectionKind::Mssql, &options("東京", MatchMode::WholeWord, true));
        assert!(word.ends_with("LIKE N'% 東京 %' ESCAPE '!'") && !word.contains("NN'"), "{word}");
        let key = vec![("id".to_owned(), "nvarchar(20)".to_owned()), ("code".to_owned(), "varchar(9)".to_owned())];
        let values = [Some("🙂".to_owned()), Some("Dang".to_owned())];
        assert_eq!(key_filter(SqlDialect::MSSQL, BinaryLiteral::Hex0x, &key, &values).as_deref(), Some("\"id\" = N'🙂' AND \"code\" = 'Dang'"));
        assert_eq!(key_filter(SqlDialect::POSTGRES, BinaryLiteral::Postgres, &key, &values).as_deref(), Some("\"id\" = '🙂' AND \"code\" = 'Dang'"));
    }

    #[test]
    fn identifiers_are_quoted_by_the_dialect_and_the_statement_is_a_limited_select() {
        let columns = [column("id", "integer", true), column("na\"me", "varchar(20)", false)];
        let sql = |kind, qualifier| plan(kind, qualifier, "or`ders", &columns, &options("x", MatchMode::Contains, false)).unwrap().unwrap().sql;
        assert_eq!(sql(ConnectionKind::Postgres, Some("public")), "SELECT \"id\", \"na\"\"me\"\nFROM \"public\".\"or`ders\"\nWHERE \"na\"\"me\" ILIKE '%x%' ESCAPE '!'\nLIMIT 50");
        let mysql = sql(ConnectionKind::Mysql, Some("shop"));
        assert!(mysql.starts_with("SELECT `id`, `na\"me`\nFROM `shop`.`or``ders`\nWHERE CONVERT(`na\"me` USING utf8mb4) COLLATE utf8mb4_general_ci LIKE '%x%' ESCAPE '!'"), "{mysql}");
        assert!(mysql.ends_with("\nLIMIT 50"));
        let mssql = sql(ConnectionKind::Mssql, Some("dbo"));
        assert!(mssql.starts_with("SELECT TOP 50 [id], [na\"me]\nFROM [dbo].[or`ders]\nWHERE CAST([na\"me] AS NVARCHAR(MAX)) COLLATE Latin1_General_CI_AS LIKE N'%x%' ESCAPE '!'"), "{mssql}");
        assert!(!mssql.contains("LIMIT"), "{mssql}");
        // No qualifier: the bare table.
        assert!(sql(ConnectionKind::Sqlite, None).contains("\nFROM \"or`ders\"\n"));
    }

    #[test]
    fn like_wildcards_and_the_escape_character_of_the_needle_are_escaped_and_quotes_are_doubled() {
        for kind in [ConnectionKind::Postgres, ConnectionKind::Mysql, ConnectionKind::Sqlite, ConnectionKind::Duckdb, ConnectionKind::Mssql] {
            let c = condition(kind, &options("50%_off!'s", MatchMode::Contains, false));
            assert!(c.contains("'%50!%!_off!!''s%' ESCAPE '!'"), "{kind:?}: {c}");
        }
        // A backslash is doubled where the server reads it as an escape, and only there.
        assert!(condition(ConnectionKind::Mysql, &options("a\\b", MatchMode::Contains, false)).contains("'%a\\\\b%'"));
        assert!(condition(ConnectionKind::Postgres, &options("a\\b", MatchMode::Contains, false)).contains("'%a\\b%'"));
        // ClickHouse's position takes the text, not a pattern: nothing to escape but the quote and the backslash.
        assert_eq!(condition(ConnectionKind::Clickhouse, &options("50%_\\'", MatchMode::Contains, true)), "positionUTF8(note, '50%_\\\\''') > 0");
    }

    /// ClickHouse takes no ESCAPE clause: the pattern escapes `%`, `_` and itself with a backslash (doubled in the
    /// literal, as every backslash there). The modes that ask it for a LIKE are the position and regex ones today.
    #[test]
    fn a_clickhouse_like_pattern_escapes_with_a_backslash_and_has_no_escape_clause() {
        assert_eq!(like_pattern(ConnectionKind::Clickhouse, "%", "50%_off\\'", "%"), r"'%50\\%\\_off\\\\''%'");
        assert_eq!(like_pattern(ConnectionKind::Clickhouse, "", "ab", "%"), "'ab%'");
        assert_eq!(like(ConnectionKind::Clickhouse, "note", &like_pattern(ConnectionKind::Clickhouse, "% ", "a_", " %"), true), r"note LIKE '% a\\_ %'");
        // The others still say ESCAPE.
        assert_eq!(like_pattern(ConnectionKind::Mysql, "%", "a_", "%"), "'%a!_%' ESCAPE '!'");
    }

    #[test]
    fn contains_and_starts_with_per_dialect_and_case() {
        let on = |kind, mode, cs| condition(kind, &options("ab", mode, cs));
        assert_eq!(on(ConnectionKind::Postgres, MatchMode::Contains, false), "note ILIKE '%ab%' ESCAPE '!'");
        assert_eq!(on(ConnectionKind::Postgres, MatchMode::Contains, true), "note LIKE '%ab%' ESCAPE '!'");
        assert_eq!(on(ConnectionKind::Postgres, MatchMode::StartsWith, false), "note ILIKE 'ab%' ESCAPE '!'");
        assert_eq!(on(ConnectionKind::Duckdb, MatchMode::Contains, false), "note ILIKE '%ab%' ESCAPE '!'");
        assert_eq!(on(ConnectionKind::Mariadb, MatchMode::Contains, true), "CONVERT(note USING utf8mb4) COLLATE utf8mb4_bin LIKE '%ab%' ESCAPE '!'");
        assert_eq!(on(ConnectionKind::Mysql, MatchMode::StartsWith, false), "CONVERT(note USING utf8mb4) COLLATE utf8mb4_general_ci LIKE 'ab%' ESCAPE '!'");
        assert_eq!(on(ConnectionKind::Sqlite, MatchMode::Contains, false), "note LIKE '%ab%' ESCAPE '!'");
        assert_eq!(on(ConnectionKind::Sqlite, MatchMode::Contains, true), "instr(note, 'ab') > 0");
        assert_eq!(on(ConnectionKind::Sqlite, MatchMode::StartsWith, true), "instr(note, 'ab') = 1");
        assert_eq!(on(ConnectionKind::Mssql, MatchMode::Contains, true), "CAST(note AS NVARCHAR(MAX)) COLLATE Latin1_General_CS_AS LIKE N'%ab%' ESCAPE '!'");
        assert_eq!(on(ConnectionKind::Clickhouse, MatchMode::Contains, false), "positionCaseInsensitiveUTF8(note, 'ab') > 0");
        assert_eq!(on(ConnectionKind::Clickhouse, MatchMode::Contains, true), "positionUTF8(note, 'ab') > 0");
        assert_eq!(on(ConnectionKind::Clickhouse, MatchMode::StartsWith, true), "startsWith(note, 'ab')");
        assert_eq!(on(ConnectionKind::Clickhouse, MatchMode::StartsWith, false), "positionCaseInsensitiveUTF8(note, 'ab') = 1");
    }

    #[test]
    fn oracle_upper_cases_both_sides_has_its_own_regexp_and_fetches_first_rows() {
        let columns = [column("ID", "NUMBER(10)", true), column("NOTE", "VARCHAR2(40 CHAR)", false), column("DOC", "CLOB", false), column("J", "JSON", false)];
        let find = |options: &SearchOptions| plan(ConnectionKind::Oracle, Some("SHOP"), "T", &columns, options).unwrap().unwrap().sql;
        let sql = find(&options("a_b", MatchMode::Contains, false));
        assert!(sql.starts_with("SELECT \"ID\", \"NOTE\", \"DOC\"\nFROM \"SHOP\".\"T\"\nWHERE "), "{sql}");
        assert!(sql.contains("UPPER(\"NOTE\") LIKE UPPER('%a!_b%') ESCAPE '!'\n   OR UPPER(\"DOC\") LIKE UPPER('%a!_b%') ESCAPE '!'"), "{sql}");
        assert!(sql.ends_with("\nFETCH FIRST 50 ROWS ONLY") && !sql.contains("LIMIT"), "{sql}");
        assert!(find(&options("ab", MatchMode::StartsWith, true)).contains("\"NOTE\" LIKE 'ab%' ESCAPE '!'"));
        assert!(find(&options("a(b)", MatchMode::Regex, false)).contains("REGEXP_LIKE(\"NOTE\", 'a(b)', 'i')"));
        assert!(find(&options("a(b)", MatchMode::Regex, true)).contains("REGEXP_LIKE(\"NOTE\", 'a(b)', 'c')"));
        // No word boundary in Oracle's regular expressions, and its CONCAT takes two arguments: the word is looked for between spaces.
        assert!(find(&options("ab", MatchMode::WholeWord, true)).contains("(' ' || \"NOTE\" || ' ') LIKE '% ab %' ESCAPE '!'"));
        let json = SearchOptions { json: true, ..options("x", MatchMode::Contains, true) };
        assert!(find(&json).contains("JSON_SERIALIZE(\"J\" RETURNING CLOB) LIKE '%x%' ESCAPE '!'"));
        assert!(supports_regex(ConnectionKind::Oracle));
    }

    #[test]
    fn db2_upper_cases_both_sides_has_no_regex_and_fetches_first_rows() {
        let columns = [column("ID", "INTEGER", true), column("NOTE", "VARCHAR(40)", false), column("DOC", "CLOB(1048576)", false), column("D", "DATE", false)];
        let find = |options: &SearchOptions| plan(ConnectionKind::Db2, Some("SHOP"), "T", &columns, options).unwrap().unwrap().sql;
        let sql = find(&options("a_b", MatchMode::Contains, false));
        assert!(sql.starts_with("SELECT \"ID\", \"NOTE\", \"DOC\"\nFROM \"SHOP\".\"T\"\nWHERE "), "{sql}");
        assert!(sql.contains("UPPER(\"NOTE\") LIKE UPPER('%a!_b%') ESCAPE '!'\n   OR UPPER(\"DOC\") LIKE UPPER('%a!_b%') ESCAPE '!'"), "{sql}");
        assert!(sql.ends_with("\nFETCH FIRST 50 ROWS ONLY") && !sql.contains("LIMIT"), "{sql}");
        assert!(find(&options("ab", MatchMode::StartsWith, true)).contains("\"NOTE\" LIKE 'ab%' ESCAPE '!'"));
        assert!(find(&options("ab", MatchMode::WholeWord, true)).contains("(' ' || \"NOTE\" || ' ') LIKE '% ab %' ESCAPE '!'"));
        assert!(!supports_regex(ConnectionKind::Db2));
        assert!(plan(ConnectionKind::Db2, Some("SHOP"), "T", &columns, &options("a", MatchMode::Regex, true)).is_err());
    }

    #[test]
    fn firebird_upper_cases_both_sides_has_no_regex_and_fetches_first_rows() {
        let columns = [column("ID", "INTEGER", true), column("NOTE", "VARCHAR(40)", false), column("DOC", "BLOB SUB_TYPE TEXT", false), column("PIC", "BLOB SUB_TYPE BINARY", false)];
        let find = |options: &SearchOptions| plan(ConnectionKind::Firebird, None, "T", &columns, options).unwrap().unwrap().sql;
        let sql = find(&options("a_b", MatchMode::Contains, false));
        // A text blob is searched like a text column (the binary one is not), and no schema qualifies the table.
        assert!(sql.starts_with("SELECT \"ID\", \"NOTE\", \"DOC\"\nFROM \"T\"\nWHERE "), "{sql}");
        assert!(sql.contains("UPPER(\"NOTE\") LIKE UPPER('%a!_b%') ESCAPE '!'\n   OR UPPER(\"DOC\") LIKE UPPER('%a!_b%') ESCAPE '!'"), "{sql}");
        assert!(sql.ends_with("\nFETCH FIRST 50 ROWS ONLY") && !sql.contains("LIMIT"), "{sql}");
        assert!(find(&options("ab", MatchMode::WholeWord, true)).contains("(' ' || \"NOTE\" || ' ') LIKE '% ab %' ESCAPE '!'"));
        assert!(!supports_regex(ConnectionKind::Firebird));
        assert!(plan(ConnectionKind::Firebird, None, "T", &columns, &options("a", MatchMode::Regex, true)).is_err());
    }

    #[test]
    fn trino_upper_cases_both_sides_casts_to_varchar_and_matches_with_regexp_like() {
        let columns = [column("id", "bigint", false), column("note", "varchar(40)", false), column("doc", "json", false), column("tags", "array(varchar) (read-only)", false)];
        let find = |options: &SearchOptions| plan(ConnectionKind::Trino, Some("sales"), "t", &columns, options).unwrap().unwrap().sql;
        let sql = find(&SearchOptions { json: true, ..options("a_b", MatchMode::Contains, false) });
        assert!(sql.starts_with("SELECT \"note\", \"doc\"\nFROM \"sales\".\"t\"\nWHERE "), "{sql}");
        assert!(sql.contains("UPPER(\"note\") LIKE UPPER('%a!_b%') ESCAPE '!'\n   OR UPPER(json_format(\"doc\")) LIKE UPPER('%a!_b%') ESCAPE '!'"), "{sql}");
        assert!(sql.ends_with("\nLIMIT 50"), "{sql}");
        let on = |cs| condition(ConnectionKind::Trino, &options("a.b", MatchMode::WholeWord, cs));
        assert_eq!(on(false), "regexp_like(note, '(?i)\\ba\\.b\\b')");
        assert_eq!(on(true), "regexp_like(note, '\\ba\\.b\\b')");
        assert_eq!(condition(ConnectionKind::Trino, &options("^a'$", MatchMode::Regex, true)), "regexp_like(note, '^a''$')");
        assert!(supports_regex(ConnectionKind::Trino));
    }

    #[test]
    fn whole_word_is_a_word_boundary_where_there_are_regular_expressions_and_the_value_between_spaces_elsewhere() {
        let on = |kind, cs| condition(kind, &options("a.b", MatchMode::WholeWord, cs));
        assert_eq!(on(ConnectionKind::Postgres, false), "note ~* '\\ya\\.b\\y'");
        assert_eq!(on(ConnectionKind::Postgres, true), "note ~ '\\ya\\.b\\y'");
        assert_eq!(on(ConnectionKind::Mysql, true), "CONVERT(note USING utf8mb4) COLLATE utf8mb4_bin REGEXP '\\\\ba\\\\.b\\\\b'");
        assert_eq!(on(ConnectionKind::Clickhouse, false), "match(note, '(?i)\\\\ba\\\\.b\\\\b')");
        assert_eq!(on(ConnectionKind::Duckdb, false), "regexp_matches(note, '\\ba\\.b\\b', 'i')");
        assert_eq!(on(ConnectionKind::Duckdb, true), "regexp_matches(note, '\\ba\\.b\\b')");
        assert_eq!(on(ConnectionKind::Sqlite, true), "instr(' ' || note || ' ', ' a.b ') > 0");
        assert_eq!(on(ConnectionKind::Sqlite, false), "(' ' || note || ' ') LIKE '% a.b %' ESCAPE '!'");
        assert_eq!(on(ConnectionKind::Mssql, false), "CONCAT(N' ', CAST(note AS NVARCHAR(MAX)), N' ') COLLATE Latin1_General_CI_AS LIKE N'% a.b %' ESCAPE '!'");
    }

    #[test]
    fn a_regex_goes_to_the_servers_that_have_one_and_is_refused_by_the_others() {
        let on = |kind, cs| condition(kind, &options("^a[0-9]+'$", MatchMode::Regex, cs));
        assert_eq!(on(ConnectionKind::Postgres, false), "note ~* '^a[0-9]+''$'");
        assert_eq!(on(ConnectionKind::Postgres, true), "note ~ '^a[0-9]+''$'");
        assert_eq!(on(ConnectionKind::Mysql, false), "CONVERT(note USING utf8mb4) COLLATE utf8mb4_general_ci REGEXP '^a[0-9]+''$'");
        assert_eq!(on(ConnectionKind::Clickhouse, true), "match(note, '^a[0-9]+''$')");
        assert_eq!(on(ConnectionKind::Duckdb, false), "regexp_matches(note, '^a[0-9]+''$', 'i')");
        let columns = [column("note", "text", false)];
        for kind in [ConnectionKind::Sqlite, ConnectionKind::Mssql] {
            assert!(!supports_regex(kind));
            assert!(plan(kind, None, "t", &columns, &options("a", MatchMode::Regex, false)).unwrap_err().contains("not supported"));
        }
        assert!(ALL.iter().filter(|kind| supports_regex(**kind)).count() == 5);
    }

    #[test]
    fn numbers_are_compared_by_value_only_when_the_text_is_a_number_and_json_only_when_asked_for() {
        let columns = [column("id", "bigint", true), column("qty", "numeric(10,2)", false), column("doc", "jsonb", false), column("title", "varchar(40)", false), column("born", "date", false), column("raw", "bytea", false)];
        let sql = |text: &str, json: bool| {
            let options = SearchOptions { text: text.into(), json, ..SearchOptions::default() };
            plan(ConnectionKind::Postgres, Some("public"), "t", &columns, &options).unwrap().unwrap()
        };
        let number = sql("42.5", false);
        assert_eq!(number.sql, "SELECT \"id\", \"qty\", \"title\"\nFROM \"public\".\"t\"\nWHERE \"id\" = 42.5\n   OR \"qty\" = 42.5\n   OR \"title\" ILIKE '%42.5%' ESCAPE '!'\nLIMIT 50");
        assert_eq!(number.key, [("id".to_owned(), "bigint".to_owned())]);
        assert_eq!(number.columns.iter().map(|column| (column.name.as_str(), column.at)).collect::<Vec<_>>(), [("id", 0), ("qty", 1), ("title", 2)]);
        // Not a number: the numeric columns are left out (no cast).
        assert!(!sql("abc", false).sql.contains("\"qty\""));
        // JSON: cast to text, and only when asked for.
        assert!(!sql("abc", false).sql.contains("\"doc\""));
        assert!(sql("abc", true).sql.contains("CAST(\"doc\" AS text) ILIKE '%abc%' ESCAPE '!'"));
        for (kind, cast) in [
            (ConnectionKind::Mysql, "CONVERT(CAST(`doc` AS CHAR) USING utf8mb4) COLLATE utf8mb4_general_ci LIKE"),
            (ConnectionKind::Mssql, "CAST([doc] AS NVARCHAR(MAX)) COLLATE Latin1_General_CI_AS LIKE"),
            (ConnectionKind::Clickhouse, "positionCaseInsensitiveUTF8(toString(`doc`)"),
            (ConnectionKind::Duckdb, "CAST(\"doc\" AS VARCHAR) ILIKE"),
        ] {
            let options = SearchOptions { text: "abc".into(), json: true, ..SearchOptions::default() };
            let planned = plan(kind, None, "t", &columns, &options).unwrap().unwrap();
            assert!(planned.sql.contains(cast), "{kind:?}: {}", planned.sql);
        }
        // A regex is not asked of numbers.
        let regex = SearchOptions { text: "4.".into(), mode: MatchMode::Regex, ..SearchOptions::default() };
        assert!(!plan(ConnectionKind::Postgres, None, "t", &columns, &regex).unwrap().unwrap().sql.contains("\"qty\""));
    }

    #[test]
    fn a_table_with_nothing_to_search_has_no_statement_and_bad_input_is_refused() {
        let dates = [column("id", "integer", true), column("born", "date", false), column("raw", "blob", false)];
        assert_eq!(plan(ConnectionKind::Mysql, Some("shop"), "t", &dates, &options("abc", MatchMode::Contains, false)), Ok(None));
        let text = [column("note", "text", false)];
        assert!(plan(ConnectionKind::Mysql, None, "t", &text, &options("", MatchMode::Contains, false)).is_err());
        assert!(plan(ConnectionKind::Mysql, None, "t", &text, &options("a\0b", MatchMode::Contains, false)).unwrap_err().contains("NUL"));
        // A name is quoted by its dialect (ClickHouse reads a backslash inside quotes as an escape), never spliced.
        let sql = plan(ConnectionKind::Clickhouse, Some("db"), "a\\b`c", &text, &options("x", MatchMode::Contains, false)).unwrap().unwrap().sql;
        assert!(sql.contains("FROM `db`.`a\\\\b``c`"), "{sql}");
        assert!(plan(ConnectionKind::Redis, None, "t", &text, &options("x", MatchMode::Contains, false)).is_err());
    }

    #[test]
    fn column_types_are_searched_as_text_number_or_json() {
        for text in ["text", "varchar(20)", "character varying", "TEXT", "Nullable(String)", "LowCardinality(String)", "nvarchar(max)", "char(3)", "longtext", "citext", "FixedString(4)"] {
            assert_eq!(column_kind(text), Some(ColKind::Text), "{text}");
        }
        for number in ["integer", "bigint", "numeric(10,2)", "double precision", "decimal", "INT", "Float64", "UInt32", "smallint"] {
            assert_eq!(column_kind(number), Some(ColKind::Number), "{number}");
        }
        for json in ["json", "jsonb", "JSON"] {
            assert_eq!(column_kind(json), Some(ColKind::Json), "{json}");
        }
        for skipped in ["date", "timestamp", "uuid", "bytea", "blob", "boolean", "text[]", "integer[]", "inet", "enum('a','b')", ""] {
            assert_eq!(column_kind(skipped), None, "{skipped}");
        }
    }

    #[test]
    fn the_matcher_finds_the_needle_the_way_the_mode_says_and_the_hit_keeps_a_snippet_around_it() {
        let find = |text: &str, mode, cs, cell: &str| Matcher::new(&options(text, mode, cs)).find(cell, ColKind::Text);
        assert_eq!(find("bc", MatchMode::Contains, false, "aBcd"), Some(1..3));
        assert_eq!(find("bc", MatchMode::Contains, true, "aBcd"), None);
        assert_eq!(find("a.c", MatchMode::Contains, false, "abc a.c"), Some(4..7), "the dot is not a wildcard");
        assert_eq!(find("bc", MatchMode::StartsWith, false, "abc"), None);
        assert_eq!(find("ab", MatchMode::StartsWith, false, "abc"), Some(0..2));
        assert_eq!(find("ab", MatchMode::WholeWord, false, "cab ab, x"), Some(4..6));
        assert_eq!(find("a+", MatchMode::Regex, false, "xaay"), Some(1..3));
        assert_eq!(find("(", MatchMode::Regex, false, "x("), None, "a pattern that does not compile highlights nothing");
        assert_eq!(Matcher::new(&options("42", MatchMode::Contains, false)).find("42.0", ColKind::Number), Some(0..4));
        assert_eq!(Matcher::new(&options("42", MatchMode::Contains, false)).find("43", ColKind::Number), None);
        // A hit: the primary key, the cells that matched, and a long cell cut around its match with the match moved to fit.
        let columns = [column("id", "integer", true), column("note", "text", false), column("other", "text", false)];
        let opts = options("needle", MatchMode::Contains, false);
        let planned = plan(ConnectionKind::Postgres, None, "t", &columns, &opts).unwrap().unwrap();
        let long = format!("{}needle{}", "x".repeat(500), "y".repeat(500));
        let found = hit(&planned, &Matcher::new(&opts), &[Some("7".into()), Some(long), Some("nothing".into())]);
        assert_eq!(found.key, [Some("7".to_owned())]);
        assert_eq!(found.cells.len(), 1);
        let cell = &found.cells[0];
        assert_eq!(&cell.text[cell.range.clone()], "needle");
        assert!(cell.text.starts_with('\u{2026}') && cell.text.ends_with('\u{2026}') && cell.text.len() < 200, "{}", cell.text.len());
        assert!(cell.value.is_some(), "1006 bytes are kept whole");
        // Multi-byte text is cut on a character boundary.
        let wide = format!("{}needle", "\u{00E9}".repeat(300));
        let found = hit(&planned, &Matcher::new(&opts), &[None, Some(wide), None]);
        assert_eq!(found.key, [None]);
        assert_eq!(&found.cells[0].text[found.cells[0].range.clone()], "needle");
    }

    #[test]
    fn the_sqlite_statements_find_what_they_say_on_a_real_database() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, note TEXT, qty INTEGER);
             INSERT INTO t (note, qty) VALUES ('Hello World', 1), ('hello_world', 2), ('50% off', 3), ('50 off', 42), ('the cat sat', 5), ('concat', 6), ('it''s', 7), ('say !hi', 8), ('Hi, cat.', 9);",
        )
        .unwrap();
        let columns = [column("id", "integer", true), column("note", "text", false), column("qty", "integer", false)];
        let found = |text: &str, mode, cs| -> Vec<i64> {
            let planned = plan(ConnectionKind::Sqlite, None, "t", &columns, &options(text, mode, cs)).unwrap().unwrap();
            let mut statement = db.prepare(&planned.sql).unwrap();
            let mut ids: Vec<i64> = statement.query_map([], |row| row.get(0)).unwrap().map(Result::unwrap).collect();
            ids.sort();
            ids
        };
        assert_eq!(found("hello", MatchMode::Contains, false), [1, 2]);
        assert_eq!(found("hello", MatchMode::Contains, true), [2], "case matters");
        assert_eq!(found("Hello", MatchMode::Contains, true), [1]);
        assert_eq!(found("50%", MatchMode::Contains, false), [3], "a percent sign is a character, not a wildcard");
        assert_eq!(found("o_w", MatchMode::Contains, false), [2], "an underscore is a character too");
        assert_eq!(found("it's", MatchMode::Contains, false), [7]);
        assert_eq!(found("!hi", MatchMode::Contains, false), [8], "so is the escape character");
        assert_eq!(found("cat", MatchMode::WholeWord, false), [5], "concat is not the word cat, and without a regex only spaces bound a word");
        assert_eq!(found("cat", MatchMode::WholeWord, true), [5], "the word as written, with a space around it");
        assert_eq!(found("hello", MatchMode::StartsWith, false), [1, 2]);
        assert_eq!(found("hello", MatchMode::StartsWith, true), [2]);
        assert!(found("world", MatchMode::StartsWith, true).is_empty());
        assert_eq!(found("42", MatchMode::Contains, false), [4], "a number is found by value, in the number column and as text");
    }

    #[test]
    fn numbers_are_decided_on_the_base_type_not_on_a_word_in_it() {
        for text in ["int4range", "money", "enum('internal')", "Enum8('a' = 1, 'b' = 2)", "serial_number", "interval", "point", "tsrange", "int4multirange", "uuid"] {
            assert_eq!(column_kind(text), None, "{text}");
        }
        for number in ["int", "bigint unsigned", "Nullable(Int32)", "double precision", "numeric(10,2)", "smallserial", "tinyint(1)", "UInt8"] {
            assert_eq!(column_kind(number), Some(ColKind::Number), "{number}");
        }
    }

    #[test]
    fn mysql_without_word_boundaries_looks_for_the_word_between_spaces_and_sql_server_escapes_brackets() {
        let legacy = SearchOptions { text: "a.b".into(), mode: MatchMode::WholeWord, legacy_regex: true, ..SearchOptions::default() };
        assert_eq!(condition(ConnectionKind::Mysql, &legacy), "CONVERT(CONCAT(' ', note, ' ') USING utf8mb4) COLLATE utf8mb4_general_ci LIKE '% a.b %' ESCAPE '!'");
        // MariaDB keeps its word boundary, and a regex stays a regex on 5.7.
        assert!(condition(ConnectionKind::Mariadb, &legacy).contains("REGEXP"));
        let regex = SearchOptions { text: "a+".into(), mode: MatchMode::Regex, legacy_regex: true, ..SearchOptions::default() };
        assert!(condition(ConnectionKind::Mysql, &regex).contains("REGEXP 'a+'"));
        assert!(condition(ConnectionKind::Mssql, &options("a[b]%", MatchMode::Contains, false)).contains("N'%a![b]!%%' ESCAPE '!'"));
    }

    #[test]
    fn clickhouse_stops_the_query_itself_and_postgres_literals_double_a_quote_and_keep_a_backslash() {
        let columns = [column("note", "String", false)];
        let sql = plan(ConnectionKind::Clickhouse, Some("db"), "t", &columns, &options("x", MatchMode::Contains, false)).unwrap().unwrap().sql;
        assert!(sql.ends_with("\nLIMIT 50\nSETTINGS max_execution_time = 5"), "{sql}");
        assert!(!plan(ConnectionKind::Postgres, None, "t", &columns, &options("x", MatchMode::Contains, false)).unwrap().unwrap().sql.contains("SETTINGS"));
        assert_eq!(condition(ConnectionKind::Postgres, &options("a\\'b", MatchMode::Contains, false)), "note ILIKE '%a\\''b%' ESCAPE '!'");
    }

    #[test]
    fn the_columns_of_a_schema_are_read_in_one_query_where_the_catalog_can_say_it() {
        let pg = columns_query(ConnectionKind::Postgres, "warehouse", "pub'lic").unwrap();
        assert!(pg.contains("n.nspname = 'pub''lic'") && pg.contains("format_type(a.atttypid, a.atttypmod)") && pg.contains("indisprimary"), "{pg}");
        let mysql = columns_query(ConnectionKind::Mysql, "sh\\op", "").unwrap();
        assert!(mysql.contains("TABLE_SCHEMA = 'sh\\\\op'") && mysql.contains("COLUMN_KEY = 'PRI'"), "{mysql}");
        assert_eq!(columns_query(ConnectionKind::Mariadb, "d", ""), columns_query(ConnectionKind::Mysql, "d", ""));
        assert!(columns_query(ConnectionKind::Clickhouse, "d", "").unwrap().contains("system.columns"));
        for kind in [ConnectionKind::Sqlite, ConnectionKind::Mssql, ConnectionKind::Duckdb] {
            assert_eq!(columns_query(kind, "d", "s"), None, "{kind:?} describes table by table");
        }
        let rows = vec![
            fd_row(&["orders", "id", "bigint", "1"]),
            fd_row(&["orders", "note", "character varying(20)", "0"]),
            fd_row(&["customers", "email", "text", "false"]),
            vec![Some("broken".into())],
        ];
        let tables = parse_columns(&rows);
        assert_eq!(tables.len(), 2);
        assert_eq!(tables["orders"].iter().map(|column| (column.name.as_str(), column.data_type.as_str(), column.primary_key)).collect::<Vec<_>>(), [("id", "bigint", true), ("note", "character varying(20)", false)]);
        assert!(!tables["customers"][0].primary_key);
    }

    fn fd_row(values: &[&str]) -> Vec<Option<String>> {
        values.iter().map(|value| Some((*value).to_owned())).collect()
    }

    #[test]
    fn a_servers_refusal_that_says_it_ran_too_long_is_a_timeout() {
        for message in [
            "canceling statement due to statement timeout",
            "Query execution was interrupted, maximum statement execution time exceeded",
            "Query execution was interrupted (max_statement_time exceeded)",
            "Code: 159. DB::Exception: Timeout exceeded: elapsed 5.1 seconds, maximum: 5. (TIMEOUT_EXCEEDED)",
        ] {
            assert!(is_timeout_message(message), "{message}");
        }
        assert!(!is_timeout_message("canceling statement due to user request"));
        assert!(!is_timeout_message("permission denied for table orders"));
    }

    #[test]
    fn a_hit_is_picked_by_its_whole_key_written_the_way_the_session_reads_it() {
        let key = |parts: &[(&str, &str)]| -> Vec<(String, String)> { parts.iter().map(|(name, ty)| ((*name).to_owned(), (*ty).to_owned())).collect() };
        let values = |parts: &[Option<&str>]| -> Vec<Option<String>> { parts.iter().map(|value| value.map(str::to_owned)).collect() };
        let pg = SqlDialect::POSTGRES;
        // Composite: a number bare, text quoted, a date quoted.
        let composite = key(&[("org", "integer"), ("code", "text"), ("day", "date")]);
        assert_eq!(
            key_filter(pg, BinaryLiteral::Postgres, &composite, &values(&[Some("3"), Some("it's"), Some("2024-05-01")])).as_deref(),
            Some("\"org\" = 3 AND \"code\" = 'it''s' AND \"day\" = '2024-05-01'")
        );
        // A NULL part is IS NULL, never = NULL.
        assert_eq!(key_filter(pg, BinaryLiteral::Postgres, &composite, &values(&[Some("3"), None, Some("2024-05-01")])).as_deref(), Some("\"org\" = 3 AND \"code\" IS NULL AND \"day\" = '2024-05-01'"));
        // Binary keys: the text of a byte string is 0x + hex, spelled as the engine spells it.
        let binary = key(&[("id", "binary(16)")]);
        assert_eq!(key_filter(SqlDialect::MYSQL, BinaryLiteral::HexString, &binary, &values(&[Some("0xdeadbeef")])).as_deref(), Some("`id` = X'deadbeef'"));
        assert_eq!(key_filter(pg, BinaryLiteral::Postgres, &key(&[("id", "bytea")]), &values(&[Some("0xdeadbeef")])).as_deref(), Some("\"id\" = decode('deadbeef', 'hex')"));
        assert_eq!(key_filter(SqlDialect::MSSQL, BinaryLiteral::Hex0x, &key(&[("id", "varbinary(8)")]), &values(&[Some("0x0a")])).as_deref(), Some("\"id\" = 0x0a"));
        // Text that is not hex is refused, not spliced.
        assert_eq!(key_filter(pg, BinaryLiteral::Postgres, &binary, &values(&[Some("0x'; DROP")])), None);
        // The session's dialect decides the quoting: MySQL reads a backslash as an escape, PostgreSQL does not.
        assert_eq!(key_filter(SqlDialect::MYSQL, BinaryLiteral::HexString, &key(&[("c", "varchar(9)")]), &values(&[Some("a\\b")])).as_deref(), Some("`c` = 'a\\\\b'"));
        assert_eq!(key_filter(pg, BinaryLiteral::Postgres, &key(&[("c", "varchar(9)")]), &values(&[Some("a\\b")])).as_deref(), Some("\"c\" = 'a\\b'"));
        // No key, or a name that cannot be quoted: nothing.
        assert_eq!(key_filter(pg, BinaryLiteral::Postgres, &[], &[]), None);
        assert_eq!(key_filter(SqlDialect::CLICKHOUSE, BinaryLiteral::ClickHouse, &key(&[("a\\b", "int")]), &values(&[Some("1")])), None);
        // A boolean key is a keyword.
        assert_eq!(key_filter(pg, BinaryLiteral::Postgres, &key(&[("on", "boolean")]), &values(&[Some("true")])).as_deref(), Some("\"on\" = TRUE"));
    }
}
