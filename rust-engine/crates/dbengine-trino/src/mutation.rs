//! Mutations under the shared SQL contract (`engine_driver_api::sql`): row changes by key.
//!
//! | kind              | database | object | identity                    | payload                          |
//! |-------------------|----------|--------|-----------------------------|----------------------------------|
//! | `insert`          | catalog  | table  | `SqlTableIdentity` (schema) | one `SqlRowChange`, `op: insert` |
//! | `update`/`delete` | catalog  | table  | same                        | one `SqlRowChange` with a `key`  |
//! | `batch`           | catalog  | table  | same                        | `SqlBatch`: ordered changes      |
//!
//! `database` is the catalog and `identity.schema` the schema (each defaulting to the URI's).
//!
//! # What Trino can and cannot do here
//!
//! * **Values are typed here, not by the server** (see `literal`): every value becomes a literal
//!   cast to the column's own type, built from validated digits, dates and hex; a value the column
//!   cannot hold is `mutation.invalid_value` and nothing is written (a `CAST` to `varchar(5)`
//!   would silently truncate). `array`, `map`, `row`, interval and `time with time zone` columns
//!   are not editable as text (`mutation.value_not_editable`).
//! * **The connector decides what is writable.** Many refuse `INSERT`, `UPDATE` or `DELETE`
//!   (`This connector does not support updates`, `NOT_SUPPORTED`); that refusal is returned as
//!   `mutation.unsupported` with the server's own message, nothing having been written. A
//!   connector that does not support row-level `DELETE` or `UPDATE` by an arbitrary predicate says
//!   so the same way.
//! * **A key addresses exactly one row.** Trino has no row identity; the key the host sends is
//!   used as the `WHERE` (a `null` is `IS NULL`, a NaN `is_nan(col)`). Before anything is written,
//!   the rows every key matches are counted (in the user's session): none is
//!   `mutation.no_rows_affected`, several `mutation.identity_not_unique`, and nothing is changed in
//!   either case. A key may address a row an earlier change of the same batch inserts. When the
//!   connector reports how many rows a write changed, that count is checked again afterwards.
//!   **The window**: another client can change the table between the count and the write; a key that
//!   then matches two rows changes both. That is reported as `mutation.commit_unknown` (in a batch,
//!   the change is under `unknown`): the write is done, so the app must reload, and the message says
//!   the key matched N rows and all of them were changed.
//! * **Inserts** of consecutive changes with the same columns are one multi-row `INSERT`
//!   (Trino pays a round trip per statement); an empty `values` is refused (`mutation.unsupported`:
//!   Trino has no `DEFAULT VALUES`).
//! * No change reports the keys the server assigned (Trino has no `RETURNING`).
//! * The statements run in the connection's session, so a transaction the user opened with
//!   `START TRANSACTION` includes them (and can roll them back).
//!
//! # `batch` is validated, not atomic
//!
//! Trino has no transaction a driver can count on across connectors (most refuse writes in a
//! multi-statement transaction), so a batch is applied as a run of statements in order: every
//! change is **validated first** (unknown columns, key shape, every value, and that every key
//! addresses exactly one row), so a bad batch changes nothing and is the plain error. Then the
//! writes run one stage at a time.
//!
//! **Once a write has been accepted, a stop is `mutation.partially_applied`** (never the plain
//! error or a plain `mutation.cancelled`, or the app would apply the same rows again), with the
//! tail the MySQL driver uses and the request's own change indexes: `applied: [..]; failed: [..];
//! unknown: [..]; not attempted: [..]`. A change goes to `unknown` (never `failed`) when the server
//! may have applied it: the connection broke, or the wait was cut short after the statement was
//! accepted. A single `insert`/`update`/`delete` whose outcome is unknown is
//! `mutation.commit_unknown`. The plain error stays for a first write the server refused (or a
//! cancel before anything was sent).

use crate::http::{Area, Cursor, HttpError, Plane, Update};
use crate::literal::{bind, not_editable, Role};
use crate::query::Active;
use crate::sql::{push_ident, qualified, string_literal};
use crate::types::Ty;
use crate::TrConnection;
use engine_driver_kit::api::sql::{codes, SqlBatch, SqlRowChange, SqlRowOp, SqlTableIdentity};
use engine_driver_kit::api::MutationRequest;
use engine_driver_kit::{BackendError, MutationOutcome, OperationGuard};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::fmt::Write;

/// Rows of one multi-row `INSERT`.
const INSERT_ROWS: usize = 500;

fn bad_request(message: impl Into<String>) -> BackendError {
    BackendError::with_code(codes::MUTATION_BAD_REQUEST, message)
}

fn unsupported(message: impl Into<String>) -> BackendError {
    BackendError::with_code(codes::MUTATION_UNSUPPORTED, message)
}

/// A mutation after validation of the request (no network).
#[derive(Debug, PartialEq)]
pub(crate) struct Plan {
    pub catalog: Option<String>,
    pub schema: Option<String>,
    pub table: String,
    pub changes: Vec<SqlRowChange>,
    /// A `batch` request (its failures are reported by index).
    pub batch: bool,
}

impl Plan {
    pub(crate) fn parse(request: &MutationRequest) -> Result<Self, BackendError> {
        let changes = match request.kind.as_str() {
            "insert" | "update" | "delete" => {
                let change: SqlRowChange = serde_json::from_value(request.payload.clone())
                    .map_err(|error| bad_request(format!("payload is not a SqlRowChange: {error}")))?;
                if change.op.kind() != request.kind {
                    return Err(bad_request(format!(
                        "op `{}` does not match the mutation kind `{}`",
                        change.op.kind(),
                        request.kind
                    )));
                }
                vec![change]
            }
            "batch" => {
                let batch: SqlBatch = serde_json::from_value(request.payload.clone())
                    .map_err(|error| bad_request(format!("payload is not a SqlBatch: {error}")))?;
                if batch.changes.is_empty() {
                    return Err(bad_request("the batch has no changes"));
                }
                batch.changes
            }
            other => return Err(unsupported(format!("unsupported mutation kind `{other}`"))),
        };
        let identity = if request.identity.is_null() {
            SqlTableIdentity::default()
        } else {
            serde_json::from_value::<SqlTableIdentity>(request.identity.clone())
                .map_err(|error| bad_request(format!("identity is not a SqlTableIdentity: {error}")))?
        };
        let table = request
            .object
            .clone()
            .filter(|table| !table.is_empty())
            .ok_or_else(|| bad_request("missing table (object)"))?;
        for change in &changes {
            match change.op {
                SqlRowOp::Insert => {}
                SqlRowOp::Update if change.key.is_empty() => return Err(bad_request("key is empty")),
                SqlRowOp::Update if change.values.is_empty() => {
                    return Err(bad_request("nothing to update: values is empty"));
                }
                SqlRowOp::Delete if change.key.is_empty() => return Err(bad_request("key is empty")),
                SqlRowOp::Update | SqlRowOp::Delete => {}
            }
        }
        Ok(Self {
            catalog: request.database.clone().filter(|database| !database.is_empty()),
            schema: identity.schema.filter(|schema| !schema.is_empty()),
            table,
            changes,
            batch: request.kind == "batch",
        })
    }
}

/// The column types of the target table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Table {
    pub name: String,
    pub columns: HashMap<String, Ty>,
}

impl Table {
    fn column(&self, name: &str) -> Result<&Ty, BackendError> {
        self.columns
            .get(name)
            .ok_or_else(|| bad_request(format!("`{}` has no column `{name}`", self.name)))
    }
}

/// One statement of a mutation and what it stands for.
#[derive(Debug, PartialEq)]
pub(crate) struct Stage {
    /// The request's changes this statement writes (indexes).
    pub changes: Vec<usize>,
    pub sql: String,
    /// Rows the statement is expected to write.
    pub rows: u64,
    /// An update or delete: the connector reports how many rows it changed, and it is one.
    pub by_key: bool,
}

/// The entries of `map` in name order: a JSON object has no order the driver can trust (its iteration order depends on the
/// `serde_json` features a build unifies in), and the same change must give the same statement.
fn by_name(map: &Map<String, Value>) -> Vec<(&String, &Value)> {
    let mut entries: Vec<_> = map.iter().collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    entries
}

/// `"k1" = <literal> AND "k2" IS NULL`, the columns in name order.
fn predicate(key: &Map<String, Value>, table: &Table) -> Result<String, BackendError> {
    let mut sql = String::new();
    for (index, (name, value)) in by_name(key).into_iter().enumerate() {
        if index > 0 {
            sql.push_str(" AND ");
        }
        let mut ident = String::new();
        push_ident(&mut ident, name);
        let ty = table.column(name)?;
        if value.is_null() {
            if !ty.is_editable() {
                return Err(not_editable(name, ty));
            }
            let _ = write!(sql, "{ident} IS NULL");
            continue;
        }
        let bound = bind(name, ty, value, Role::Key)?;
        if bound.nan {
            // NaN is not equal to itself.
            let _ = write!(sql, "is_nan({ident})");
        } else {
            let _ = write!(sql, "{ident} = {}", bound.sql);
        }
    }
    Ok(sql)
}

/// Validates `changes` against `table` and builds every statement; nothing is sent.
pub(crate) fn build_stages(
    changes: &[SqlRowChange],
    table_sql: &str,
    table: &Table,
) -> Result<Vec<Stage>, BackendError> {
    let mut stages: Vec<Stage> = Vec::new();
    // The columns and rows of the multi-row INSERT being collected.
    let mut insert: Option<(Vec<String>, Vec<String>, Vec<usize>)> = None;
    let flush = |insert: &mut Option<(Vec<String>, Vec<String>, Vec<usize>)>, stages: &mut Vec<Stage>| {
        if let Some((columns, rows, indexes)) = insert.take() {
            let mut sql = format!("INSERT INTO {table_sql} (");
            for (position, column) in columns.iter().enumerate() {
                if position > 0 {
                    sql.push_str(", ");
                }
                push_ident(&mut sql, column);
            }
            sql.push_str(") VALUES ");
            sql.push_str(&rows.join(", "));
            stages.push(Stage {
                rows: indexes.len() as u64,
                changes: indexes,
                sql,
                by_key: false,
            });
        }
    };
    for (position, change) in changes.iter().enumerate() {
        match change.op {
            SqlRowOp::Insert => {
                if change.values.is_empty() {
                    return Err(unsupported(
                        "Trino cannot insert a row of defaults (it has no DEFAULT VALUES): give at least one value",
                    ));
                }
                let mut columns = Vec::with_capacity(change.values.len());
                let mut row = String::from("(");
                for (index, (name, value)) in by_name(&change.values).into_iter().enumerate() {
                    if index > 0 {
                        row.push_str(", ");
                    }
                    row.push_str(&bind(name, table.column(name)?, value, Role::Write)?.sql);
                    columns.push(name.clone());
                }
                row.push(')');
                match &mut insert {
                    Some((collected, rows, indexes))
                        if *collected == columns && rows.len() < INSERT_ROWS =>
                    {
                        rows.push(row);
                        indexes.push(position);
                    }
                    _ => {
                        flush(&mut insert, &mut stages);
                        insert = Some((columns, vec![row], vec![position]));
                    }
                }
            }
            SqlRowOp::Update | SqlRowOp::Delete => {
                flush(&mut insert, &mut stages);
                let key_sql = predicate(&change.key, table)?;
                let sql = if change.op == SqlRowOp::Update {
                    let mut sql = format!("UPDATE {table_sql} SET ");
                    for (index, (name, value)) in by_name(&change.values).into_iter().enumerate() {
                        if index > 0 {
                            sql.push_str(", ");
                        }
                        push_ident(&mut sql, name);
                        let _ = write!(sql, " = {}", bind(name, table.column(name)?, value, Role::Write)?.sql);
                    }
                    let _ = write!(sql, " WHERE {key_sql}");
                    sql
                } else {
                    format!("DELETE FROM {table_sql} WHERE {key_sql}")
                };
                stages.push(Stage {
                    changes: vec![position],
                    sql,
                    rows: 1,
                    by_key: true,
                });
            }
        }
    }
    flush(&mut insert, &mut stages);
    Ok(stages)
}

/// Why a stage stopped.
struct Stop {
    error: BackendError,
    /// The server may have applied the stage.
    unknown: bool,
    /// The stage was never sent (a cancel before the statement went out): it is not attempted,
    /// not failed.
    unsent: bool,
    /// The stage is known to be applied (more widely than asked): `unknown` for the app, which
    /// must reload, but the message does not say "may have".
    applied: bool,
}

impl Stop {
    fn refused(error: BackendError) -> Self {
        Self {
            error,
            unknown: false,
            unsent: false,
            applied: false,
        }
    }

    /// A cancel that was seen before the statement was sent: nothing was written.
    fn unsent() -> Self {
        Self {
            unsent: true,
            ..Self::refused(BackendError::with_code(
                codes::MUTATION_CANCELLED,
                "operation cancelled",
            ))
        }
    }

    /// A key that matched `written` rows when the change ran: all of them were changed.
    fn widened(written: u64) -> Self {
        Self {
            unknown: true,
            applied: true,
            ..Self::refused(BackendError::with_code(
                codes::MUTATION_IDENTITY_NOT_UNIQUE,
                format!(
                    "the key matched {written} rows when the change ran, and the change was applied \
                     to all {written} of them, not one: reload the table"
                ),
            ))
        }
    }

    /// The connection is lost as far as the app is concerned.
    fn lost(error: BackendError) -> Self {
        Self {
            unknown: true,
            ..Self::refused(error)
        }
    }

    fn of(error: HttpError, cancel_requested: bool) -> Self {
        let unknown = error.outcome_unknown() || cancel_requested;
        Self {
            unknown,
            ..Self::refused(error.into_backend(Area::Mutation, cancel_requested))
        }
    }
}

/// The `mutation.partially_applied` answer: the request's change indexes, by outcome. The tail
/// is stable text the app parses: `applied: [..]; failed: [..]; unknown: [..]; not attempted: [..]`.
fn partial_error(
    table: &str,
    stop: &Stop,
    mut applied: Vec<usize>,
    here: &[usize],
    later: &[usize],
) -> BackendError {
    let list = |indexes: &[usize]| {
        let mut sorted = indexes.to_vec();
        sorted.sort_unstable();
        sorted
            .iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    };
    applied.sort_unstable();
    // A stage that was never sent is not attempted, with the ones after it.
    let not_attempted: Vec<usize> = if stop.unsent {
        here.iter().chain(later).copied().collect()
    } else {
        later.to_vec()
    };
    let (failed, unknown): (&[usize], &[usize]) = match (stop.unsent, stop.unknown) {
        (true, _) => (&[], &[]),
        (false, true) => (&[], here),
        (false, false) => (here, &[]),
    };
    let what = if stop.unknown && !stop.applied {
        "the outcome of the changes (the server may have applied them)"
    } else {
        "the changes"
    };
    BackendError::with_code(
        codes::MUTATION_PARTIALLY_APPLIED,
        format!(
            "stopped at {what} {} ({}). The Trino driver does not run a batch as one transaction, \
             so the changes before are NOT rolled back from `{table}`. applied: [{}]; failed: [{}]; \
             unknown: [{}]; not attempted: [{}]",
            list(here),
            stop.error.message,
            list(&applied),
            list(failed),
            list(unknown),
            list(&not_attempted),
        ),
    )
}

/// What a statement of a mutation produced.
struct Done {
    rows: Vec<Vec<Value>>,
    update: Option<Update>,
}

/// Why [`run`] failed.
struct RunError {
    error: HttpError,
    /// The statement went out. `false`: a cancel was seen first, nothing was sent.
    sent: bool,
}

impl From<HttpError> for RunError {
    fn from(error: HttpError) -> Self {
        Self { error, sent: true }
    }
}

/// Runs `sql` in the user's session and waits for it to end.
fn run(connection: &TrConnection, active: &Active<'_, '_>, sql: &str) -> Result<Done, RunError> {
    let _mark = connection.inflight.begin(active.operation_id());
    if active.cancel_requested() {
        return Err(RunError {
            error: HttpError::cancelled(),
            sent: false,
        });
    }
    let state = active.state.borrow().clone();
    let mut cursor = Cursor::start(
        &connection.client,
        Plane::Query,
        sql,
        &state,
        Some(&active.state),
        Some(&connection.inflight),
    )?;
    let mut rows = Vec::new();
    loop {
        if active.cancel_requested() {
            cursor.cancel();
            return Err(HttpError::cancelled().into());
        }
        if let Some(data) = cursor.data() {
            let page: Vec<Vec<Value>> = serde_json::from_str(data)
                .map_err(|error| HttpError::Protocol(format!("unreadable reply: {error}")))?;
            rows.extend(page);
        }
        if !cursor.advance()? {
            break;
        }
    }
    Ok(Done {
        rows,
        update: cursor.update().cloned(),
    })
}

fn count_of(done: &Done) -> Option<u64> {
    match done.rows.first()?.first()? {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.parse().ok(),
        _ => None,
    }
}

/// Runs one stage; `Ok` when its rows are written.
fn run_stage(connection: &TrConnection, active: &Active<'_, '_>, stage: &Stage) -> Result<(), Stop> {
    let fail = |failure: RunError| match connection.abandoned(Area::Mutation) {
        Some(lost) => Stop::lost(lost),
        None if !failure.sent => Stop::unsent(),
        None => Stop::of(failure.error, active.cancel_requested()),
    };
    let done = run(connection, active, &stage.sql).map_err(fail)?;
    match done.update.and_then(|update| update.count) {
        Some(0) => Err(Stop::refused(BackendError::with_code(
            codes::MUTATION_NO_ROWS_AFFECTED,
            "the statement changed no row",
        ))),
        Some(written) if stage.by_key && written > 1 => Err(Stop::widened(written)),
        _ => Ok(()),
    }
}

/// Whether a row inserted earlier in the batch is the row a key addresses.
enum Match {
    Yes,
    No,
    /// The row leaves this key column to the table's default.
    Unknown(String),
}

fn key_match(row: &Map<String, Value>, key: &Map<String, Value>) -> Match {
    for (column, wanted) in key {
        match row.get(column) {
            None => return Match::Unknown(column.clone()),
            Some(value) if value != wanted => return Match::No,
            Some(_) => {}
        }
    }
    Match::Yes
}

/// Counts the rows of the table a key matches now.
type CountRows<'a> = &'a mut dyn FnMut(&Map<String, Value>) -> Result<u64, BackendError>;

/// Checks, before anything is written, that every update and delete of `changes` addresses exactly
/// one row: in the table now (`count` returns how many rows a key matches) or among the rows an
/// earlier change of the batch inserts. A key that matches none is `mutation.no_rows_affected`, one
/// that matches several `mutation.identity_not_unique`: nothing is changed in either case. Later
/// changes are matched against the table as it is before the batch: address rows by columns that
/// earlier changes of the batch do not modify (the primary key).
pub(crate) fn verify_keys(
    changes: &[SqlRowChange],
    count: CountRows<'_>,
) -> Result<(), BackendError> {
    // Rows inserted earlier in the batch, as the request names them (updates folded in).
    let mut pending: Vec<Map<String, Value>> = Vec::new();
    // Keys of rows already deleted from the table by an earlier change.
    let mut deleted: Vec<&Map<String, Value>> = Vec::new();
    for change in changes {
        if change.op == SqlRowOp::Insert {
            pending.push(change.values.clone());
            continue;
        }
        let mut here = Vec::new();
        for (index, row) in pending.iter().enumerate() {
            match key_match(row, &change.key) {
                Match::Yes => here.push(index),
                Match::No => {}
                Match::Unknown(column) => {
                    return Err(unsupported(format!(
                        "the key names column `{column}`, which an earlier insert of the batch \
                         leaves to its default; send that insert separately"
                    )));
                }
            }
        }
        let stored = if deleted.contains(&&change.key) {
            0
        } else {
            count(&change.key)?
        };
        match stored + here.len() as u64 {
            0 => {
                return Err(BackendError::with_code(
                    codes::MUTATION_NO_ROWS_AFFECTED,
                    "the key matches no row",
                ));
            }
            1 => {}
            matches => {
                return Err(BackendError::with_code(
                    codes::MUTATION_IDENTITY_NOT_UNIQUE,
                    format!("the key matches {matches} rows; nothing was changed"),
                ));
            }
        }
        match (change.op, here.first()) {
            (SqlRowOp::Update, Some(&index)) => pending[index].extend(change.values.clone()),
            (SqlRowOp::Delete, Some(&index)) => {
                pending.remove(index);
            }
            (SqlRowOp::Delete, None) => deleted.push(&change.key),
            _ => {}
        }
    }
    Ok(())
}

/// The columns of the target table, from the catalog (outside the user's session).
fn load_table(
    connection: &TrConnection,
    catalog: &str,
    schema: &str,
    name: &str,
) -> Result<Table, BackendError> {
    let mut quoted = String::new();
    push_ident(&mut quoted, catalog);
    let sql = format!(
        "SELECT column_name, data_type FROM {quoted}.information_schema.columns \
         WHERE table_schema = {} AND table_name = {}",
        string_literal(schema),
        string_literal(name)
    );
    let rows = connection
        .client
        .rows(&sql, Some(catalog), None)
        .map_err(|error| error.into_backend(Area::Mutation, false))?;
    if rows.is_empty() {
        return Err(bad_request(format!(
            "`{catalog}`.`{schema}`.`{name}` does not exist (or has no columns)"
        )));
    }
    Ok(Table {
        name: name.to_owned(),
        columns: rows
            .iter()
            .map(|row| {
                let text = |index: usize| row.get(index).and_then(Value::as_str).unwrap_or_default();
                (text(0).to_owned(), Ty::parse(text(1)))
            })
            .collect(),
    })
}

pub(crate) fn mutate(
    connection: &TrConnection,
    request: &MutationRequest,
    operation: &mut OperationGuard<'_>,
) -> Result<MutationOutcome, BackendError> {
    let plan = Plan::parse(request)?;
    connection.check_open(Area::Mutation)?;
    let initial = &connection.client.initial;
    let catalog = plan
        .catalog
        .clone()
        .or_else(|| initial.catalog.clone())
        .ok_or_else(|| bad_request("missing catalog (database)"))?;
    let schema = plan
        .schema
        .clone()
        .or_else(|| initial.schema.clone())
        .ok_or_else(|| bad_request("missing schema (identity.schema)"))?;
    let table = load_table(connection, &catalog, &schema, &plan.table)?;
    let table_sql = qualified(Some(&catalog), Some(&schema), &plan.table);
    // Every statement is built, and so every value validated, before the first write: a bad
    // value changes nothing.
    let stages = build_stages(&plan.changes, &table_sql, &table)?;
    let guard = connection.lock(Area::Mutation)?;
    let active = operation.activate(guard)?;
    // The keys are counted in the user's session, so rows of the user's own transaction count.
    let count = |key: &Map<String, Value>| -> Result<u64, BackendError> {
        let sql = format!("SELECT count(*) FROM {table_sql} WHERE {}", predicate(key, &table)?);
        let done = run(connection, &active, &sql).map_err(|failure| {
            connection.abandoned(Area::Mutation).unwrap_or_else(|| {
                failure
                    .error
                    .into_backend(Area::Mutation, active.cancel_requested())
            })
        })?;
        count_of(&done).ok_or_else(|| {
            BackendError::with_code(codes::MUTATION_FAILED, "the number of rows a key matches is unreadable")
        })
    };
    verify_keys(&plan.changes, &mut { count })?;
    let mut applied: Vec<usize> = Vec::new();
    for (position, stage) in stages.iter().enumerate() {
        let later = || -> Vec<usize> {
            stages[position + 1..]
                .iter()
                .flat_map(|stage| stage.changes.iter().copied())
                .collect()
        };
        let stop = if active.cancel_requested() {
            Stop::unsent()
        } else {
            match run_stage(connection, &active, stage) {
                Ok(()) => {
                    applied.extend(&stage.changes);
                    continue;
                }
                Err(stop) => stop,
            }
        };
        let nothing_before = applied.is_empty();
        return Err(match (plan.batch, nothing_before, stop.unknown) {
            // A refusal of the first write: the plain error.
            (_, true, false) => stop.error,
            (false, true, true) => BackendError::with_code(
                codes::MUTATION_COMMIT_UNKNOWN,
                if stop.applied {
                    stop.error.message
                } else {
                    format!("{}; the server may have applied the change", stop.error.message)
                },
            ),
            _ => partial_error(&plan.table, &stop, applied, &stage.changes, &later()),
        });
    }
    Ok(MutationOutcome::new(plan.changes.len() as u64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine_driver_kit::api::OperationId;
    use serde_json::json;

    fn request(kind: &str, payload: Value) -> MutationRequest {
        MutationRequest {
            operation_id: OperationId(1),
            kind: kind.into(),
            database: Some("memory".into()),
            object: Some("items".into()),
            identity: json!({"schema": "default"}),
            payload,
        }
    }

    fn table() -> Table {
        Table {
            name: "items".into(),
            columns: [
                ("tenant", "integer"),
                ("id", "bigint"),
                ("name", "varchar(10)"),
                ("price", "decimal(10,2)"),
                ("tags", "array(varchar)"),
                ("score", "double"),
            ]
            .into_iter()
            .map(|(name, ty)| (name.to_owned(), Ty::parse(ty)))
            .collect(),
        }
    }

    fn changes(value: Value) -> Vec<SqlRowChange> {
        serde_json::from_value(value).unwrap()
    }

    const T: &str = "\"memory\".\"default\".\"items\"";

    #[test]
    fn requests_are_checked_before_anything_runs() {
        let plan = Plan::parse(&request("insert", json!({"op": "insert", "values": {"id": 1}}))).unwrap();
        assert_eq!((plan.catalog.as_deref(), plan.schema.as_deref(), plan.table.as_str()), (Some("memory"), Some("default"), "items"));
        assert!(!plan.batch);
        let code = |request: MutationRequest| Plan::parse(&request).unwrap_err().code.unwrap().into_owned();
        assert_eq!(code(request("insert", json!({"op": "delete", "key": {"id": 1}}))), "mutation.bad_request");
        assert_eq!(code(request("update", json!({"op": "update", "values": {"name": "x"}}))), "mutation.bad_request");
        assert_eq!(code(request("update", json!({"op": "update", "key": {"id": 1}}))), "mutation.bad_request");
        assert_eq!(code(request("delete", json!({"op": "delete"}))), "mutation.bad_request");
        assert_eq!(code(request("batch", json!({"changes": []}))), "mutation.bad_request");
        assert_eq!(code(request("truncate", json!({}))), "mutation.unsupported");
        let mut no_table = request("insert", json!({"op": "insert", "values": {"id": 1}}));
        no_table.object = None;
        assert_eq!(code(no_table), "mutation.bad_request");
        assert!(Plan::parse(&request("batch", json!({"changes": [{"op": "insert", "values": {"id": 1}}]}))).unwrap().batch);
    }

    #[test]
    fn a_row_change_becomes_typed_statements() {
        // Keys and values are read in name order (a JSON object has no order the driver can trust).
        let stages = build_stages(
            &changes(json!([
                {"op": "update", "key": {"tenant": 1, "id": "7"}, "values": {"name": "it's", "price": "9.5"}},
                {"op": "delete", "key": {"tenant": 1, "name": null}},
            ])),
            T,
            &table(),
        )
        .unwrap();
        assert_eq!(stages.len(), 2);
        assert_eq!(
            stages[0].sql,
            format!("UPDATE {T} SET \"name\" = CAST('it''s' AS varchar(10)), \"price\" = CAST(DECIMAL '9.50' AS decimal(10,2)) WHERE \"id\" = CAST(7 AS bigint) AND \"tenant\" = CAST(1 AS integer)")
        );
        assert!(stages[0].by_key && stages[1].by_key);
        assert_eq!(stages[1].sql, format!("DELETE FROM {T} WHERE \"name\" IS NULL AND \"tenant\" = CAST(1 AS integer)"));
        assert_eq!(stages[1].changes, [1]);
    }

    #[test]
    fn a_statement_does_not_depend_on_the_order_of_the_json_members() {
        let object = |members: &[(&str, Value)]| -> Map<String, Value> { members.iter().map(|(name, value)| ((*name).to_owned(), value.clone())).collect() };
        let make = |key: &[(&str, Value)], values: &[(&str, Value)]| {
            let change = |op: &str| serde_json::from_value(json!({"op": op, "key": object(key), "values": object(values)})).unwrap();
            build_stages(&[change("update"), change("insert")], T, &table()).unwrap().into_iter().map(|stage| stage.sql).collect::<Vec<_>>()
        };
        let key = [("tenant", json!(1)), ("id", json!(7))];
        let values = [("price", json!("9.5")), ("name", json!("a"))];
        let (reversed_key, reversed_values): (Vec<_>, Vec<_>) = (key.iter().rev().cloned().collect(), values.iter().rev().cloned().collect());
        let sql = make(&key, &values);
        assert_eq!(sql, make(&reversed_key, &reversed_values));
        assert!(sql[0].contains("SET \"name\" = ") && sql[0].contains("WHERE \"id\" = "), "{}", sql[0]);
        assert!(sql[1].contains("(\"name\", \"price\")"), "{}", sql[1]);
    }

    #[test]
    fn consecutive_inserts_with_the_same_columns_share_a_statement() {
        let stages = build_stages(
            &changes(json!([
                {"op": "insert", "values": {"tenant": 1, "id": 1}},
                {"op": "insert", "values": {"tenant": 1, "id": 2}},
                {"op": "insert", "values": {"tenant": 2}},
                {"op": "delete", "key": {"id": 1}},
                {"op": "insert", "values": {"tenant": 3, "id": 3}},
            ])),
            T,
            &table(),
        )
        .unwrap();
        assert_eq!(stages.len(), 4);
        assert_eq!(
            stages[0].sql,
            format!("INSERT INTO {T} (\"id\", \"tenant\") VALUES (CAST(1 AS bigint), CAST(1 AS integer)), (CAST(2 AS bigint), CAST(1 AS integer))")
        );
        assert_eq!((stages[0].changes.as_slice(), stages[0].rows), ([0, 1].as_slice(), 2));
        assert_eq!(stages[1].changes, [2]);
        assert!(stages[2].sql.starts_with("DELETE FROM"));
        // A delete in between keeps the order: the last insert is its own statement.
        assert_eq!(stages[3].changes, [4]);
    }

    #[test]
    fn a_bad_change_stops_the_whole_batch_before_it_is_sent() {
        let code = |value: Value| build_stages(&changes(value), T, &table()).unwrap_err().code.unwrap().into_owned();
        assert_eq!(code(json!([{"op": "insert", "values": {"id": 1}}, {"op": "insert", "values": {"nope": 1}}])), "mutation.bad_request");
        assert_eq!(code(json!([{"op": "insert", "values": {"id": 1}}, {"op": "insert", "values": {"name": "far too long for ten"}}])), "mutation.invalid_value");
        assert_eq!(code(json!([{"op": "update", "key": {"tags": "x"}, "values": {"id": 1}}])), "mutation.value_not_editable");
        assert_eq!(code(json!([{"op": "update", "key": {"id": 1}, "values": {"tags": "x"}}])), "mutation.value_not_editable");
        assert_eq!(code(json!([{"op": "insert", "values": {}}])), "mutation.unsupported");
        assert_eq!(code(json!([{"op": "delete", "key": {"id": "abc"}}])), "mutation.invalid_value");
    }

    #[test]
    fn a_nan_key_is_tested_with_is_nan() {
        let stages = build_stages(&changes(json!([{"op": "delete", "key": {"score": "NaN"}}])), T, &table()).unwrap();
        assert_eq!(stages[0].sql, format!("DELETE FROM {T} WHERE is_nan(\"score\")"));
    }

    #[test]
    fn a_stopped_batch_says_what_was_and_was_not_applied() {
        let refused = Stop::refused(BackendError::with_code("mutation.failed", "boom (X)"));
        let error = partial_error("items", &refused, vec![2, 0, 1], &[3, 4], &[6, 5]);
        assert_eq!(error.code.as_deref(), Some("mutation.partially_applied"));
        assert!(error.message.ends_with("applied: [0, 1, 2]; failed: [3, 4]; unknown: []; not attempted: [5, 6]"), "{}", error.message);
        assert!(error.message.contains("boom (X)") && error.message.contains("NOT rolled back"), "{}", error.message);
        let unknown = Stop::lost(BackendError::with_code("mutation.failed", "connection reset"));
        let error = partial_error("items", &unknown, Vec::new(), &[0], &[1]);
        assert!(error.message.ends_with("applied: []; failed: []; unknown: [0]; not attempted: [1]"), "{}", error.message);
        assert!(error.message.contains("may have applied"), "{}", error.message);
        // A cancel seen before the statement went out: not attempted, never failed or unknown.
        let error = partial_error("items", &Stop::unsent(), vec![0], &[1, 2], &[3]);
        assert!(error.message.ends_with("applied: [0]; failed: []; unknown: []; not attempted: [1, 2, 3]"), "{}", error.message);
        assert!(error.message.contains("operation cancelled"), "{}", error.message);
        assert!(!Stop::unsent().unknown);
        assert_eq!(Stop::unsent().error.code.as_deref(), Some("mutation.cancelled"));
    }

    #[test]
    fn a_key_that_matched_several_rows_says_so_and_all_were_changed() {
        let stop = Stop::widened(3);
        assert!(stop.unknown && stop.applied && !stop.unsent);
        assert!(stop.error.message.contains("matched 3 rows") && stop.error.message.contains("all 3"), "{}", stop.error.message);
        // In a batch the change is `unknown` (applied), and the message is not "may have".
        let error = partial_error("items", &stop, vec![0], &[1], &[2]);
        assert!(error.message.ends_with("applied: [0]; failed: []; unknown: [1]; not attempted: [2]"), "{}", error.message);
        assert!(error.message.contains("matched 3 rows") && !error.message.contains("may have applied"), "{}", error.message);
    }

    #[test]
    fn a_server_refusal_is_definite_and_a_broken_connection_is_not() {
        let refusal = Stop::of(
            HttpError::Query(crate::http::QueryError {
                message: "This connector does not support updates".into(),
                name: Some("NOT_SUPPORTED".into()),
                kind: Some("USER_ERROR".into()),
            }),
            false,
        );
        assert!(!refusal.unknown);
        assert_eq!(refusal.error.code.as_deref(), Some("mutation.unsupported"));
        let reset = Stop::of(HttpError::Stream("reset".into()), false);
        assert!(reset.unknown);
        // A reply after the statement was accepted that cannot be used: the server may have run it.
        let http = |status, accepted| HttpError::Http { status, message: "HTTP".into(), accepted };
        assert!(Stop::of(http(500, true), false).unknown);
        assert!(Stop::of(http(401, true), false).unknown);
        assert!(!Stop::of(http(500, false), false).unknown);
        assert!(!Stop::of(http(401, false), false).unknown);
        assert!(Stop::of(HttpError::Protocol("not a result".into()), false).unknown);
        let cancelled = Stop::of(HttpError::cancelled(), true);
        assert!(cancelled.unknown);
        assert_eq!(cancelled.error.code.as_deref(), Some("mutation.cancelled"));
    }

    /// `verify_keys` over `changes` where the table holds `rows` rows for each key's text.
    fn verified(value: Value, stored: &[(Value, u64)]) -> Result<(), String> {
        let mut counted = Vec::new();
        let result = verify_keys(&changes(value), &mut |key: &Map<String, Value>| {
            counted.push(key.clone());
            Ok(stored
                .iter()
                .find(|(wanted, _)| wanted == &Value::Object(key.clone()))
                .map_or(0, |(_, rows)| *rows))
        });
        result.map_err(|error| error.code.unwrap().into_owned())
    }

    #[test]
    fn every_key_is_checked_before_the_first_write() {
        let one = [(json!({"id": 1}), 1)];
        assert_eq!(verified(json!([{"op": "update", "key": {"id": 1}, "values": {"qty": 2}}]), &one), Ok(()));
        assert_eq!(
            verified(json!([{"op": "update", "key": {"id": 2}, "values": {"qty": 2}}]), &one),
            Err("mutation.no_rows_affected".into())
        );
        assert_eq!(
            verified(json!([{"op": "delete", "key": {"id": 1}}]), &[(json!({"id": 1}), 3)]),
            Err("mutation.identity_not_unique".into())
        );
        // A later change that fails stops the batch before the earlier ones were written.
        assert_eq!(
            verified(
                json!([
                    {"op": "insert", "values": {"id": 3, "qty": 1}},
                    {"op": "update", "key": {"id": 99}, "values": {"qty": 2}}
                ]),
                &one
            ),
            Err("mutation.no_rows_affected".into())
        );
    }

    #[test]
    fn rows_inserted_earlier_in_the_batch_can_be_addressed_later() {
        // The key finds the pending row, not the table.
        assert_eq!(
            verified(
                json!([
                    {"op": "insert", "values": {"id": 5, "qty": 1}},
                    {"op": "update", "key": {"id": 5}, "values": {"qty": 10}},
                    {"op": "update", "key": {"id": 5}, "values": {"qty": 11}}
                ]),
                &[]
            ),
            Ok(())
        );
        // The pending row and a stored one with the same key are two rows.
        assert_eq!(
            verified(
                json!([
                    {"op": "insert", "values": {"id": 1, "qty": 1}},
                    {"op": "delete", "key": {"id": 1}}
                ]),
                &[(json!({"id": 1}), 1)]
            ),
            Err("mutation.identity_not_unique".into())
        );
        // A deleted pending row is gone; a deleted stored row is gone.
        assert_eq!(
            verified(
                json!([
                    {"op": "insert", "values": {"id": 5}},
                    {"op": "delete", "key": {"id": 5}},
                    {"op": "delete", "key": {"id": 5}}
                ]),
                &[]
            ),
            Err("mutation.no_rows_affected".into())
        );
        assert_eq!(
            verified(
                json!([
                    {"op": "delete", "key": {"id": 1}},
                    {"op": "update", "key": {"id": 1}, "values": {"qty": 1}}
                ]),
                &[(json!({"id": 1}), 1)]
            ),
            Err("mutation.no_rows_affected".into())
        );
        // A key on a column the insert leaves to its default cannot be told: refused.
        assert_eq!(
            verified(
                json!([
                    {"op": "insert", "values": {"qty": 1}},
                    {"op": "update", "key": {"id": 1}, "values": {"qty": 2}}
                ]),
                &[(json!({"id": 1}), 1)]
            ),
            Err("mutation.unsupported".into())
        );
    }

    #[test]
    fn the_count_of_a_key_is_read_from_the_first_cell() {
        let done = |rows: Value| Done {
            rows: serde_json::from_value(rows).unwrap(),
            update: None,
        };
        assert_eq!(count_of(&done(json!([[3]]))), Some(3));
        assert_eq!(count_of(&done(json!([["0"]]))), Some(0));
        assert_eq!(count_of(&done(json!([]))), None);
    }
}
