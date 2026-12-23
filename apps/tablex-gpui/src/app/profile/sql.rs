//! The statements of Column Profile (no GPUI, no driver): what each kind of column is asked, per dialect.
//!
//! Every statement is one read-only SELECT over **one column** (a wide table streams in column by column) of a [`Source`]: the table
//! itself, or a sample of it. Identifiers are quoted by the connection kind's `DdlDialect`, text literals by
//! `sql_filter::sql_string_literal`; nothing the user typed is ever spliced in (the table and column names come from the catalog).
//!
//! A table of at most [`SAMPLE_ABOVE`] rows is read whole. A bigger one is profiled on a sample of [`SAMPLE_ROWS`] rows, until the
//! user asks for all of its rows:
//!
//! | kind | sample |
//! |---|---|
//! | PostgreSQL, SQL Server (tables, size known) | `TABLESAMPLE` with a fixed seed, capped with `LIMIT` / `TOP` |
//! | DuckDB | `USING SAMPLE reservoir(n ROWS)` with a fixed seed |
//! | Oracle (tables, size known) | `SAMPLE BLOCK (p) SEED (1)`, capped with `FETCH FIRST n ROWS ONLY` |
//! | Db2, Firebird, MySQL, MariaDB, SQLite, ClickHouse (and views) | the first `n` rows, in no order (Db2, Firebird: `FETCH FIRST n ROWS ONLY`) |
//!
//! Oracle writes no `AS` before a table or derived table alias, and its `FETCH FIRST` goes after the `ORDER BY` (Db2's too).
//!
//! The distinct count is exact, except over all the rows of a table bigger than [`SAMPLE_ABOVE`] on an engine that has an
//! approximate one (ClickHouse `uniq`, DuckDB `approx_count_distinct`). The median is the lower median, read with `ORDER BY ... OFFSET`.

use crate::app::results::column_type::{base_type_head, value_kind, ValueKind};
use crate::connections::ConnectionKind;
use crate::sql_ddl::{dialect_for, ident, table_sql, DdlDialect, TableId};
use crate::sql_filter::{sql_national_literal, sql_string_literal};
use crate::sql_table::SqlDialect;

/// The rows of a sample.
pub(in crate::app) const SAMPLE_ROWS: u64 = 100_000;
/// A table with at most this many rows is read whole; a bigger one is sampled (unless all its rows are asked for).
pub(in crate::app) const SAMPLE_ABOVE: u64 = 1_000_000;
/// The values listed with their counts.
pub(in crate::app) const TOP: u64 = 10;
/// The bars of a histogram, at most.
pub(in crate::app) const BUCKETS: u64 = 20;
/// The server's own limit on a statement, in seconds (the driver call is cancelled by the same time, a little later).
pub(in crate::app) const STATEMENT_SECS: u64 = 120;

/// What a column is asked, decided on its declared type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum Kind {
    /// Integers, decimals, floats: min, max, average, median, histogram.
    Number,
    /// Dates and timestamps (not times of day): min, max, average, median, histogram.
    Date,
    /// Character strings: min, max, lengths.
    Text,
    /// Booleans: counts and the values.
    Boolean,
    /// Everything else that can be written as text (uuids, enums, json, arrays, times of day): counts and the values.
    Other,
    /// Bytes and what cannot be compared (blobs, xml, SQL Server's legacy text types): only the counts.
    Opaque,
}

/// The kind of a column of `kind`'s engine declared as `data_type`.
pub(in crate::app) fn kind_of(kind: ConnectionKind, data_type: &str) -> Kind {
    use crate::app::results::column_type::{column_type_category, ColumnTypeCategory};
    let head = base_type_head(data_type);
    let head = head.as_str();
    if kind == ConnectionKind::Mssql && matches!(head, "text" | "ntext" | "image" | "xml" | "geography" | "geometry" | "hierarchyid" | "sql_variant") {
        return Kind::Opaque;
    }
    // Oracle cannot `COUNT(DISTINCT)`, `MIN` or `GROUP BY` a LOB, a `long`, a `raw`, XML or a JSON document.
    if kind == ConnectionKind::Oracle && matches!(head, "clob" | "nclob" | "blob" | "long" | "raw" | "xmltype" | "json" | "bfile" | "anydata") {
        return Kind::Opaque;
    }
    // Db2 cannot `COUNT(DISTINCT)`, `MIN` or `GROUP BY` a LOB or XML.
    if kind == ConnectionKind::Db2 && matches!(head, "clob" | "dbclob" | "blob" | "xml") {
        return Kind::Opaque;
    }
    // Firebird cannot `COUNT(DISTINCT)`, `MIN`, `GROUP BY` or `ORDER BY` a blob, text or not.
    if kind == ConnectionKind::Firebird && data_type.trim_start().to_ascii_lowercase().starts_with("blob") {
        return Kind::Opaque;
    }
    // Trino cannot cast an array, a map, a row or a sketch to text, and compares none of them.
    if kind == ConnectionKind::Trino && (head.ends_with("[]") || matches!(head, "array" | "map" | "row" | "hyperloglog" | "p4hyperloglog" | "qdigest" | "tdigest" | "setdigest")) {
        return Kind::Opaque;
    }
    if column_type_category(data_type) == ColumnTypeCategory::Binary || matches!(head, "geometry" | "geography") {
        return Kind::Opaque;
    }
    if matches!(head, "date" | "date32" | "timestamp" | "timestamptz" | "datetime" | "datetime2" | "datetime64" | "smalldatetime" | "datetimeoffset") {
        return Kind::Date;
    }
    // DuckDB's wider and unsigned integers are not in the editor's list.
    if matches!(head, "hugeint" | "uhugeint" | "ubigint" | "uinteger" | "usmallint" | "utinyint") {
        return Kind::Number;
    }
    match value_kind(data_type) {
        ValueKind::Integer | ValueKind::Decimal | ValueKind::Float => return Kind::Number,
        ValueKind::Boolean => return Kind::Boolean,
        _ => {}
    }
    match crate::app::find_data::sql::column_kind(data_type) {
        Some(crate::app::find_data::sql::ColKind::Text) => Kind::Text,
        _ => Kind::Other,
    }
}

/// How much of a table the statements read.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(in crate::app) enum Sample {
    Whole,
    /// `limit` rows; `percent` when the engine can take pages at random (`TABLESAMPLE`) rather than the first rows.
    Rows { limit: u64, percent: Option<f64> },
}

impl Sample {
    /// The sample of a table of about `estimate` rows (`None`: not known).
    pub(in crate::app) fn of(kind: ConnectionKind, estimate: Option<u64>, is_table: bool) -> Self {
        let percent = match (kind, estimate) {
            (ConnectionKind::Postgres | ConnectionKind::Mssql | ConnectionKind::Oracle, Some(estimate)) if is_table && estimate > SAMPLE_ROWS => Some((100.0 * SAMPLE_ROWS as f64 * 1.2 / estimate as f64).clamp(0.0001, 100.0)),
            _ => None,
        };
        Self::Rows { limit: SAMPLE_ROWS, percent }
    }
}

/// The table and the part of it the statements read.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::app) struct Source {
    kind: ConnectionKind,
    /// The table's name, quoted and qualified.
    table: String,
    sample: Sample,
    /// The distinct count may be approximate (the engine has one, and the scan is of a big table).
    approximate: bool,
}

/// A column's read: its statement and what the cells of the one row it answers are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum Field {
    Rows,
    NonNull,
    Distinct,
    Min,
    Max,
    Avg,
    LenMin,
    LenMax,
    LenAvg,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct StatsPlan {
    pub(in crate::app) sql: String,
    pub(in crate::app) fields: Vec<Field>,
    /// The distinct count is the engine's approximation.
    pub(in crate::app) approximate: bool,
}

fn dialect(kind: ConnectionKind) -> Result<&'static dyn DdlDialect, String> {
    dialect_for(kind).ok_or_else(|| "This connection has no SQL dialect.".to_owned())
}

fn literal(kind: ConnectionKind, text: &str) -> String {
    sql_string_literal(SqlDialect::for_kind(kind), text)
}

/// A number as a SQL literal every engine reads as a float, in parentheses (a leading minus is never `--`).
fn float_literal(value: f64) -> String {
    format!("({value:e})")
}

/// The qualified, quoted name of a table.
pub(in crate::app) fn quoted_table(kind: ConnectionKind, qualifier: Option<&str>, table: &str) -> Result<String, String> {
    table_sql(dialect(kind)?, &TableId { schema: qualifier.map(str::to_owned), name: table.to_owned() }).map_err(|error| error.to_string())
}

/// The statement that reads at most `limit` rows of a table, to learn whether it is bigger than that: `COUNT` over a capped read.
pub(in crate::app) fn probe(kind: ConnectionKind, table: &str, limit: u64) -> String {
    if kind == ConnectionKind::Mssql {
        format!("SELECT COUNT(*) FROM (SELECT TOP ({limit}) 1 AS tx_one FROM {table}) AS s")
    } else if matches!(kind, ConnectionKind::Oracle | ConnectionKind::Db2 | ConnectionKind::Firebird) {
        format!("SELECT COUNT(*) FROM (SELECT 1 AS tx_one FROM {table} FETCH FIRST {limit} ROWS ONLY) s")
    } else {
        format!("SELECT COUNT(*) FROM (SELECT 1 AS tx_one FROM {table} LIMIT {limit}) AS s")
    }
}

/// What the server's catalog says of the table's rows, without reading it (one cell; `None`: the engine has no such estimate).
pub(in crate::app) fn estimate(kind: ConnectionKind, qualifier: Option<&str>, table: &str, quoted: &str) -> Option<String> {
    let name = || literal(kind, table);
    let namespace = || literal(kind, qualifier.unwrap_or_default());
    match kind {
        ConnectionKind::Postgres => Some(format!("SELECT CAST(reltuples AS bigint) FROM pg_class WHERE oid = to_regclass({})", literal(kind, quoted))),
        ConnectionKind::Mysql | ConnectionKind::Mariadb => Some(format!("SELECT TABLE_ROWS FROM information_schema.TABLES WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {}", namespace(), name())),
        ConnectionKind::Clickhouse => Some(format!("SELECT total_rows FROM system.tables WHERE database = {} AND name = {}", namespace(), name())),
        // The optimizer's estimate (null until statistics are gathered); a table with no schema is the session's own.
        ConnectionKind::Oracle => Some(format!(
            "SELECT num_rows FROM all_tables WHERE owner = {} AND table_name = {}",
            qualifier.filter(|qualifier| !qualifier.is_empty()).map_or_else(|| "SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA')".to_owned(), |_| namespace()),
            name()
        )),
        // The optimizer's estimate (-1 until statistics are gathered); a table with no schema is the session's own.
        ConnectionKind::Db2 => Some(format!(
            "SELECT CARD FROM SYSCAT.TABLES WHERE TABSCHEMA = {} AND TABNAME = {}",
            qualifier.filter(|qualifier| !qualifier.is_empty()).map_or_else(|| "CURRENT SCHEMA".to_owned(), |_| namespace()),
            name()
        )),
        ConnectionKind::Mssql => Some(format!("SELECT SUM(row_count) FROM sys.dm_db_partition_stats WHERE object_id = OBJECT_ID({}) AND index_id IN (0, 1)", sql_national_literal(quoted))),
        _ => None,
    }
}

/// A read that fails when the engine cannot sample the table this way (a view, a foreign table); `None`: nothing to check.
pub(in crate::app) fn sample_check(kind: ConnectionKind, table: &str, sample: &Sample) -> Option<String> {
    let Sample::Rows { percent: Some(percent), .. } = sample else { return None };
    match kind {
        ConnectionKind::Postgres => Some(format!("SELECT 1 FROM {table} TABLESAMPLE SYSTEM ({percent:.4}) REPEATABLE (1) LIMIT 1")),
        ConnectionKind::Mssql => Some(format!("SELECT TOP (1) 1 FROM {table} TABLESAMPLE ({percent:.4} PERCENT) REPEATABLE (1)")),
        ConnectionKind::Oracle => Some(format!("SELECT 1 FROM {table} SAMPLE BLOCK ({percent:.4}) SEED (1) FETCH FIRST 1 ROWS ONLY")),
        _ => None,
    }
}

impl Source {
    pub(in crate::app) fn new(kind: ConnectionKind, table: String, sample: Sample, approximate: bool) -> Self {
        let approximate = approximate && matches!(kind, ConnectionKind::Clickhouse | ConnectionKind::Duckdb);
        Self { kind, table, sample, approximate }
    }

    /// The `FROM` item that has `column` (quoted) in it, as `s`.
    fn from(&self, column: &str) -> String {
        let table = &self.table;
        let Sample::Rows { limit, percent } = self.sample else { return format!("{table}{}", self.alias("s")) };
        match (self.kind, percent) {
            (ConnectionKind::Oracle, Some(percent)) => format!("(SELECT {column} FROM {table} SAMPLE BLOCK ({percent:.4}) SEED (1) FETCH FIRST {limit} ROWS ONLY) s"),
            (ConnectionKind::Oracle | ConnectionKind::Db2, None) => format!("(SELECT {column} FROM {table} FETCH FIRST {limit} ROWS ONLY) s"),
            (ConnectionKind::Firebird, _) => format!("(SELECT {column} FROM {table} FETCH FIRST {limit} ROWS ONLY) AS s"),
            (ConnectionKind::Postgres, Some(percent)) => format!("(SELECT {column} FROM {table} TABLESAMPLE SYSTEM ({percent:.4}) REPEATABLE (1) LIMIT {limit}) AS s"),
            (ConnectionKind::Mssql, Some(percent)) => format!("(SELECT TOP ({limit}) {column} FROM {table} TABLESAMPLE ({percent:.4} PERCENT) REPEATABLE (1)) AS s"),
            (ConnectionKind::Mssql, None) => format!("(SELECT TOP ({limit}) {column} FROM {table}) AS s"),
            (ConnectionKind::Duckdb, _) => format!("(SELECT {column} FROM {table} USING SAMPLE reservoir({limit} ROWS) REPEATABLE (1)) AS s"),
            _ => format!("(SELECT {column} FROM {table} LIMIT {limit}) AS s"),
        }
    }

    /// ` AS name`, and Oracle's ` name`: it refuses `AS` before a table alias.
    fn alias(&self, name: &str) -> String {
        if self.kind == ConnectionKind::Oracle {
            format!(" {name}")
        } else {
            format!(" AS {name}")
        }
    }

    /// The statement as it is sent: ClickHouse is told its own limit too.
    fn finish(&self, sql: String) -> String {
        if self.kind == ConnectionKind::Clickhouse {
            format!("{sql}\nSETTINGS max_execution_time = {STATEMENT_SECS}")
        } else {
            sql
        }
    }

    /// The text of `column` (quoted), for what is not text already.
    fn as_text(&self, column: &str) -> String {
        match self.kind {
            ConnectionKind::Mysql | ConnectionKind::Mariadb => format!("CAST({column} AS CHAR)"),
            ConnectionKind::Mssql => format!("CAST({column} AS NVARCHAR(MAX))"),
            ConnectionKind::Clickhouse => format!("toString({column})"),
            // Trino has no `TEXT`.
            ConnectionKind::Duckdb | ConnectionKind::Trino => format!("CAST({column} AS VARCHAR)"),
            ConnectionKind::Oracle => format!("TO_CHAR({column})"),
            ConnectionKind::Db2 => format!("CAST({column} AS VARCHAR(1000))"),
            // The longest VARCHAR of a UTF8 database.
            ConnectionKind::Firebird => format!("CAST({column} AS VARCHAR(8191))"),
            _ => format!("CAST({column} AS TEXT)"),
        }
    }

    /// The characters of a string.
    fn length(&self, column: &str) -> String {
        match self.kind {
            ConnectionKind::Postgres => format!("char_length({column})"),
            ConnectionKind::Mysql | ConnectionKind::Mariadb => format!("CHAR_LENGTH({column})"),
            ConnectionKind::Mssql => format!("LEN({column})"),
            ConnectionKind::Clickhouse => format!("lengthUTF8({column})"),
            // `LENGTH` counts bytes in a Unicode database.
            ConnectionKind::Db2 => format!("CHARACTER_LENGTH({column}, CODEUNITS32)"),
            ConnectionKind::Firebird => format!("CHAR_LENGTH({column})"),
            _ => format!("LENGTH({column})"),
        }
    }

    /// A number as a float, for an average and for the bars of a histogram.
    fn as_float(&self, column: &str) -> String {
        match self.kind {
            ConnectionKind::Postgres => format!("CAST({column} AS double precision)"),
            ConnectionKind::Mssql => format!("CAST({column} AS float)"),
            ConnectionKind::Clickhouse => format!("toFloat64({column})"),
            ConnectionKind::Duckdb | ConnectionKind::Db2 | ConnectionKind::Trino => format!("CAST({column} AS DOUBLE)"),
            ConnectionKind::Firebird => format!("CAST({column} AS DOUBLE PRECISION)"),
            // MySQL, MariaDB, SQLite: the arithmetic does it.
            _ => format!("({column} * 1.0)"),
        }
    }

    /// A date or timestamp as seconds since 1970-01-01.
    fn epoch(&self, column: &str) -> String {
        match self.kind {
            ConnectionKind::Postgres => format!("EXTRACT(EPOCH FROM {column})"),
            ConnectionKind::Mysql | ConnectionKind::Mariadb => format!("TIMESTAMPDIFF(SECOND, '1970-01-01 00:00:00', {column})"),
            ConnectionKind::Sqlite => format!("CAST(strftime('%s', {column}) AS INTEGER)"),
            ConnectionKind::Mssql => format!("DATEDIFF_BIG(SECOND, '1970-01-01', CAST({column} AS datetime2))"),
            ConnectionKind::Clickhouse => format!("toInt64(toDateTime64({column}, 0, 'UTC'))"),
            // The difference of two dates is days.
            ConnectionKind::Oracle => format!("((CAST({column} AS DATE) - DATE '1970-01-01') * 86400)"),
            // Whole days since 1970-01-01 as seconds, and the seconds of the day.
            ConnectionKind::Db2 => format!("((DAYS(CAST({column} AS TIMESTAMP)) - DAYS('1970-01-01')) * 86400.0e0 + MIDNIGHT_SECONDS(CAST({column} AS TIMESTAMP)))"),
            ConnectionKind::Firebird => format!("DATEDIFF(SECOND, TIMESTAMP '1970-01-01 00:00:00', CAST({column} AS TIMESTAMP))"),
            // `to_unixtime` takes the instant of a timestamp with a time zone; a date or a plain timestamp is read in the session's zone (UTC).
            ConnectionKind::Trino => format!("to_unixtime(CAST({column} AS timestamp(3) with time zone))"),
            _ => format!("CAST(epoch({column}) AS DOUBLE)"),
        }
    }

    /// The number a value of `kind` is bucketed by.
    fn numeric(&self, kind: Kind, column: &str) -> String {
        if kind == Kind::Date {
            self.epoch(column)
        } else {
            self.as_float(column)
        }
    }

    /// The condition that keeps PostgreSQL's infinite dates out of the arithmetic.
    fn finite(&self, kind: Kind, column: &str) -> String {
        if self.kind == ConnectionKind::Postgres && kind == Kind::Date {
            format!("\nWHERE {column} <> 'infinity' AND {column} <> '-infinity'")
        } else {
            String::new()
        }
    }

    fn quote(&self, name: &str) -> Result<String, String> {
        ident(dialect(self.kind)?, "column", name).map_err(|error| error.to_string())
    }

    fn top_rows(&self, count: u64) -> (String, String) {
        if self.kind == ConnectionKind::Mssql {
            (format!("TOP ({count}) "), String::new())
        } else if matches!(self.kind, ConnectionKind::Oracle | ConnectionKind::Db2 | ConnectionKind::Firebird) {
            (String::new(), format!("\nFETCH FIRST {count} ROWS ONLY"))
        } else {
            (String::new(), format!("\nLIMIT {count}"))
        }
    }

    /// The counts, the extremes and the average of a column, in one row.
    pub(in crate::app) fn stats(&self, column: &str, kind: Kind) -> Result<StatsPlan, String> {
        let c = self.quote(column)?;
        let mut items = vec![(Field::Rows, "COUNT(*)".to_owned()), (Field::NonNull, format!("COUNT({c})"))];
        let mut approximate = false;
        if kind != Kind::Opaque {
            let target = if kind == Kind::Other { self.as_text(&c) } else { c.clone() };
            approximate = self.approximate;
            let distinct = match (self.approximate, self.kind) {
                (true, ConnectionKind::Clickhouse) => format!("uniq({target})"),
                (true, _) => format!("approx_count_distinct({target})"),
                _ => format!("COUNT(DISTINCT {target})"),
            };
            items.push((Field::Distinct, distinct));
        }
        if matches!(kind, Kind::Number | Kind::Date | Kind::Text) {
            items.push((Field::Min, format!("MIN({c})")));
            items.push((Field::Max, format!("MAX({c})")));
        }
        match kind {
            Kind::Number => items.push((Field::Avg, format!("AVG({})", self.as_float(&c)))),
            Kind::Date => items.push((Field::Avg, format!("AVG({})", self.epoch(&c)))),
            Kind::Text => {
                let length = self.length(&c);
                let average = if self.kind == ConnectionKind::Mssql { format!("AVG(CAST({length} AS float))") } else { format!("AVG({length})") };
                items.push((Field::LenMin, format!("MIN({length})")));
                items.push((Field::LenMax, format!("MAX({length})")));
                items.push((Field::LenAvg, average));
            }
            _ => {}
        }
        let list = items.iter().map(|(_, expression)| expression.as_str()).collect::<Vec<_>>().join(", ");
        let sql = self.finish(format!("SELECT {list}\nFROM {}", self.from(&c)));
        Ok(StatsPlan { sql, fields: items.into_iter().map(|(field, _)| field).collect(), approximate })
    }

    /// The `TOP` most frequent values of a column and their counts: `(value, count)`. `None`: the kind has no values to list.
    pub(in crate::app) fn top(&self, column: &str, kind: Kind) -> Result<Option<String>, String> {
        if kind == Kind::Opaque {
            return Ok(None);
        }
        let c = self.quote(column)?;
        let value = if matches!(kind, Kind::Boolean | Kind::Other) { self.as_text(&c) } else { c.clone() };
        let (top, limit) = self.top_rows(TOP);
        let sql = format!("SELECT {top}{value} AS tx_value, COUNT(*) AS tx_count\nFROM {}\nWHERE {c} IS NOT NULL\nGROUP BY {value}\nORDER BY tx_count DESC, tx_value{limit}", self.from(&c));
        Ok(Some(self.finish(sql)))
    }

    /// The middle value (the lower one of two) of a number or date column that has `non_null` values.
    pub(in crate::app) fn median(&self, column: &str, kind: Kind, non_null: u64) -> Result<Option<String>, String> {
        if !matches!(kind, Kind::Number | Kind::Date) || non_null == 0 {
            return Ok(None);
        }
        let c = self.quote(column)?;
        let at = (non_null - 1) / 2;
        let from = self.from(&c);
        let sql = if matches!(self.kind, ConnectionKind::Mssql | ConnectionKind::Oracle | ConnectionKind::Db2 | ConnectionKind::Firebird | ConnectionKind::Trino) {
            format!("SELECT {c}\nFROM {from}\nWHERE {c} IS NOT NULL\nORDER BY {c}\nOFFSET {at} ROWS FETCH NEXT 1 ROWS ONLY")
        } else {
            format!("SELECT {c}\nFROM {from}\nWHERE {c} IS NOT NULL\nORDER BY {c}\nLIMIT 1 OFFSET {at}")
        };
        Ok(Some(self.finish(sql)))
    }

    /// The smallest and the largest number (seconds for a date) of a column: where its histogram starts and ends.
    pub(in crate::app) fn bounds(&self, column: &str, kind: Kind) -> Result<String, String> {
        let c = self.quote(column)?;
        let number = self.numeric(kind, &c);
        let sql = format!("SELECT MIN(tx_e), MAX(tx_e)\nFROM (SELECT {number} AS tx_e FROM {}{}){}\nWHERE tx_e IS NOT NULL", self.from(&c), self.finite(kind, &c), self.alias("x"));
        Ok(self.finish(sql))
    }

    /// The rows of each of `buckets` equal ranges of `width` from `low`: `(bucket, count)`, the bucket counted from 0.
    pub(in crate::app) fn buckets(&self, column: &str, kind: Kind, low: f64, width: f64) -> Result<String, String> {
        let c = self.quote(column)?;
        let number = self.numeric(kind, &c);
        let (low, width) = (float_literal(low), float_literal(width));
        let bucket = if self.kind == ConnectionKind::Sqlite { format!("CAST((tx_e - {low}) / {width} AS INTEGER)") } else { format!("floor((tx_e - {low}) / {width})") };
        let sql = format!(
            "SELECT tx_b, COUNT(*) AS tx_count\nFROM (SELECT {bucket} AS tx_b FROM (SELECT {number} AS tx_e FROM {}{}){} WHERE tx_e IS NOT NULL){}\nGROUP BY tx_b\nORDER BY tx_b",
            self.from(&c),
            self.finite(kind, &c),
            self.alias("x"),
            self.alias("y")
        );
        Ok(self.finish(sql))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ConnectionKind as K;

    const KINDS: [ConnectionKind; 7] = [K::Postgres, K::Mysql, K::Mariadb, K::Sqlite, K::Duckdb, K::Mssql, K::Clickhouse];

    fn source(kind: ConnectionKind, sample: Sample, approximate: bool) -> Source {
        let qualifier = match kind {
            K::Postgres => Some("public"),
            K::Mssql => Some("dbo"),
            K::Mysql | K::Mariadb | K::Clickhouse => Some("shop"),
            _ => None,
        };
        Source::new(kind, quoted_table(kind, qualifier, "orders").unwrap(), sample, approximate)
    }

    fn whole(kind: ConnectionKind) -> Source {
        source(kind, Sample::Whole, false)
    }

    #[test]
    fn a_column_is_asked_what_its_declared_type_can_answer() {
        let cases = [
            (K::Postgres, "integer", Kind::Number),
            (K::Postgres, "numeric(10,2)", Kind::Number),
            (K::Postgres, "double precision", Kind::Number),
            (K::Postgres, "timestamp with time zone", Kind::Date),
            (K::Postgres, "date", Kind::Date),
            (K::Postgres, "time without time zone", Kind::Other),
            (K::Postgres, "interval", Kind::Other),
            (K::Postgres, "text", Kind::Text),
            (K::Postgres, "character varying(40)", Kind::Text),
            (K::Postgres, "boolean", Kind::Boolean),
            (K::Postgres, "uuid", Kind::Other),
            (K::Postgres, "jsonb", Kind::Other),
            (K::Postgres, "json", Kind::Other),
            (K::Postgres, "integer[]", Kind::Other),
            (K::Postgres, "bytea", Kind::Opaque),
            (K::Postgres, "money", Kind::Other),
            (K::Mysql, "bigint unsigned", Kind::Number),
            (K::Mysql, "datetime(3)", Kind::Date),
            (K::Mysql, "longtext", Kind::Text),
            (K::Mysql, "longblob", Kind::Opaque),
            (K::Mysql, "enum('a','b')", Kind::Other),
            (K::Sqlite, "INTEGER", Kind::Number),
            (K::Sqlite, "REAL", Kind::Number),
            (K::Sqlite, "TEXT", Kind::Text),
            (K::Sqlite, "DATETIME", Kind::Date),
            (K::Sqlite, "BLOB", Kind::Opaque),
            (K::Mssql, "nvarchar(50)", Kind::Text),
            (K::Mssql, "ntext", Kind::Opaque),
            (K::Mssql, "text", Kind::Opaque),
            (K::Mssql, "xml", Kind::Opaque),
            (K::Mssql, "datetime2", Kind::Date),
            (K::Mssql, "bit", Kind::Other),
            (K::Clickhouse, "Nullable(Int32)", Kind::Number),
            (K::Clickhouse, "LowCardinality(String)", Kind::Text),
            (K::Clickhouse, "DateTime64(3)", Kind::Date),
            (K::Clickhouse, "Date32", Kind::Date),
            (K::Clickhouse, "Decimal(18, 4)", Kind::Number),
            (K::Duckdb, "HUGEINT", Kind::Number),
            (K::Duckdb, "VARCHAR", Kind::Text),
            (K::Duckdb, "TIMESTAMP", Kind::Date),
        ];
        for (kind, data_type, expected) in cases {
            assert_eq!(kind_of(kind, data_type), expected, "{kind:?} {data_type}");
        }
    }

    #[test]
    fn the_statements_of_a_number_column_per_dialect() {
        let stats = |kind| whole(kind).stats("qty", Kind::Number).unwrap();
        assert_eq!(stats(K::Postgres).sql, "SELECT COUNT(*), COUNT(\"qty\"), COUNT(DISTINCT \"qty\"), MIN(\"qty\"), MAX(\"qty\"), AVG(CAST(\"qty\" AS double precision))\nFROM \"public\".\"orders\" AS s");
        assert_eq!(stats(K::Mysql).sql, "SELECT COUNT(*), COUNT(`qty`), COUNT(DISTINCT `qty`), MIN(`qty`), MAX(`qty`), AVG((`qty` * 1.0))\nFROM `shop`.`orders` AS s");
        assert_eq!(stats(K::Sqlite).sql, "SELECT COUNT(*), COUNT(\"qty\"), COUNT(DISTINCT \"qty\"), MIN(\"qty\"), MAX(\"qty\"), AVG((\"qty\" * 1.0))\nFROM \"orders\" AS s");
        assert_eq!(stats(K::Mssql).sql, "SELECT COUNT(*), COUNT([qty]), COUNT(DISTINCT [qty]), MIN([qty]), MAX([qty]), AVG(CAST([qty] AS float))\nFROM [dbo].[orders] AS s");
        assert_eq!(
            stats(K::Clickhouse).sql,
            "SELECT COUNT(*), COUNT(`qty`), COUNT(DISTINCT `qty`), MIN(`qty`), MAX(`qty`), AVG(toFloat64(`qty`))\nFROM `shop`.`orders` AS s\nSETTINGS max_execution_time = 120"
        );
        assert_eq!(stats(K::Duckdb).sql, "SELECT COUNT(*), COUNT(\"qty\"), COUNT(DISTINCT \"qty\"), MIN(\"qty\"), MAX(\"qty\"), AVG(CAST(\"qty\" AS DOUBLE))\nFROM \"orders\" AS s");
        assert_eq!(stats(K::Postgres).fields, [Field::Rows, Field::NonNull, Field::Distinct, Field::Min, Field::Max, Field::Avg]);
    }

    #[test]
    fn oracle_writes_no_as_before_an_alias_fetches_first_rows_and_samples_by_block() {
        let whole = Source::new(K::Oracle, quoted_table(K::Oracle, Some("SHOP"), "ORDERS").unwrap(), Sample::Whole, true);
        assert!(!whole.approximate, "Oracle has no approximate distinct count here");
        assert_eq!(
            whole.stats("QTY", Kind::Number).unwrap().sql,
            "SELECT COUNT(*), COUNT(\"QTY\"), COUNT(DISTINCT \"QTY\"), MIN(\"QTY\"), MAX(\"QTY\"), AVG((\"QTY\" * 1.0))\nFROM \"SHOP\".\"ORDERS\" s"
        );
        assert!(whole.stats("AT", Kind::Date).unwrap().sql.contains("AVG(((CAST(\"AT\" AS DATE) - DATE '1970-01-01') * 86400))"));
        assert!(whole.stats("NAME", Kind::Text).unwrap().sql.contains("MIN(LENGTH(\"NAME\"))"));
        assert_eq!(
            whole.top("STATUS", Kind::Text).unwrap().unwrap(),
            "SELECT \"STATUS\" AS tx_value, COUNT(*) AS tx_count\nFROM \"SHOP\".\"ORDERS\" s\nWHERE \"STATUS\" IS NOT NULL\nGROUP BY \"STATUS\"\nORDER BY tx_count DESC, tx_value\nFETCH FIRST 10 ROWS ONLY"
        );
        assert!(whole.median("QTY", Kind::Number, 5).unwrap().unwrap().ends_with("ORDER BY \"QTY\"\nOFFSET 2 ROWS FETCH NEXT 1 ROWS ONLY"));
        let buckets = whole.buckets("QTY", Kind::Number, 0.0, 10.0).unwrap();
        assert!(buckets.contains("FROM \"SHOP\".\"ORDERS\" s) x WHERE tx_e IS NOT NULL) y\n") && !buckets.contains(" AS x") && !buckets.contains(" AS y"), "{buckets}");
        let sampled = Source::new(K::Oracle, whole.table.clone(), Sample::Rows { limit: 100_000, percent: Some(2.5) }, false);
        assert!(sampled.stats("QTY", Kind::Number).unwrap().sql.ends_with("FROM (SELECT \"QTY\" FROM \"SHOP\".\"ORDERS\" SAMPLE BLOCK (2.5000) SEED (1) FETCH FIRST 100000 ROWS ONLY) s"));
        let first = Source::new(K::Oracle, whole.table.clone(), Sample::Rows { limit: 10, percent: None }, false);
        assert!(first.stats("QTY", Kind::Number).unwrap().sql.ends_with("FROM (SELECT \"QTY\" FROM \"SHOP\".\"ORDERS\" FETCH FIRST 10 ROWS ONLY) s"));
        assert_eq!(probe(K::Oracle, "\"S\".\"T\"", 5), "SELECT COUNT(*) FROM (SELECT 1 AS tx_one FROM \"S\".\"T\" FETCH FIRST 5 ROWS ONLY) s");
        assert!(sample_check(K::Oracle, "\"S\".\"T\"", &Sample::Rows { limit: 1, percent: Some(1.0) }).unwrap().contains("SAMPLE BLOCK (1.0000) SEED (1)"));
        assert!(matches!(Sample::of(K::Oracle, Some(5_000_000), true), Sample::Rows { percent: Some(_), .. }));
        assert_eq!(estimate(K::Oracle, Some("SHOP"), "ORDERS", "").unwrap(), "SELECT num_rows FROM all_tables WHERE owner = 'SHOP' AND table_name = 'ORDERS'");
        for (data_type, expected) in [("NUMBER(10,2)", Kind::Number), ("VARCHAR2(40 CHAR)", Kind::Text), ("DATE", Kind::Date), ("TIMESTAMP(6)", Kind::Date), ("CLOB", Kind::Opaque), ("BLOB", Kind::Opaque), ("RAW(16)", Kind::Opaque)] {
            assert_eq!(kind_of(K::Oracle, data_type), expected, "{data_type}");
        }
    }

    #[test]
    fn db2_fetches_first_rows_counts_characters_and_reads_the_epoch_in_days_and_seconds() {
        let whole = Source::new(K::Db2, quoted_table(K::Db2, Some("SHOP"), "ORDERS").unwrap(), Sample::Whole, true);
        assert!(!whole.approximate, "Db2 has no approximate distinct count here");
        assert_eq!(
            whole.stats("QTY", Kind::Number).unwrap().sql,
            "SELECT COUNT(*), COUNT(\"QTY\"), COUNT(DISTINCT \"QTY\"), MIN(\"QTY\"), MAX(\"QTY\"), AVG(CAST(\"QTY\" AS DOUBLE))\nFROM \"SHOP\".\"ORDERS\" AS s"
        );
        assert!(whole.stats("AT", Kind::Date).unwrap().sql.contains("AVG(((DAYS(CAST(\"AT\" AS TIMESTAMP)) - DAYS('1970-01-01')) * 86400.0e0 + MIDNIGHT_SECONDS(CAST(\"AT\" AS TIMESTAMP))))"));
        assert!(whole.stats("NAME", Kind::Text).unwrap().sql.contains("MIN(CHARACTER_LENGTH(\"NAME\", CODEUNITS32))"));
        assert!(whole.top("FLAG", Kind::Other).unwrap().unwrap().ends_with("ORDER BY tx_count DESC, tx_value\nFETCH FIRST 10 ROWS ONLY"));
        assert!(whole.top("FLAG", Kind::Other).unwrap().unwrap().contains("CAST(\"FLAG\" AS VARCHAR(1000))"));
        assert!(whole.median("QTY", Kind::Number, 5).unwrap().unwrap().ends_with("ORDER BY \"QTY\"\nOFFSET 2 ROWS FETCH NEXT 1 ROWS ONLY"));
        let first = Source::new(K::Db2, whole.table.clone(), Sample::Rows { limit: 10, percent: None }, false);
        assert!(first.stats("QTY", Kind::Number).unwrap().sql.ends_with("FROM (SELECT \"QTY\" FROM \"SHOP\".\"ORDERS\" FETCH FIRST 10 ROWS ONLY) s"));
        assert_eq!(probe(K::Db2, "\"S\".\"T\"", 5), "SELECT COUNT(*) FROM (SELECT 1 AS tx_one FROM \"S\".\"T\" FETCH FIRST 5 ROWS ONLY) s");
        assert!(matches!(Sample::of(K::Db2, Some(5_000_000), true), Sample::Rows { percent: None, .. }));
        assert_eq!(estimate(K::Db2, Some("SHOP"), "ORDERS", "").unwrap(), "SELECT CARD FROM SYSCAT.TABLES WHERE TABSCHEMA = 'SHOP' AND TABNAME = 'ORDERS'");
        assert_eq!(estimate(K::Db2, None, "ORDERS", "").unwrap(), "SELECT CARD FROM SYSCAT.TABLES WHERE TABSCHEMA = CURRENT SCHEMA AND TABNAME = 'ORDERS'");
        for (data_type, expected) in [("DECIMAL(10,2)", Kind::Number), ("VARCHAR(40)", Kind::Text), ("DATE", Kind::Date), ("TIMESTAMP(6)", Kind::Date), ("CLOB(1M)", Kind::Opaque), ("BLOB(1M)", Kind::Opaque), ("XML", Kind::Opaque)] {
            assert_eq!(kind_of(K::Db2, data_type), expected, "{data_type}");
        }
    }

    #[test]
    fn firebird_fetches_first_rows_counts_characters_casts_to_varchar_and_leaves_blobs_alone() {
        let whole = Source::new(K::Firebird, quoted_table(K::Firebird, None, "ORDERS").unwrap(), Sample::Whole, true);
        assert!(!whole.approximate, "Firebird has no approximate distinct count");
        assert_eq!(
            whole.stats("QTY", Kind::Number).unwrap().sql,
            "SELECT COUNT(*), COUNT(\"QTY\"), COUNT(DISTINCT \"QTY\"), MIN(\"QTY\"), MAX(\"QTY\"), AVG(CAST(\"QTY\" AS DOUBLE PRECISION))\nFROM \"ORDERS\" AS s"
        );
        assert!(whole.stats("AT", Kind::Date).unwrap().sql.contains("AVG(DATEDIFF(SECOND, TIMESTAMP '1970-01-01 00:00:00', CAST(\"AT\" AS TIMESTAMP)))"));
        assert!(whole.stats("NAME", Kind::Text).unwrap().sql.contains("MIN(CHAR_LENGTH(\"NAME\"))"));
        assert!(whole.top("FLAG", Kind::Other).unwrap().unwrap().ends_with("ORDER BY tx_count DESC, tx_value\nFETCH FIRST 10 ROWS ONLY"));
        assert!(whole.top("FLAG", Kind::Other).unwrap().unwrap().contains("CAST(\"FLAG\" AS VARCHAR(8191))"));
        assert!(whole.median("QTY", Kind::Number, 5).unwrap().unwrap().ends_with("ORDER BY \"QTY\"\nOFFSET 2 ROWS FETCH NEXT 1 ROWS ONLY"));
        let first = Source::new(K::Firebird, whole.table.clone(), Sample::Rows { limit: 10, percent: None }, false);
        assert!(first.stats("QTY", Kind::Number).unwrap().sql.ends_with("FROM (SELECT \"QTY\" FROM \"ORDERS\" FETCH FIRST 10 ROWS ONLY) AS s"));
        assert_eq!(probe(K::Firebird, "\"T\"", 5), "SELECT COUNT(*) FROM (SELECT 1 AS tx_one FROM \"T\" FETCH FIRST 5 ROWS ONLY) s");
        assert!(matches!(Sample::of(K::Firebird, Some(5_000_000), true), Sample::Rows { percent: None, .. }));
        assert_eq!(estimate(K::Firebird, None, "ORDERS", ""), None, "the catalog keeps no row count");
        for (data_type, expected) in [
            ("NUMERIC(10,2)", Kind::Number),
            ("INT128", Kind::Number),
            ("VARCHAR(40)", Kind::Text),
            ("DATE", Kind::Date),
            ("TIMESTAMP", Kind::Date),
            ("BLOB SUB_TYPE TEXT", Kind::Opaque),
            ("BLOB SUB_TYPE BINARY", Kind::Opaque),
            ("VARBINARY(16)", Kind::Opaque),
        ] {
            assert_eq!(kind_of(K::Firebird, data_type), expected, "{data_type}");
        }
    }

    #[test]
    fn a_text_column_gets_its_lengths_a_date_its_epoch_and_the_rest_fewer_questions() {
        let text = whole(K::Mssql).stats("name", Kind::Text).unwrap();
        assert_eq!(text.sql, "SELECT COUNT(*), COUNT([name]), COUNT(DISTINCT [name]), MIN([name]), MAX([name]), MIN(LEN([name])), MAX(LEN([name])), AVG(CAST(LEN([name]) AS float))\nFROM [dbo].[orders] AS s");
        assert_eq!(text.fields.len(), 8);
        let lengths = |kind| whole(kind).stats("name", Kind::Text).unwrap().sql;
        assert!(lengths(K::Postgres).contains("MIN(char_length(\"name\"))"));
        assert!(lengths(K::Mysql).contains("MAX(CHAR_LENGTH(`name`))"));
        assert!(lengths(K::Clickhouse).contains("AVG(lengthUTF8(`name`))"));
        assert!(lengths(K::Sqlite).contains("AVG(LENGTH(\"name\"))"));
        let epoch = |kind| whole(kind).stats("at", Kind::Date).unwrap().sql;
        assert!(epoch(K::Postgres).contains("AVG(EXTRACT(EPOCH FROM \"at\"))"));
        assert!(epoch(K::Mysql).contains("AVG(TIMESTAMPDIFF(SECOND, '1970-01-01 00:00:00', `at`))"));
        assert!(epoch(K::Sqlite).contains("AVG(CAST(strftime('%s', \"at\") AS INTEGER))"));
        assert!(epoch(K::Mssql).contains("AVG(DATEDIFF_BIG(SECOND, '1970-01-01', CAST([at] AS datetime2)))"));
        assert!(epoch(K::Clickhouse).contains("AVG(toInt64(toDateTime64(`at`, 0, 'UTC')))"));
        assert!(epoch(K::Duckdb).contains("AVG(CAST(epoch(\"at\") AS DOUBLE))"));
        // A boolean or uuid has no extremes; its distinct count reads the text; bytes only have the counts.
        let uuid = whole(K::Mysql).stats("id", Kind::Other).unwrap();
        assert_eq!(uuid.sql, "SELECT COUNT(*), COUNT(`id`), COUNT(DISTINCT CAST(`id` AS CHAR))\nFROM `shop`.`orders` AS s");
        assert_eq!(whole(K::Postgres).stats("flag", Kind::Boolean).unwrap().fields, [Field::Rows, Field::NonNull, Field::Distinct]);
        let bytes = whole(K::Postgres).stats("blob", Kind::Opaque).unwrap();
        assert_eq!(bytes.sql, "SELECT COUNT(*), COUNT(\"blob\")\nFROM \"public\".\"orders\" AS s");
        assert_eq!(whole(K::Postgres).top("blob", Kind::Opaque).unwrap(), None);
        assert_eq!(whole(K::Postgres).median("blob", Kind::Opaque, 5).unwrap(), None);
    }

    #[test]
    fn a_sample_is_what_the_engine_can_take() {
        let pages = Sample::Rows { limit: 100_000, percent: Some(1.25) };
        let first = Sample::Rows { limit: 100_000, percent: None };
        let from = |kind, sample| source(kind, sample, false).stats("qty", Kind::Opaque).unwrap().sql;
        assert_eq!(from(K::Postgres, pages), "SELECT COUNT(*), COUNT(\"qty\")\nFROM (SELECT \"qty\" FROM \"public\".\"orders\" TABLESAMPLE SYSTEM (1.2500) REPEATABLE (1) LIMIT 100000) AS s");
        assert_eq!(from(K::Postgres, first), "SELECT COUNT(*), COUNT(\"qty\")\nFROM (SELECT \"qty\" FROM \"public\".\"orders\" LIMIT 100000) AS s");
        assert_eq!(from(K::Mssql, pages), "SELECT COUNT(*), COUNT([qty])\nFROM (SELECT TOP (100000) [qty] FROM [dbo].[orders] TABLESAMPLE (1.2500 PERCENT) REPEATABLE (1)) AS s");
        assert_eq!(from(K::Mssql, first), "SELECT COUNT(*), COUNT([qty])\nFROM (SELECT TOP (100000) [qty] FROM [dbo].[orders]) AS s");
        assert_eq!(from(K::Duckdb, first), "SELECT COUNT(*), COUNT(\"qty\")\nFROM (SELECT \"qty\" FROM \"orders\" USING SAMPLE reservoir(100000 ROWS) REPEATABLE (1)) AS s");
        assert_eq!(from(K::Mysql, pages), "SELECT COUNT(*), COUNT(`qty`)\nFROM (SELECT `qty` FROM `shop`.`orders` LIMIT 100000) AS s");
        assert_eq!(from(K::Sqlite, first), "SELECT COUNT(*), COUNT(\"qty\")\nFROM (SELECT \"qty\" FROM \"orders\" LIMIT 100000) AS s");
        assert!(from(K::Clickhouse, first).ends_with("LIMIT 100000) AS s\nSETTINGS max_execution_time = 120"));
    }

    #[test]
    fn the_sample_takes_pages_where_the_size_is_known_and_the_object_is_a_table() {
        let percent = |kind, estimate, table| match Sample::of(kind, estimate, table) {
            Sample::Rows { limit, percent } => (limit, percent),
            Sample::Whole => unreachable!(),
        };
        assert_eq!(percent(K::Postgres, Some(12_000_000), true), (100_000, Some(1.0)));
        assert_eq!(percent(K::Postgres, Some(12_000_000), false), (100_000, None), "a view cannot be sampled by page");
        assert_eq!(percent(K::Postgres, None, true), (100_000, None));
        assert_eq!(percent(K::Mysql, Some(12_000_000), true), (100_000, None));
        let tiny = percent(K::Mssql, Some(u64::MAX / 2), true).1.unwrap();
        assert!((tiny - 0.0001).abs() < 1e-9, "never below the engine's smallest: {tiny}");
        assert!(sample_check(K::Postgres, "\"t\"", &Sample::of(K::Postgres, Some(5_000_000), true)).unwrap().starts_with("SELECT 1 FROM \"t\" TABLESAMPLE SYSTEM ("));
        assert_eq!(sample_check(K::Postgres, "\"t\"", &Sample::of(K::Postgres, None, true)), None);
        assert_eq!(sample_check(K::Mysql, "`t`", &Sample::Rows { limit: 1, percent: Some(1.0) }), None);
    }

    #[test]
    fn the_distinct_count_is_approximate_only_where_the_engine_has_one_and_the_scan_is_big() {
        let distinct = |kind, approximate| source(kind, Sample::Whole, approximate).stats("qty", Kind::Number).unwrap();
        assert!(distinct(K::Clickhouse, true).sql.contains("uniq(`qty`)") && distinct(K::Clickhouse, true).approximate);
        assert!(distinct(K::Duckdb, true).sql.contains("approx_count_distinct(\"qty\")"));
        for kind in [K::Postgres, K::Mysql, K::Mariadb, K::Sqlite, K::Mssql] {
            let plan = distinct(kind, true);
            assert!(plan.sql.contains("COUNT(DISTINCT ") && !plan.approximate, "{kind:?} stays exact");
        }
        assert!(!distinct(K::Clickhouse, false).approximate);
    }

    #[test]
    fn the_most_frequent_values_and_the_median_per_dialect() {
        assert_eq!(
            whole(K::Postgres).top("status", Kind::Text).unwrap().unwrap(),
            "SELECT \"status\" AS tx_value, COUNT(*) AS tx_count\nFROM \"public\".\"orders\" AS s\nWHERE \"status\" IS NOT NULL\nGROUP BY \"status\"\nORDER BY tx_count DESC, tx_value\nLIMIT 10"
        );
        assert_eq!(
            whole(K::Mssql).top("status", Kind::Text).unwrap().unwrap(),
            "SELECT TOP (10) [status] AS tx_value, COUNT(*) AS tx_count\nFROM [dbo].[orders] AS s\nWHERE [status] IS NOT NULL\nGROUP BY [status]\nORDER BY tx_count DESC, tx_value"
        );
        assert!(whole(K::Mysql).top("flag", Kind::Boolean).unwrap().unwrap().contains("CAST(`flag` AS CHAR) AS tx_value"));
        assert!(whole(K::Mysql).top("flag", Kind::Boolean).unwrap().unwrap().contains("GROUP BY CAST(`flag` AS CHAR)"));
        assert!(whole(K::Clickhouse).top("id", Kind::Other).unwrap().unwrap().contains("toString(`id`) AS tx_value"));
        assert!(whole(K::Duckdb).top("id", Kind::Other).unwrap().unwrap().contains("CAST(\"id\" AS VARCHAR) AS tx_value"));
        // The lower median of 10 values is the 5th: offset 4.
        assert_eq!(whole(K::Postgres).median("qty", Kind::Number, 10).unwrap().unwrap(), "SELECT \"qty\"\nFROM \"public\".\"orders\" AS s\nWHERE \"qty\" IS NOT NULL\nORDER BY \"qty\"\nLIMIT 1 OFFSET 4");
        assert_eq!(whole(K::Mssql).median("qty", Kind::Number, 11).unwrap().unwrap(), "SELECT [qty]\nFROM [dbo].[orders] AS s\nWHERE [qty] IS NOT NULL\nORDER BY [qty]\nOFFSET 5 ROWS FETCH NEXT 1 ROWS ONLY");
        assert_eq!(whole(K::Postgres).median("qty", Kind::Number, 0).unwrap(), None);
        assert_eq!(whole(K::Postgres).median("name", Kind::Text, 9).unwrap(), None, "a text has no median");
    }

    #[test]
    fn the_histogram_asks_for_the_bounds_then_the_rows_of_each_bucket() {
        let bounds = whole(K::Postgres).bounds("qty", Kind::Number).unwrap();
        assert_eq!(bounds, "SELECT MIN(tx_e), MAX(tx_e)\nFROM (SELECT CAST(\"qty\" AS double precision) AS tx_e FROM \"public\".\"orders\" AS s) AS x\nWHERE tx_e IS NOT NULL");
        let dates = whole(K::Postgres).bounds("at", Kind::Date).unwrap();
        assert!(dates.contains("EXTRACT(EPOCH FROM \"at\") AS tx_e") && dates.contains("WHERE \"at\" <> 'infinity' AND \"at\" <> '-infinity'"), "{dates}");
        let buckets = whole(K::Mysql).buckets("qty", Kind::Number, -2.5, 0.25).unwrap();
        assert_eq!(
            buckets,
            "SELECT tx_b, COUNT(*) AS tx_count\nFROM (SELECT floor((tx_e - (-2.5e0)) / (2.5e-1)) AS tx_b FROM (SELECT (`qty` * 1.0) AS tx_e FROM `shop`.`orders` AS s) AS x WHERE tx_e IS NOT NULL) AS y\nGROUP BY tx_b\nORDER BY tx_b"
        );
        assert!(whole(K::Sqlite).buckets("qty", Kind::Number, 0.0, 5.0).unwrap().contains("CAST((tx_e - (0e0)) / (5e0) AS INTEGER) AS tx_b"));
        assert!(whole(K::Mssql).buckets("at", Kind::Date, 1.0e9, 86400.0).unwrap().contains("DATEDIFF_BIG(SECOND, '1970-01-01', CAST([at] AS datetime2)) AS tx_e"));
        assert!(whole(K::Clickhouse).buckets("qty", Kind::Number, 0.0, 1.0).unwrap().ends_with("SETTINGS max_execution_time = 120"));
        // The sample the profile was drawn on is the one the histogram reads.
        let sampled = source(K::Postgres, Sample::Rows { limit: 100_000, percent: Some(2.0) }, false);
        assert!(sampled.buckets("qty", Kind::Number, 0.0, 1.0).unwrap().contains("TABLESAMPLE SYSTEM (2.0000) REPEATABLE (1) LIMIT 100000"));
    }

    #[test]
    fn the_probe_the_estimate_and_the_rest_never_write() {
        assert_eq!(probe(K::Postgres, "\"t\"", 1_000_001), "SELECT COUNT(*) FROM (SELECT 1 AS tx_one FROM \"t\" LIMIT 1000001) AS s");
        assert_eq!(probe(K::Mssql, "[t]", 1_000_001), "SELECT COUNT(*) FROM (SELECT TOP (1000001) 1 AS tx_one FROM [t]) AS s");
        assert_eq!(estimate(K::Postgres, Some("public"), "orders", "\"public\".\"orders\"").unwrap(), "SELECT CAST(reltuples AS bigint) FROM pg_class WHERE oid = to_regclass('\"public\".\"orders\"')");
        assert!(estimate(K::Mysql, Some("shop"), "orders", "`shop`.`orders`").unwrap().contains("TABLE_SCHEMA = 'shop' AND TABLE_NAME = 'orders'"));
        assert!(estimate(K::Clickhouse, Some("shop"), "o'rders", "`shop`.`o'rders`").unwrap().contains("name = 'o''rders'"));
        assert!(estimate(K::Mssql, Some("dbo"), "orders", "[dbo].[orders]").unwrap().contains("OBJECT_ID(N'[dbo].[orders]')"));
        assert!(estimate(K::Mssql, Some("dbo"), "Đặng", "[dbo].[Đặng]").unwrap().contains("OBJECT_ID(N'[dbo].[Đặng]')"));
        assert_eq!(estimate(K::Sqlite, None, "orders", "\"orders\""), None);
        // Every statement of every dialect is one SELECT, with nothing but reads in it.
        let sample = Sample::Rows { limit: 100_000, percent: Some(1.0) };
        for kind in KINDS {
            for source in [whole(kind), source(kind, sample, true)] {
                let mut statements = vec![probe(kind, "t", 5)];
                for data in [Kind::Number, Kind::Date, Kind::Text, Kind::Boolean, Kind::Other, Kind::Opaque] {
                    statements.push(source.stats("c", data).unwrap().sql);
                    statements.extend(source.top("c", data).unwrap());
                    statements.extend(source.median("c", data, 7).unwrap());
                    if matches!(data, Kind::Number | Kind::Date) {
                        statements.push(source.bounds("c", data).unwrap());
                        statements.push(source.buckets("c", data, 0.0, 1.0).unwrap());
                    }
                }
                for sql in statements {
                    assert!(sql.starts_with("SELECT "), "{kind:?}: {sql}");
                    let upper = sql.to_uppercase();
                    for word in ["INSERT ", "UPDATE ", "DELETE ", "DROP ", "ALTER ", "TRUNCATE ", "CREATE ", ";"] {
                        assert!(!upper.contains(word), "{kind:?} writes with {word}: {sql}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_name_with_a_quote_in_it_is_quoted_not_spliced() {
        let table = quoted_table(K::Postgres, Some("my\"schema"), "o\"rders").unwrap();
        assert_eq!(table, "\"my\"\"schema\".\"o\"\"rders\"");
        let source = Source::new(K::Postgres, table, Sample::Whole, false);
        assert!(source.stats("we\"ird", Kind::Number).unwrap().sql.contains("COUNT(\"we\"\"ird\")"));
    }
}
