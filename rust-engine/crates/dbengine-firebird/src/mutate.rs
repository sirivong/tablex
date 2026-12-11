//! Mutations, using the shared SQL driver contract (`engine_driver_api::sql`): row changes by key
//! inside a transaction.
//!
//! | kind     | database | object | identity | payload |
//! |----------|----------|--------|----------|---------|
//! | `insert` | -        | table  | none (no schemas before Firebird 6) | one `SqlRowChange` with `op: "insert"` |
//! | `update` | -        | table  | none     | one `SqlRowChange`, `op: "update"`: `key` + changed `values` |
//! | `delete` | -        | table  | none     | one `SqlRowChange`, `op: "delete"`: `key` |
//! | `batch`  | -        | table  | none     | `SqlBatch`: ordered changes, one transaction |
//!
//! There is no `create_database`: Firebird creates a database with a statement run on a connection to
//! no database, which a connection to one does not make.
//!
//! A mutation is its own transaction, committed at the end; `batch` is all-or-nothing. When the user
//! opened a transaction (`SET TRANSACTION`, `SAVEPOINT`) the mutation joins it through a savepoint
//! and rolls back to that savepoint on failure, never committing or rolling back the user's work. If a
//! rollback itself fails the connection is closed: the session may hold half a change.
//!
//! Each change reports its row count; zero rows is `mutation.no_rows_affected`, more than one
//! `mutation.identity_not_unique`, and both roll everything back. A `null` key value matches SQL NULL
//! (`IS NULL`).
//!
//! **Rows without a key.** The key is the columns the caller names (the primary key, a unique key the
//! app picked, or all the columns of a table that has neither): the table is edited by those columns
//! and a change that matches several rows is refused with `identity_not_unique`, as in the other
//! drivers. A caller that has the row's `RDB$DB_KEY` (a column it selected: `SELECT RDB$DB_KEY, t.* FROM
//! t`) may name it as the key (`"RDB$DB_KEY": "0x0100000002000000"`): it points at one row of a table
//! whatever the data. The driver never adds it by itself: a `RDB$DB_KEY` is the row's place in the
//! database, which the server may give to another row after the transaction that read it has ended, so it
//! is only as good as the transaction it was read in.
//!
//! A batch that asks for `report_inserted_keys` gets, per insert, the primary key columns the insert
//! left to the server (identity, defaults, triggers), read with `INSERT .. RETURNING` as the text the
//! column prints.
//!
//! Column and table names are found as the catalog prints them, else as a user types them
//! (`catalog::resolve`: `qty` for `QTY`). Values are JSON scalars written as typed literals (see
//! [`exec_params`]): booleans are `TRUE`/`FALSE` for a `BOOLEAN` column and 1 and 0 otherwise, numbers
//! their decimal text, strings strings, arrays and objects JSON text. The columns' types are read first
//! because binary columns (`BLOB SUB_TYPE BINARY`, `CHAR`/`VARCHAR ... CHARACTER SET OCTETS`) take `0x` +
//! hex digits (anything else is `mutation.invalid_value`), temporal columns are written through `CAST`
//! from `YYYY-MM-DD hh:mm:ss[.ffff]` (a `T` between date and time is read as a space), and an `ARRAY`
//! cannot be written through text (`mutation.value_not_editable`). A statement is text and a literal
//! counts in it: a value of tens of kilobytes (a big text or a blob) is refused by the server's limits
//! on a statement and a string literal, with the server's message.

use crate::catalog::{self, ColumnInfo, RelationKind};
use crate::conn::{Area, FbConnection, Failure};
use crate::sql::push_ident;
use engine_driver_kit::api::sql::{codes, SqlBatch, SqlRowChange, SqlRowOp};
use engine_driver_kit::api::MutationRequest;
use engine_driver_kit::{BackendError, MutationOutcome, OperationGuard};
use rsfbclient::{Execute, FbError, Row, SimpleConnection};
use serde_json::{Map, Value as Json};
use std::fmt::Write;

/// The name of the pseudo column that is a row's place in the database.
const DB_KEY: &str = "RDB$DB_KEY";

fn bad_request(message: impl Into<String>) -> BackendError {
    BackendError::with_code(codes::MUTATION_BAD_REQUEST, message)
}

fn invalid_value(column: &str, message: impl std::fmt::Display) -> BackendError {
    BackendError::with_code(codes::MUTATION_INVALID_VALUE, format!("column `{column}`: {message}"))
}

/// One parameter of a statement: the value and how it is typed. The statement text marks its place
/// with `?`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Param {
    Bool(bool),
    Int(i64),
    /// A number as a literal (digits, sign, point, exponent: checked).
    Number(String),
    Text(String),
    Bytes(Vec<u8>),
    /// A string written as `CAST('text' AS <type>)`.
    Cast(String, String),
}

impl Param {
    /// The SQL literal of the parameter.
    fn literal(&self) -> String {
        match self {
            Self::Bool(value) => if *value { "TRUE" } else { "FALSE" }.to_owned(),
            Self::Int(value) => value.to_string(),
            Self::Number(text) => text.clone(),
            Self::Text(text) => crate::conn::lit(text),
            Self::Bytes(bytes) if bytes.is_empty() => "CAST('' AS VARCHAR(1) CHARACTER SET OCTETS)".to_owned(),
            Self::Bytes(bytes) => {
                let mut out = String::with_capacity(bytes.len() * 2 + 3);
                out.push_str("x'");
                for byte in bytes {
                    let _ = write!(out, "{byte:02X}");
                }
                out.push('\'');
                out
            }
            Self::Cast(text, data_type) => format!("CAST({} AS {data_type})", crate::conn::lit(text)),
        }
    }
}

/// Runs `sql` with the `?` markers filled by `params` and returns the rows it affected and, when it
/// asks for them (`INSERT .. RETURNING`), its row as text.
///
/// This is the one place that sends a parameterized statement: the parameters are written into the
/// text as escaped, typed literals (`Param::literal`: quotes doubled, hex for binary, `CAST` for typed
/// text). The statement text has to fit the server's limit.
pub(crate) fn exec_params(
    conn: &mut SimpleConnection,
    sql: &str,
    params: &[Param],
    returning: bool,
) -> Result<(u64, Vec<String>), FbError> {
    let text = splice(sql, params);
    if returning {
        let row: Row = conn.execute_returnable(&text, ())?;
        let cells = row
            .cols
            .iter()
            .map(|column| crate::conn::cell_text(&column.value).unwrap_or_default())
            .collect();
        return Ok((1, cells));
    }
    Ok((conn.execute(&text, ())? as u64, Vec::new()))
}

/// `sql` with each `?` outside a quoted name replaced by the literal of the next parameter.
fn splice(sql: &str, params: &[Param]) -> String {
    let mut out = String::with_capacity(sql.len() + params.len() * 8);
    let mut params = params.iter();
    let mut quoted = false;
    for ch in sql.chars() {
        match ch {
            '"' => {
                quoted = !quoted;
                out.push(ch);
            }
            '?' if !quoted => match params.next() {
                Some(param) => out.push_str(&param.literal()),
                None => out.push(ch),
            },
            _ => out.push(ch),
        }
    }
    out
}

fn parse_hex(text: &str) -> Option<Vec<u8>> {
    let digits = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X"))?;
    if digits.len() % 2 != 0 || !digits.is_ascii() {
        return None;
    }
    digits
        .as_bytes()
        .chunks(2)
        .map(|pair| {
            let high = (pair[0] as char).to_digit(16)?;
            let low = (pair[1] as char).to_digit(16)?;
            Some((high * 16 + low) as u8)
        })
        .collect()
}

/// How a column takes its values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Other,
    Number,
    Bool,
    Binary,
    Date,
    Time,
    Timestamp,
}

fn kind_of(column: Option<&ColumnInfo>) -> Kind {
    let Some(column) = column else { return Kind::Other };
    match column.base_type.as_str() {
        "SMALLINT" | "INTEGER" | "BIGINT" | "INT128" | "NUMERIC" | "DECIMAL" | "FLOAT" | "DOUBLE PRECISION" | "DECFLOAT" => Kind::Number,
        "BOOLEAN" => Kind::Bool,
        "BINARY" | "VARBINARY" | "BLOB BINARY" | "BLOB" => Kind::Binary,
        "DATE" => Kind::Date,
        "TIME" | "TIME WITH TIME ZONE" => Kind::Time,
        "TIMESTAMP" | "TIMESTAMP WITH TIME ZONE" => Kind::Timestamp,
        _ => Kind::Other,
    }
}

/// The text of a temporal value in the one form Firebird reads: a `T` between date and time is a
/// space, a trailing `Z` is dropped, a `DATE` keeps its date.
fn temporal_text(kind: Kind, text: &str) -> String {
    let mut text = text.trim().trim_end_matches('Z').trim_end().to_owned();
    if text.len() > 10 && text.is_char_boundary(10) && text.as_bytes()[10] == b'T' {
        text.replace_range(10..11, " ");
    }
    match kind {
        Kind::Date if text.len() > 10 && text.is_char_boundary(10) => text.truncate(10),
        Kind::Timestamp if text.len() == 10 => text.push_str(" 00:00:00"),
        _ => {}
    }
    if matches!(kind, Kind::Time | Kind::Timestamp) {
        keep_four_fraction_digits(&mut text);
    }
    text
}

/// Firebird counts time in 1/10000 of a second and refuses a fraction of more digits (a microsecond value is read 6 digits long):
/// the digits after the fourth are dropped.
fn keep_four_fraction_digits(text: &mut String) {
    let Some(point) = text.find(':').and_then(|colon| text[colon..].find('.').map(|at| colon + at)) else { return };
    let digits = text[point + 1..].bytes().take_while(u8::is_ascii_digit).count();
    if digits > 4 {
        text.replace_range(point + 5..point + 1 + digits, "");
    }
}

/// `text` is a number written the way SQL reads it.
fn is_number(text: &str) -> bool {
    let body = text.strip_prefix(['+', '-']).unwrap_or(text);
    let mut digits = 0;
    let mut chars = body.chars().peekable();
    let mut seen_point = false;
    while let Some(ch) = chars.peek() {
        match ch {
            '0'..='9' => digits += 1,
            '.' if !seen_point => seen_point = true,
            _ => break,
        }
        chars.next();
    }
    if digits == 0 {
        return false;
    }
    match chars.next() {
        None => true,
        Some('e' | 'E') => {
            let exponent: String = chars.collect();
            let exponent = exponent.strip_prefix(['+', '-']).unwrap_or(&exponent);
            !exponent.is_empty() && exponent.chars().all(|ch| ch.is_ascii_digit())
        }
        Some(_) => false,
    }
}

/// The parameter for `value` written to `column` (`None` when the table's columns are unknown).
fn to_param(value: &Json, name: &str, column: Option<&ColumnInfo>) -> Result<Param, BackendError> {
    if column.is_some_and(|column| column.array) {
        return Err(BackendError::with_code(
            codes::MUTATION_VALUE_NOT_EDITABLE,
            format!("column `{name}` ({}) cannot be written through text", column.map_or("", |c| c.data_type.as_str())),
        ));
    }
    // A `CHARACTER SET NONE` column holds bytes in no charset: they are shown as far as they are text
    // (anything else as U+FFFD), so a value that holds U+FFFD is a value whose original bytes were not
    // shown, and writing it would replace them with the three bytes of U+FFFD.
    if let (Json::String(text), Some(column)) = (value, column) {
        if text.contains('\u{FFFD}') && column.ddl_type.to_ascii_uppercase().ends_with("CHARACTER SET NONE") {
            return Err(invalid_value(
                name,
                "the value holds U+FFFD, which stands for bytes of the stored text that are not shown (the column is CHARACTER SET NONE); \
                 writing it would replace those bytes. Change the column with a statement that does not go through the shown text",
            ));
        }
    }
    // Written through `CAST` to what the column is, a domain by its name.
    let data_type = column.map_or(String::new(), |column| column.data_type.clone());
    match (kind_of(column), value) {
        (Kind::Binary, Json::String(text)) => {
            return parse_hex(text)
                .map(Param::Bytes)
                .ok_or_else(|| invalid_value(name, "a binary column takes `0x` followed by an even number of hex digits"))
        }
        (Kind::Binary, _) => return Err(invalid_value(name, "a binary column takes `0x` followed by hex digits")),
        (kind @ (Kind::Date | Kind::Time | Kind::Timestamp), Json::String(text)) => {
            return Ok(Param::Cast(temporal_text(kind, text), data_type))
        }
        (Kind::Bool, Json::Bool(flag)) => return Ok(Param::Bool(*flag)),
        (Kind::Bool, Json::String(text)) => return Ok(Param::Cast(text.trim().to_owned(), data_type)),
        (Kind::Number, Json::String(text)) => {
            let text = text.trim();
            if !is_number(text) {
                return Err(invalid_value(name, format!("`{text}` is not a number")));
            }
            return Ok(number(text, &data_type));
        }
        (Kind::Number, Json::Number(n)) => return Ok(number(&n.to_string(), &data_type)),
        _ => {}
    }
    Ok(match value {
        Json::Bool(flag) => Param::Int(i64::from(*flag)),
        Json::Number(number) => match number.as_i64() {
            Some(int) => Param::Int(int),
            None => Param::Number(number.to_string()),
        },
        Json::String(text) => Param::Text(text.clone()),
        other => Param::Text(other.to_string()),
    })
}

/// A computed column takes no value. Firebird 3 refuses a write to one with `attempted update of read-only column @1`, which names
/// no column: say which, before anything is sent.
fn writable(column: Option<&ColumnInfo>) -> Result<(), BackendError> {
    match column {
        Some(column) if column.generated => Err(BackendError::with_code(
            codes::MUTATION_VALUE_NOT_EDITABLE,
            format!("column `{}` is computed (COMPUTED BY) and cannot be written", column.name),
        )),
        _ => Ok(()),
    }
}

/// A number literal; one with an exponent is an approximate literal to SQL, so it goes through
/// `CAST` to keep the column's exactness (`NUMERIC`, `DECFLOAT`).
fn number(text: &str, data_type: &str) -> Param {
    if text.contains(['e', 'E']) && !data_type.is_empty() {
        Param::Cast(text.to_owned(), data_type.to_owned())
    } else {
        Param::Number(text.to_owned())
    }
}

/// One statement of a mutation: its text, parameters and what it must touch.
#[derive(Debug, PartialEq)]
pub(crate) struct Statement {
    pub sql: String,
    pub params: Vec<Param>,
    pub op: SqlRowOp,
    /// The primary key columns the insert leaves to the server, read back with `RETURNING`.
    pub returning: Vec<String>,
}

/// The table's column called `name`: exactly, else the one called so in upper case, else the only
/// one that differs in case alone (`qty` for `QTY`). `None` when the table's columns are unknown
/// (empty); an error when it has no such column, or when several differ from `name` in case alone
/// (`"Qty"` and `"qTy"` are two columns: which one is meant is not for the driver to guess).
fn find<'a>(columns: &'a [ColumnInfo], name: &str) -> Result<Option<&'a ColumnInfo>, BackendError> {
    if columns.is_empty() {
        return Ok(None);
    }
    if let Some(column) = columns
        .iter()
        .find(|column| column.name == name)
        .or_else(|| columns.iter().find(|column| column.name == name.to_uppercase()))
    {
        return Ok(Some(column));
    }
    let mut alike = columns.iter().filter(|column| column.name.eq_ignore_ascii_case(name));
    match (alike.next(), alike.next()) {
        (Some(column), None) => Ok(Some(column)),
        (None, _) => Err(bad_request(format!("the table has no column `{name}`"))),
        (Some(first), Some(second)) => Err(bad_request(format!(
            "`{name}` is ambiguous: the table has the columns `{}` and `{}`; write the name exactly",
            first.name, second.name
        ))),
    }
}

fn column_name(column: Option<&ColumnInfo>, name: &str) -> String {
    column.map_or_else(|| name.to_owned(), |column| column.name.clone())
}

/// The `WHERE` of a keyed change; a `null` key value is `IS NULL`; `RDB$DB_KEY` is a row's place.
fn push_where(
    sql: &mut String,
    params: &mut Vec<Param>,
    key: &Map<String, Json>,
    columns: &[ColumnInfo],
) -> Result<(), BackendError> {
    sql.push_str(" WHERE ");
    for (index, (name, value)) in key.iter().enumerate() {
        if index > 0 {
            sql.push_str(" AND ");
        }
        if name.eq_ignore_ascii_case(DB_KEY) {
            let bytes = value
                .as_str()
                .and_then(parse_hex)
                .ok_or_else(|| invalid_value(DB_KEY, "the row's place is `0x` followed by hex digits"))?;
            params.push(Param::Bytes(bytes));
            let _ = write!(sql, "{DB_KEY} = ?");
            continue;
        }
        let column = find(columns, name)?;
        push_ident(sql, &column_name(column, name));
        if value.is_null() {
            sql.push_str(" IS NULL");
        } else {
            params.push(to_param(value, name, column)?);
            sql.push_str(" = ?");
        }
    }
    Ok(())
}

pub(crate) fn statement(
    change: &SqlRowChange,
    table: &str,
    columns: &[ColumnInfo],
    wants_keys: bool,
) -> Result<Statement, BackendError> {
    let mut sql = String::new();
    let mut params = Vec::new();
    let mut returning = Vec::new();
    match change.op {
        SqlRowOp::Insert => {
            sql.push_str("INSERT INTO ");
            sql.push_str(table);
            if change.values.is_empty() {
                sql.push_str(" DEFAULT VALUES");
            } else {
                sql.push_str(" (");
                let mut values = String::new();
                for (index, (name, value)) in change.values.iter().enumerate() {
                    let column = find(columns, name)?;
                    writable(column)?;
                    if index > 0 {
                        sql.push_str(", ");
                        values.push_str(", ");
                    }
                    push_ident(&mut sql, &column_name(column, name));
                    if value.is_null() {
                        values.push_str("NULL");
                    } else {
                        params.push(to_param(value, name, column)?);
                        values.push('?');
                    }
                }
                let _ = write!(sql, ") VALUES ({values})");
            }
            if wants_keys {
                returning = columns
                    .iter()
                    .filter(|column| column.primary_key)
                    .filter(|column| !change.values.keys().any(|name| name.eq_ignore_ascii_case(&column.name)))
                    .map(|column| column.name.clone())
                    .collect();
                if !returning.is_empty() {
                    let mut list = String::new();
                    for (index, name) in returning.iter().enumerate() {
                        if index > 0 {
                            list.push_str(", ");
                        }
                        push_ident(&mut list, name);
                    }
                    let _ = write!(sql, " RETURNING {list}");
                }
            }
        }
        SqlRowOp::Update => {
            if change.key.is_empty() {
                return Err(bad_request("an update needs the row's key"));
            }
            if change.values.is_empty() {
                return Err(bad_request("an update needs at least one changed value"));
            }
            sql.push_str("UPDATE ");
            sql.push_str(table);
            sql.push_str(" SET ");
            for (index, (name, value)) in change.values.iter().enumerate() {
                let column = find(columns, name)?;
                writable(column)?;
                if index > 0 {
                    sql.push_str(", ");
                }
                push_ident(&mut sql, &column_name(column, name));
                if value.is_null() {
                    sql.push_str(" = NULL");
                } else {
                    params.push(to_param(value, name, column)?);
                    sql.push_str(" = ?");
                }
            }
            push_where(&mut sql, &mut params, &change.key, columns)?;
        }
        SqlRowOp::Delete => {
            if change.key.is_empty() {
                return Err(bad_request("a delete needs the row's key"));
            }
            sql.push_str("DELETE FROM ");
            sql.push_str(table);
            push_where(&mut sql, &mut params, &change.key, columns)?;
        }
    }
    Ok(Statement {
        sql,
        params,
        op: change.op,
        returning,
    })
}

/// How one change's row count is judged: `None` when it is as the contract wants.
fn refusal(op: SqlRowOp, affected: u64) -> Option<(&'static str, &'static str)> {
    match (op, affected) {
        (_, 0) => Some((
            codes::MUTATION_NO_ROWS_AFFECTED,
            "the change affected no row (the row is gone, or the key matches none)",
        )),
        (SqlRowOp::Update | SqlRowOp::Delete, 2..) => Some((
            codes::MUTATION_IDENTITY_NOT_UNIQUE,
            "the key matches more than one row; nothing was changed",
        )),
        _ => None,
    }
}

/// The name of the savepoint a mutation sets in the user's transaction. It has a number of its own, so
/// that it never takes the place of a savepoint the user set (a `SAVEPOINT` of the same name moves it).
fn savepoint_name(id: u64) -> String {
    format!("tablex_mutation_{id}")
}

/// Where the mutation's transaction stands, kept outside the failing call so it can still be
/// undone.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tx {
    None,
    /// The mutation opened a transaction.
    Own,
    /// The user's transaction is open; a savepoint (its number: `savepoint_name`) was set.
    Joined(u64),
}

enum RunError {
    Fb(FbError),
    Other(BackendError),
}

impl From<FbError> for RunError {
    fn from(error: FbError) -> Self {
        Self::Fb(error)
    }
}

impl From<BackendError> for RunError {
    fn from(error: BackendError) -> Self {
        Self::Other(error)
    }
}

pub(crate) fn mutate(
    connection: &FbConnection,
    request: &MutationRequest,
    operation: &mut OperationGuard<'_>,
) -> Result<MutationOutcome, BackendError> {
    if request.kind == "create_database" {
        return Err(BackendError::with_code(
            codes::MUTATION_UNSUPPORTED,
            "Firebird creates a database with a CREATE DATABASE statement on a connection to no database; run it from a command line",
        ));
    }
    let table = request
        .object
        .as_deref()
        .filter(|table| !table.is_empty())
        .ok_or_else(|| bad_request("a row change needs the table (`object`)"))?
        .to_owned();
    let changes: Vec<SqlRowChange> = match request.kind.as_str() {
        "insert" | "update" | "delete" => {
            let change: SqlRowChange = serde_json::from_value(request.payload.clone())
                .map_err(|error| bad_request(format!("payload is not a row change: {error}")))?;
            if change.op.kind() != request.kind {
                return Err(bad_request(format!(
                    "the change is a `{}` but the request kind is `{}`",
                    change.op.kind(),
                    request.kind
                )));
            }
            vec![change]
        }
        "batch" => {
            let batch: SqlBatch = serde_json::from_value(request.payload.clone())
                .map_err(|error| bad_request(format!("payload is not a batch: {error}")))?;
            if batch.changes.is_empty() {
                return Err(bad_request("a batch needs at least one change"));
            }
            batch.changes
        }
        other => {
            return Err(BackendError::with_code(
                codes::MUTATION_UNSUPPORTED,
                format!("unknown mutation kind `{other}`"),
            ))
        }
    };
    let wants_keys = request.wants_inserted_keys();

    let guard = connection.lock(Area::Mutation)?;
    let mut active = operation.activate(guard)?;
    if active.cancel_requested() {
        return Err(Failure::Cancelled.error(Area::Mutation));
    }
    let mut conn = active
        .conn
        .take()
        .ok_or_else(|| BackendError::with_code(Area::Mutation.not_connected(), "connection closed"))?;
    let in_user_txn = active.user_txn;
    let mut tx = Tx::None;
    let mut commit_sent = false;
    let mut inserted_keys = Vec::new();
    let cancelled = || active.cancel_requested();
    // The table's names and columns are read on this attachment, inside the call that holds it.
    let result = run(
        &mut conn,
        &table,
        &changes,
        wants_keys,
        in_user_txn,
        &mut tx,
        &mut commit_sent,
        &mut inserted_keys,
        &cancelled,
    );
    match result {
        Ok(affected) => {
            active.conn = Some(conn);
            let outcome = MutationOutcome::new(affected);
            Ok(if wants_keys { outcome.with_inserted_keys(inserted_keys) } else { outcome })
        }
        Err(RunError::Other(error)) => {
            let undone = undo(&mut conn, tx);
            Err(finish_failure(&mut active, conn, undone, error))
        }
        Err(RunError::Fb(error)) => match Failure::of(Area::Mutation, active.cancel_requested(), conn.is_attached(), &error) {
            Failure::Lost(error) => {
                // The connection is gone; whether a COMMIT got through is unknown.
                active.mark_broken();
                if commit_sent {
                    return Err(BackendError::with_code(
                        codes::MUTATION_COMMIT_UNKNOWN,
                        "the connection was lost while committing; the change may or may not have been applied",
                    ));
                }
                Err(error)
            }
            other => {
                let undone = undo(&mut conn, tx);
                let error = other.error(Area::Mutation);
                Err(finish_failure(&mut active, conn, undone, error))
            }
        },
    }
}

/// Puts the attachment back after a failed mutation, or closes it when the rollback failed.
fn finish_failure<G>(
    active: &mut engine_driver_kit::ActiveOperation<'_, G>,
    conn: SimpleConnection,
    undone: bool,
    error: BackendError,
) -> BackendError
where
    G: std::ops::DerefMut<Target = crate::conn::ConnState>,
{
    if undone {
        active.conn = Some(conn);
        error
    } else {
        // The attachment may still hold half a change: do not reuse it.
        active.mark_broken();
        BackendError::with_code(
            Area::Mutation.not_connected(),
            format!("{}; the rollback failed, so the connection was closed", error.message),
        )
    }
}

/// Rolls back what the mutation started; `false` when that failed.
fn undo(conn: &mut SimpleConnection, tx: Tx) -> bool {
    match tx {
        Tx::None => true,
        Tx::Own => conn.rollback().is_ok(),
        Tx::Joined(id) => conn.execute(&format!("ROLLBACK TO SAVEPOINT {}", savepoint_name(id)), ()).is_ok(),
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    conn: &mut SimpleConnection,
    table: &str,
    changes: &[SqlRowChange],
    wants_keys: bool,
    in_user_txn: bool,
    tx: &mut Tx,
    commit_sent: &mut bool,
    inserted_keys: &mut Vec<Map<String, Json>>,
    cancelled: &dyn Fn() -> bool,
) -> Result<u64, RunError> {
    // The catalog is read in the transaction the change runs in, so it is the user's when one is open.
    let started = if in_user_txn {
        let id = crate::conn::next_savepoint();
        conn.execute(&format!("SAVEPOINT {}", savepoint_name(id)), ())?;
        Tx::Joined(id)
    } else {
        conn.begin_transaction_config(crate::conn::read_write())?;
        Tx::Own
    };
    *tx = started;
    let Some(found) = catalog::resolve(conn, Area::Mutation, table)? else {
        return Err(RunError::Other(BackendError::with_code(
            codes::MUTATION_FAILED,
            format!("table `{table}` does not exist"),
        )));
    };
    if found.kind != RelationKind::Table || found.system {
        return Err(RunError::Other(BackendError::with_code(
            codes::MUTATION_FAILED,
            format!("`{table}` is not a base table: it cannot be edited"),
        )));
    }
    let columns = catalog::columns(conn, Area::Mutation, &found.name)?;
    let mut qualified = String::new();
    push_ident(&mut qualified, &found.name);
    let statements = changes
        .iter()
        .map(|change| statement(change, &qualified, &columns, wants_keys))
        .collect::<Result<Vec<_>, _>>()?;

    let mut affected_total = 0_u64;
    for statement in statements {
        // A cancel that came before the statement started has nothing to interrupt: the server only
        // stops a statement that is running.
        if cancelled() {
            return Err(RunError::Other(Failure::Cancelled.error(Area::Mutation)));
        }
        let (affected, returned) = exec_params(conn, &statement.sql, &statement.params, !statement.returning.is_empty())?;
        if let Some((code, message)) = refusal(statement.op, affected) {
            return Err(RunError::Other(BackendError::with_code(code, message)));
        }
        if wants_keys && statement.op == SqlRowOp::Insert {
            let mut key = Map::new();
            for (name, cell) in statement.returning.iter().zip(&returned) {
                key.insert(name.clone(), Json::String(cell.clone()));
            }
            inserted_keys.push(key);
        }
        affected_total += affected;
    }
    match started {
        Tx::Own => {
            *commit_sent = true;
            conn.commit()?;
            *commit_sent = false;
            *tx = Tx::None;
        }
        // The user's transaction goes on; the savepoint's job is done.
        Tx::Joined(id) => {
            let _ = conn.execute(&format!("RELEASE SAVEPOINT {}", savepoint_name(id)), ());
        }
        Tx::None => {}
    }
    Ok(affected_total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn column(name: &str, base: &str) -> ColumnInfo {
        ColumnInfo {
            name: name.into(),
            data_type: base.into(),
            base_type: base.split('(').next().unwrap().into(),
            ddl_type: base.into(),
            nullable: true,
            primary_key: false,
            identity: false,
            identity_always: false,
            generated: false,
            computed: None,
            default: None,
            comment: None,
            array: false,
            collation: None,
            identity_start: None,
            identity_step: None,
            domain: false,
            own_default: None,
            own_not_null: false,
        }
    }

    #[test]
    fn a_value_holding_the_replacement_character_is_refused_for_a_column_without_charset() {
        let mut none = column("NOTE", "VARCHAR(30)");
        none.ddl_type = "VARCHAR(30) CHARACTER SET NONE".into();
        let error = to_param(&json!("caf\u{FFFD}"), "NOTE", Some(&none)).unwrap_err();
        assert!(error.message.contains("U+FFFD") && error.message.contains("not shown"), "{}", error.message);
        assert_eq!(error.code.as_deref(), Some(codes::MUTATION_INVALID_VALUE));
        // Text is fine, and so is the same character in a column that has a charset.
        assert!(to_param(&json!("caf\u{e9}"), "NOTE", Some(&none)).is_ok());
        let mut utf8 = column("NOTE", "VARCHAR(30)");
        utf8.ddl_type = "VARCHAR(30) CHARACTER SET UTF8".into();
        assert!(to_param(&json!("caf\u{FFFD}"), "NOTE", Some(&utf8)).is_ok());
    }

    #[test]
    fn a_name_that_differs_in_case_from_two_columns_is_ambiguous_and_one_that_differs_from_one_is_found() {
        let columns = [column("Qty", "INTEGER"), column("qTy", "INTEGER"), column("PRICE", "INTEGER")];
        // Exact, and exact in upper case, win whatever else is there.
        assert_eq!(find(&columns, "qTy").unwrap().unwrap().name, "qTy");
        assert_eq!(find(&columns, "price").unwrap().unwrap().name, "PRICE");
        // Two columns that differ from the name in case alone: not for the driver to pick.
        let error = find(&columns, "QTy").unwrap_err();
        assert!(error.message.contains("ambiguous") && error.message.contains("`Qty`") && error.message.contains("`qTy`"), "{}", error.message);
        assert!(find(&columns, "nothing").is_err());
        // One column that differs in case alone is the one meant.
        assert_eq!(find(&[column("Qty", "INTEGER")], "qTY").unwrap().unwrap().name, "Qty");
    }

    fn change(value: serde_json::Value) -> SqlRowChange {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn an_insert_marks_values_and_writes_null_as_a_literal() {
        let columns = [column("A", "INTEGER"), column("B", "VARCHAR(10)")];
        let built = statement(&change(json!({"op": "insert", "values": {"a": 1, "b": null}})), "\"T\"", &columns, false).unwrap();
        assert_eq!(built.sql, "INSERT INTO \"T\" (\"A\", \"B\") VALUES (?, NULL)");
        assert_eq!(built.params, [Param::Number("1".into())]);
        let empty = statement(&change(json!({"op": "insert"})), "\"T\"", &columns, false).unwrap();
        assert_eq!(empty.sql, "INSERT INTO \"T\" DEFAULT VALUES");
    }

    #[test]
    fn server_filled_keys_are_read_back_with_returning() {
        let mut id = column("ID", "INTEGER");
        id.primary_key = true;
        let columns = [id, column("B", "VARCHAR(10)")];
        let built = statement(&change(json!({"op": "insert", "values": {"b": "x"}})), "T", &columns, true).unwrap();
        assert_eq!(built.sql, "INSERT INTO T (\"B\") VALUES (?) RETURNING \"ID\"");
        assert_eq!(built.returning, ["ID"]);
        // A key the caller gave is not read back.
        let given = statement(&change(json!({"op": "insert", "values": {"id": 1}})), "T", &columns, true).unwrap();
        assert!(given.returning.is_empty() && !given.sql.contains("RETURNING"));
    }

    #[test]
    fn an_update_and_a_delete_key_by_column_and_a_null_key_is_is_null() {
        let columns = [column("ID", "INTEGER"), column("QTY", "INTEGER")];
        let update = statement(
            &change(json!({"op": "update", "key": {"id": 7, "qty": null}, "values": {"qty": 5}})),
            "T",
            &columns,
            false,
        )
        .unwrap();
        assert_eq!(update.sql, "UPDATE T SET \"QTY\" = ? WHERE \"ID\" = ? AND \"QTY\" IS NULL");
        assert_eq!(update.params, [Param::Number("5".into()), Param::Number("7".into())]);
        assert!(statement(&change(json!({"op": "update", "key": {}, "values": {"qty": 1}})), "T", &columns, false).is_err());
        assert!(statement(&change(json!({"op": "delete", "key": {"nope": 1}})), "T", &columns, false).is_err());
    }

    #[test]
    fn a_computed_column_takes_no_value_but_may_be_part_of_a_key() {
        let mut total = column("TOTAL", "INTEGER");
        total.generated = true;
        total.computed = Some("(QTY * 2)".into());
        let columns = [column("ID", "INTEGER"), column("QTY", "INTEGER"), total];
        for change in [
            json!({"op": "update", "key": {"id": 1}, "values": {"total": 4}}),
            json!({"op": "update", "key": {"id": 1}, "values": {"total": null}}),
            json!({"op": "insert", "values": {"id": 1, "TOTAL": 4}}),
        ] {
            let error = statement(&self::change(change), "T", &columns, false).unwrap_err();
            assert_eq!(error.code.as_deref(), Some(codes::MUTATION_VALUE_NOT_EDITABLE));
            assert!(error.message.contains("`TOTAL` is computed"), "{}", error.message);
        }
        // Read in a key, it is a column like another: a table with no key is edited by all its columns.
        let update = statement(&change(json!({"op": "update", "key": {"id": 1, "total": 2}, "values": {"qty": 1}})), "T", &columns, false).unwrap();
        assert_eq!(update.sql, "UPDATE T SET \"QTY\" = ? WHERE \"ID\" = ? AND \"TOTAL\" = ?");
    }

    #[test]
    fn a_row_may_be_keyed_by_its_place_in_the_database() {
        let columns = [column("A", "INTEGER")];
        let delete = statement(&change(json!({"op": "delete", "key": {"rdb$db_key": "0x0100000002000000"}})), "T", &columns, false).unwrap();
        assert_eq!(delete.sql, "DELETE FROM T WHERE RDB$DB_KEY = ?");
        assert_eq!(delete.params, [Param::Bytes(vec![1, 0, 0, 0, 2, 0, 0, 0])]);
        assert_eq!(delete.params[0].literal(), "x'0100000002000000'");
        let error = statement(&change(json!({"op": "delete", "key": {"RDB$DB_KEY": "nothex"}})), "T", &columns, false).unwrap_err();
        assert_eq!(error.code.as_deref(), Some(codes::MUTATION_INVALID_VALUE));
    }

    #[test]
    fn parameters_are_spliced_as_escaped_typed_literals_outside_quoted_names() {
        let sql = "UPDATE \"T?\" SET \"A\" = ?, \"B\" = ?, \"C\" = ?, \"D\" = ? WHERE \"E\" = ?";
        let text = splice(
            sql,
            &[
                Param::Text("O'Brien ? \"x\"".into()),
                Param::Bytes(vec![0xDE, 0xAD]),
                Param::Cast("2024-02-29 13:14:15".into(), "TIMESTAMP".into()),
                Param::Bool(true),
                Param::Int(-3),
            ],
        );
        assert_eq!(
            text,
            "UPDATE \"T?\" SET \"A\" = 'O''Brien ? \"x\"', \"B\" = x'DEAD', \"C\" = CAST('2024-02-29 13:14:15' AS TIMESTAMP), \"D\" = TRUE WHERE \"E\" = -3"
        );
    }

    #[test]
    fn values_follow_the_column_type() {
        let blob = column("R", "BLOB BINARY");
        assert_eq!(to_param(&json!("0xDEAD"), "r", Some(&blob)).unwrap(), Param::Bytes(vec![0xDE, 0xAD]));
        assert_eq!(
            to_param(&json!("dead"), "r", Some(&blob)).unwrap_err().code.as_deref(),
            Some(codes::MUTATION_INVALID_VALUE)
        );
        let octets = column("R", "VARBINARY(4)");
        assert!(matches!(to_param(&json!("0x01"), "r", Some(&octets)).unwrap(), Param::Bytes(_)));
        let decimal = column("D", "NUMERIC(10,2)");
        assert_eq!(to_param(&json!("12.50"), "d", Some(&decimal)).unwrap(), Param::Number("12.50".into()));
        assert_eq!(
            to_param(&json!("1e3"), "d", Some(&decimal)).unwrap(),
            Param::Cast("1e3".into(), "NUMERIC(10,2)".into())
        );
        assert!(to_param(&json!("12; DROP TABLE t"), "d", Some(&decimal)).is_err());
        let date = column("D", "DATE");
        assert_eq!(to_param(&json!("2024-02-29T00:00:00Z"), "d", Some(&date)).unwrap(), Param::Cast("2024-02-29".into(), "DATE".into()));
        let ts = column("T", "TIMESTAMP");
        assert_eq!(
            to_param(&json!("2024-02-29"), "t", Some(&ts)).unwrap(),
            Param::Cast("2024-02-29 00:00:00".into(), "TIMESTAMP".into())
        );
        assert_eq!(to_param(&json!(true), "b", Some(&column("B", "BOOLEAN"))).unwrap(), Param::Bool(true));
        assert_eq!(to_param(&json!(true), "b", Some(&column("B", "SMALLINT"))).unwrap(), Param::Int(1));
        let mut array = column("O", "INTEGER[1:3]");
        array.array = true;
        array.base_type = "ARRAY".into();
        assert_eq!(
            to_param(&json!("x"), "o", Some(&array)).unwrap_err().code.as_deref(),
            Some(codes::MUTATION_VALUE_NOT_EDITABLE)
        );
        // A fraction past the fourth digit is dropped (a microsecond value), with or without a zone after it.
        assert_eq!(temporal_text(Kind::Timestamp, "2024-02-29 13:14:15.123456"), "2024-02-29 13:14:15.1234");
        assert_eq!(temporal_text(Kind::Timestamp, "2024-02-29T13:14:15.123456Z"), "2024-02-29 13:14:15.1234");
        assert_eq!(temporal_text(Kind::Timestamp, "2024-02-29 13:14:15.123456 +01:00"), "2024-02-29 13:14:15.1234 +01:00");
        assert_eq!(temporal_text(Kind::Time, "13:14:15.1234567"), "13:14:15.1234");
        assert_eq!(temporal_text(Kind::Timestamp, "2024-02-29 13:14:15.12"), "2024-02-29 13:14:15.12");
        assert_eq!(temporal_text(Kind::Time, "13:14:15"), "13:14:15");
        // A multi-byte character at byte 10 is not a char boundary: no panic.
        assert_eq!(temporal_text(Kind::Timestamp, "2024-02-2\u{e9}1:14"), "2024-02-2\u{e9}1:14");
    }

    #[test]
    fn numbers_are_checked_before_they_reach_the_text() {
        for good in ["1", "-1.5", "+2", ".5", "1e10", "1.5E-3"] {
            assert!(is_number(good), "{good}");
        }
        for bad in ["", "-", "1 2", "1e", "1;", "0x10", "NaN", "--1"] {
            assert!(!is_number(bad), "{bad}");
        }
    }

    #[test]
    fn row_counts_are_judged_by_the_contract() {
        assert_eq!(refusal(SqlRowOp::Insert, 0).unwrap().0, codes::MUTATION_NO_ROWS_AFFECTED);
        assert_eq!(refusal(SqlRowOp::Update, 2).unwrap().0, codes::MUTATION_IDENTITY_NOT_UNIQUE);
        assert!(refusal(SqlRowOp::Insert, 1).is_none());
        assert!(refusal(SqlRowOp::Delete, 1).is_none());
    }
}
