//! Mutations under the shared SQL contract (`engine_driver_api::sql`): row changes by key.
//!
//! | kind              | database | object | identity | payload                          |
//! |-------------------|----------|--------|----------|----------------------------------|
//! | `insert`          | keyspace | table  | (none)   | one `SqlRowChange`, `op: insert` |
//! | `update`/`delete` | keyspace | table  | (none)   | one `SqlRowChange` with a `key`  |
//! | `batch`           | keyspace | table  | (none)   | `SqlBatch`: ordered changes      |
//!
//! `database` is the keyspace (defaulting to the URI's).
//!
//! # What CQL does with a change, and what this driver makes of it
//!
//! * **Values are typed here, not by the server** (see `literal`): every value becomes a literal
//!   built from validated digits, dates and hex; a value the column cannot hold is
//!   `mutation.invalid_value` and nothing is written. `counter`, `duration`, collections, tuples,
//!   user-defined types and vectors are not editable as text (`mutation.value_not_editable`), and
//!   neither is a static column (one cell for the whole partition: a row's edit would change every
//!   row of it). The server's own keyspaces (`system`, `system_*`) are read-only.
//! * **The key is the primary key.** A row is addressed by every partition and clustering column,
//!   and nothing else: an `update` or `delete` whose key names other columns, or leaves one out,
//!   is `mutation.bad_request`; a null in the key is `mutation.invalid_value`. The primary key
//!   cannot be changed by an `update` (delete the row and insert it again). Every key addresses at
//!   most one row, so `mutation.identity_not_unique` never happens.
//! * **A write is an upsert** (`INSERT` replaces a row with the same key, `UPDATE` creates a row
//!   that is not there), but a change by key must not do what it did not say. So before anything
//!   is written, each change is checked with a read of its key (one `SELECT`, at the connection's
//!   consistency, with the effect of the changes before it in the same request): an `insert` of a
//!   key that exists is `mutation.failed` (nothing is overwritten), an `update` or `delete` of a
//!   key that does not exist is `mutation.no_rows_affected`. A conditional write (`IF NOT EXISTS`)
//!   would close the window without a read, at the price of a Paxos round per row and a table
//!   type (counters, some ScyllaDB keyspaces) that refuses it. **The window**: another client can
//!   write the key between the read and the write; the write then wins as CQL's last-write rule
//!   says.
//! * **`null`**: an `insert` leaves a null column out (a tombstone for nothing), an `update` sets
//!   it to `null` (deleting the cell).
//! * No change reports keys the server assigned (CQL has no `RETURNING`).
//!
//! # `batch` is validated, not atomic
//!
//! A CQL `BATCH` applies its statements with one timestamp, not in order (an update of the row an
//! insert of the same batch creates is a tie the server breaks by value), is atomic per partition
//! only in isolation, and a conditional one cannot span partitions. A request's changes are
//! ordered, so the driver does not use it: every change is **validated first** (columns, key
//! shape, every value, and the existence of every key), so a bad batch changes nothing and is the
//! plain error. Then the writes run one statement at a time.
//!
//! **Once a write has been accepted, a stop is `mutation.partially_applied`** (never the plain
//! error or a plain `mutation.cancelled`, or the app would apply the same rows again), with the
//! tail the MySQL driver uses and the request's own change indexes: `applied: [..]; failed: [..];
//! unknown: [..]; not attempted: [..]`. A change goes to `unknown` (never `failed`) when the server
//! may have applied it: the connection broke, the wait was cut short after the statement was sent,
//! or the write timed out. A single `insert`/`update`/`delete` whose outcome is unknown is
//! `mutation.commit_unknown`. The plain error stays for a first write the server refused (or a
//! cancel before anything was sent).

use crate::cql::{push_ident, qualified};
use crate::errors::{failure, Area};
use crate::literal::{bind, Role};
use crate::schema::{self, Column, Kind, Object};
use crate::{CassConnection, Waited, Watch, RUNTIME};
use engine_driver_kit::api::sql::{codes, SqlBatch, SqlRowChange, SqlRowOp};
use engine_driver_kit::api::MutationRequest;
use engine_driver_kit::{BackendError, MutationOutcome, OperationGuard};
use scylla::statement::Statement;
use std::collections::HashMap;
use std::fmt::Write;

fn bad_request(message: impl Into<String>) -> BackendError {
    BackendError::with_code(codes::MUTATION_BAD_REQUEST, message)
}

fn unsupported(message: impl Into<String>) -> BackendError {
    BackendError::with_code(codes::MUTATION_UNSUPPORTED, message)
}

/// A mutation after validation of the request (no network).
#[derive(Debug, PartialEq)]
pub(crate) struct Plan {
    pub keyspace: String,
    pub table: String,
    pub changes: Vec<SqlRowChange>,
    /// A `batch` request (its failures are reported by index).
    pub batch: bool,
}

impl Plan {
    pub(crate) fn parse(request: &MutationRequest, default_keyspace: Option<&str>) -> Result<Self, BackendError> {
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
        let table = request
            .object
            .clone()
            .filter(|table| !table.is_empty())
            .ok_or_else(|| bad_request("missing table (object)"))?;
        let keyspace = request
            .database
            .clone()
            .filter(|keyspace| !keyspace.is_empty())
            .or_else(|| default_keyspace.map(str::to_owned))
            .ok_or_else(|| bad_request("missing keyspace (database)"))?;
        for change in &changes {
            match change.op {
                SqlRowOp::Insert if change.values.is_empty() => {
                    return Err(bad_request("an insert needs values: at least the primary key"));
                }
                SqlRowOp::Update if change.key.is_empty() => return Err(bad_request("key is empty")),
                SqlRowOp::Update if change.values.is_empty() => {
                    return Err(bad_request("nothing to update: values is empty"));
                }
                SqlRowOp::Delete if change.key.is_empty() => return Err(bad_request("key is empty")),
                _ => {}
            }
        }
        Ok(Self {
            keyspace,
            table,
            changes,
            batch: request.kind == "batch",
        })
    }
}

/// The columns of the target table.
pub(crate) struct Table {
    pub keyspace: String,
    pub name: String,
    pub columns: Vec<Column>,
}

impl Table {
    fn column(&self, name: &str) -> Result<&Column, BackendError> {
        self.columns
            .iter()
            .find(|column| column.name == name)
            .ok_or_else(|| bad_request(format!("`{}` has no column `{name}`", self.name)))
    }

    /// The columns `values` names, in the table's column order (never the order of the JSON object, which depends on the
    /// `serde_json` features a build unifies in): the statement is the same for the same change.
    fn named(&self, values: &serde_json::Map<String, serde_json::Value>) -> Result<Vec<&Column>, BackendError> {
        let mut named = values.keys().map(|name| self.column(name)).collect::<Result<Vec<_>, _>>()?;
        named.sort_by_key(|column| self.columns.iter().position(|other| other.name == column.name));
        Ok(named)
    }

    fn key_columns(&self) -> impl Iterator<Item = &Column> {
        self.columns.iter().filter(|column| column.kind.is_key())
    }

    fn sql(&self) -> String {
        qualified(&self.keyspace, &self.name)
    }
}

/// One statement of a mutation and what it stands for.
#[derive(Debug, PartialEq)]
pub(crate) struct Stage {
    /// The request's change this statement writes (its index).
    pub change: usize,
    pub op: SqlRowOp,
    /// The key as a text that is the same for the same key: its literals, in key order.
    pub key: String,
    /// The read that tells whether the row is there.
    pub check: String,
    pub sql: String,
}

/// A static column holds one cell for the whole partition: writing it from a row's edit would
/// change every row of the partition (and an insert would overwrite the shared cell).
fn not_static(column: &Column) -> Result<(), BackendError> {
    if column.kind == Kind::Static {
        return Err(BackendError::with_code(
            codes::MUTATION_VALUE_NOT_EDITABLE,
            format!(
                "column `{}` is static: it is shared by every row of the partition, so it is read-only here; \
                 change it with a statement",
                column.name
            ),
        ));
    }
    Ok(())
}

/// `"k1" = <literal> AND "k2" = <literal>` over every key column, from the key of a change.
fn predicate(
    table: &Table,
    key: &serde_json::Map<String, serde_json::Value>,
) -> Result<(String, String), BackendError> {
    let names: Vec<&str> = table.key_columns().map(|column| column.name.as_str()).collect();
    let mut given: Vec<&str> = key.keys().map(String::as_str).collect();
    given.sort_unstable();
    let mut expected = names.clone();
    expected.sort_unstable();
    if given != expected {
        return Err(bad_request(format!(
            "the key must name every primary key column of `{}` and nothing else: ({})",
            table.name,
            names.join(", ")
        )));
    }
    let mut sql = String::new();
    let mut text = String::new();
    for (index, column) in table.key_columns().enumerate() {
        let literal = bind(&column.name, &column.ty, &key[&column.name], Role::Key)?;
        if index > 0 {
            sql.push_str(" AND ");
            text.push('\u{1}');
        }
        push_ident(&mut sql, &column.name);
        let _ = write!(sql, " = {literal}");
        text.push_str(&literal);
    }
    Ok((sql, text))
}

/// Validates `changes` against `table` and builds every statement; nothing is sent.
pub(crate) fn build_stages(changes: &[SqlRowChange], table: &Table) -> Result<Vec<Stage>, BackendError> {
    let first_key = table
        .key_columns()
        .next()
        .map(|column| column.name.clone())
        .ok_or_else(|| unsupported(format!("`{}` has no primary key columns", table.name)))?;
    let target = table.sql();
    let mut stages = Vec::with_capacity(changes.len());
    for (index, change) in changes.iter().enumerate() {
        let place = |error: BackendError| {
            BackendError::with_code(
                error.code.clone().unwrap_or_default(),
                if changes.len() > 1 {
                    format!("change {index}: {}", error.message)
                } else {
                    error.message.clone()
                },
            )
        };
        let stage = (|| {
            let (key_sql, key_text) = match change.op {
                SqlRowOp::Insert => {
                    // The key of an insert is its values of the key columns.
                    let mut key = serde_json::Map::new();
                    for column in table.key_columns() {
                        let value = change.values.get(&column.name).ok_or_else(|| {
                            bad_request(format!("an insert needs the primary key column `{}`", column.name))
                        })?;
                        key.insert(column.name.clone(), value.clone());
                    }
                    predicate(table, &key)?
                }
                SqlRowOp::Update | SqlRowOp::Delete => predicate(table, &change.key)?,
            };
            let mut check = String::from("SELECT ");
            push_ident(&mut check, &first_key);
            let _ = write!(check, " FROM {target} WHERE {key_sql} LIMIT 1");
            let sql = match change.op {
                SqlRowOp::Insert => {
                    let mut names = String::new();
                    let mut literals = String::new();
                    // The key columns first, in key order, then the others in the table's column order.
                    let mut ordered: Vec<&Column> = table.key_columns().collect();
                    ordered.extend(table.named(&change.values)?.into_iter().filter(|column| !column.kind.is_key()));
                    for column in ordered {
                        let value = &change.values[&column.name];
                        let key = column.kind.is_key();
                        // A null is not written (there is no cell to create), whatever the column:
                        // a null for a column that cannot be edited is not an edit.
                        if !key && value.is_null() {
                            continue;
                        }
                        not_static(column)?;
                        let literal = bind(&column.name, &column.ty, value, if key { Role::Key } else { Role::Write })?;
                        if !names.is_empty() {
                            names.push_str(", ");
                            literals.push_str(", ");
                        }
                        push_ident(&mut names, &column.name);
                        literals.push_str(&literal);
                    }
                    format!("INSERT INTO {target} ({names}) VALUES ({literals})")
                }
                SqlRowOp::Update => {
                    let mut set = String::new();
                    for column in table.named(&change.values)? {
                        let (name, value) = (&column.name, &change.values[&column.name]);
                        if column.kind.is_key() {
                            return Err(BackendError::with_code(
                                codes::MUTATION_INVALID_VALUE,
                                format!(
                                    "column `{name}` is part of the primary key and cannot be changed: delete the row and insert it again"
                                ),
                            ));
                        }
                        not_static(column)?;
                        let literal = bind(name, &column.ty, value, Role::Write)?;
                        if !set.is_empty() {
                            set.push_str(", ");
                        }
                        push_ident(&mut set, name);
                        let _ = write!(set, " = {literal}");
                    }
                    format!("UPDATE {target} SET {set} WHERE {key_sql}")
                }
                SqlRowOp::Delete => format!("DELETE FROM {target} WHERE {key_sql}"),
            };
            Ok::<_, BackendError>(Stage {
                change: index,
                op: change.op,
                key: key_text,
                check,
                sql,
            })
        })()
        .map_err(place)?;
        stages.push(stage);
    }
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
}

impl Stop {
    fn unsent() -> Self {
        Self {
            error: Area::Mutation.cancelled(),
            unknown: false,
            unsent: true,
        }
    }
}

/// The `mutation.partially_applied` answer: the request's change indexes, by outcome. The tail
/// is stable text the app parses: `applied: [..]; failed: [..]; unknown: [..]; not attempted: [..]`.
fn partial_error(table: &str, stop: &Stop, mut applied: Vec<usize>, here: usize, later: &[usize]) -> BackendError {
    let list = |indexes: &[usize]| {
        let mut sorted = indexes.to_vec();
        sorted.sort_unstable();
        sorted.iter().map(usize::to_string).collect::<Vec<_>>().join(", ")
    };
    applied.sort_unstable();
    // A stage that was never sent is not attempted, with the ones after it.
    let mut not_attempted: Vec<usize> = later.to_vec();
    let (mut failed, mut unknown): (Vec<usize>, Vec<usize>) = (Vec::new(), Vec::new());
    match (stop.unsent, stop.unknown) {
        (true, _) => not_attempted.insert(0, here),
        (false, true) => unknown.push(here),
        (false, false) => failed.push(here),
    }
    let what = if stop.unknown {
        "the outcome of change"
    } else {
        "change"
    };
    BackendError::with_code(
        codes::MUTATION_PARTIALLY_APPLIED,
        format!(
            "stopped at {what} {here} ({}). The Cassandra driver does not run a batch as one atomic write, \
             so the changes before are NOT rolled back from `{table}`. applied: [{}]; failed: [{}]; \
             unknown: [{}]; not attempted: [{}]",
            stop.error.message,
            list(&applied),
            list(&failed),
            list(&unknown),
            list(&not_attempted),
        ),
    )
}

/// The error of a single change that stopped.
fn single_error(table: &str, stop: Stop) -> BackendError {
    if stop.unknown && !stop.unsent {
        return BackendError::with_code(
            codes::MUTATION_COMMIT_UNKNOWN,
            format!(
                "the outcome of the change to `{table}` is unknown ({}): the server may have applied it; \
                 reload the table before trying again",
                stop.error.message
            ),
        );
    }
    stop.error
}

pub(crate) fn mutate(
    connection: &CassConnection,
    request: &MutationRequest,
    operation: &mut OperationGuard<'_>,
) -> Result<MutationOutcome, BackendError> {
    let plan = Plan::parse(request, connection.settings.keyspace.as_deref())?;
    connection.check_open(Area::Mutation)?;
    let guard = connection.lock(Area::Mutation)?;
    // `active` owns the state guard: the operation stops being active before the connection is released.
    let active = operation.activate(guard)?;
    let cancelled = || active.cancel_requested();
    let watch = connection.watch(active.operation_id(), &cancelled);
    RUNTIME.block_on(run(connection, &watch, &plan))
}

/// The server's own keyspaces are never edited from a grid.
fn keyspace_editable(keyspace: &str) -> Result<(), BackendError> {
    if schema::is_virtual(keyspace) {
        return Err(unsupported(format!("`{keyspace}` is a virtual keyspace: its tables are read-only")));
    }
    if schema::is_system(keyspace) {
        return Err(unsupported(format!("`{keyspace}` is a system keyspace: its tables are read-only")));
    }
    Ok(())
}

async fn load_table(connection: &CassConnection, watch: &Watch<'_>, plan: &Plan) -> Result<Table, BackendError> {
    let session = &connection.session;
    keyspace_editable(&plan.keyspace)?;
    let kind = match watch.wait(schema::kind_of(session, &plan.keyspace, &plan.table)).await {
        Waited::Done(Ok(kind)) => kind,
        Waited::Done(Err(error)) => return Err(error.into_backend(Area::Mutation)),
        Waited::Cancelled => return Err(Area::Mutation.cancelled()),
        Waited::TimedOut => return Err(timeout_before_write()),
    };
    match kind {
        None => {
            return Err(bad_request(format!(
                "`{}`.`{}` does not exist",
                plan.keyspace, plan.table
            )))
        }
        Some(Object::View) => {
            return Err(unsupported(format!(
                "`{}` is a materialized view: it is read-only, change its base table",
                plan.table
            )))
        }
        Some(Object::Table) => {}
    }
    let columns = match watch.wait(schema::columns(session, &plan.keyspace, &plan.table)).await {
        Waited::Done(Ok(columns)) => columns,
        Waited::Done(Err(error)) => return Err(error.into_backend(Area::Mutation)),
        Waited::Cancelled => return Err(Area::Mutation.cancelled()),
        Waited::TimedOut => return Err(timeout_before_write()),
    };
    Ok(Table {
        keyspace: plan.keyspace.clone(),
        name: plan.table.clone(),
        columns,
    })
}

fn timeout_before_write() -> BackendError {
    BackendError::with_code(
        "mutation.timeout",
        "the server did not answer in time; nothing was written",
    )
    .retryable()
}

/// Whether the row of `stage` is there, from one read.
async fn exists(connection: &CassConnection, watch: &Watch<'_>, stage: &Stage) -> Result<bool, BackendError> {
    match watch
        .wait(connection.session.query_unpaged(Statement::new(stage.check.clone()), &[]))
        .await
    {
        Waited::Done(Ok(result)) => {
            let rows = result
                .into_rows_result()
                .map_err(|error| BackendError::with_code(codes::MUTATION_FAILED, error.to_string()))?;
            Ok(rows.rows_num() > 0)
        }
        Waited::Done(Err(error)) => Err(failure(Area::Mutation, &error).error),
        Waited::Cancelled => Err(Area::Mutation.cancelled()),
        Waited::TimedOut => Err(timeout_before_write()),
    }
}

/// Checks every change against the table (see the module docs): nothing is written yet.
async fn validate(
    connection: &CassConnection,
    watch: &Watch<'_>,
    stages: &[Stage],
    batch: bool,
) -> Result<(), BackendError> {
    // What the changes before one in this request did to the keys: `Some(true)` there, `Some(false)` gone.
    let mut known: HashMap<&str, bool> = HashMap::new();
    for stage in stages {
        let present = match known.get(stage.key.as_str()) {
            Some(present) => *present,
            None => exists(connection, watch, stage).await?,
        };
        let place = |message: &str| {
            if batch {
                format!("change {}: {message}", stage.change)
            } else {
                message.to_owned()
            }
        };
        match (stage.op, present) {
            (SqlRowOp::Insert, true) => {
                return Err(BackendError::with_code(
                    codes::MUTATION_FAILED,
                    place("a row with this primary key already exists; the insert would overwrite it"),
                ))
            }
            (SqlRowOp::Update | SqlRowOp::Delete, false) => {
                return Err(BackendError::with_code(
                    codes::MUTATION_NO_ROWS_AFFECTED,
                    place("no row has this primary key"),
                ))
            }
            _ => {}
        }
        known.insert(&stage.key, stage.op != SqlRowOp::Delete);
    }
    Ok(())
}

/// Sends one write.
async fn write(connection: &CassConnection, watch: &Watch<'_>, stage: &Stage) -> Result<(), Stop> {
    if watch.cancelled() {
        return Err(Stop::unsent());
    }
    match watch
        .wait(connection.session.query_unpaged(Statement::new(stage.sql.clone()), &[]))
        .await
    {
        Waited::Done(Ok(_)) => Ok(()),
        Waited::Done(Err(error)) => {
            let failed = failure(Area::Mutation, &error);
            Err(Stop {
                error: failed.error,
                unknown: failed.unknown,
                unsent: false,
            })
        }
        // The statement went out and the wait ended: the write may be applied.
        Waited::Cancelled => Err(Stop {
            error: Area::Mutation.cancelled(),
            unknown: true,
            unsent: false,
        }),
        Waited::TimedOut => Err(Stop {
            error: BackendError::with_code("mutation.timeout", "the server did not answer in time").retryable(),
            unknown: true,
            unsent: false,
        }),
    }
}

async fn run(connection: &CassConnection, watch: &Watch<'_>, plan: &Plan) -> Result<MutationOutcome, BackendError> {
    if watch.cancelled() {
        return Err(Area::Mutation.cancelled());
    }
    // What stops before the first write has written nothing, and says so when the cause is the node.
    let before_writes = |mut error: BackendError| {
        if error.retryable {
            error.message.push_str("; nothing was written");
        }
        error
    };
    let table = load_table(connection, watch, plan).await.map_err(before_writes)?;
    let stages = build_stages(&plan.changes, &table)?;
    validate(connection, watch, &stages, plan.batch).await.map_err(before_writes)?;
    let mut applied: Vec<usize> = Vec::new();
    for (position, stage) in stages.iter().enumerate() {
        if let Err(stop) = write(connection, watch, stage).await {
            let later: Vec<usize> = stages[position + 1..].iter().map(|stage| stage.change).collect();
            // A first write the server refused (or a cancel before anything went out) is the plain error.
            if plan.batch && (!applied.is_empty() || stop.unknown) {
                return Err(partial_error(&plan.table, &stop, applied, stage.change, &later));
            }
            return Err(if plan.batch { stop.error } else { single_error(&plan.table, stop) });
        }
        applied.push(stage.change);
    }
    Ok(MutationOutcome::new(applied.len() as u64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Ty;
    use serde_json::{json, Value};

    fn column(name: &str, cql_type: &str, kind: Kind) -> Column {
        Column {
            name: name.into(),
            cql_type: cql_type.into(),
            ty: Ty::parse(cql_type),
            kind,
            ascending: true,
        }
    }

    fn items() -> Table {
        Table {
            keyspace: "My \"Shop\"".into(),
            name: "items".into(),
            columns: vec![
                column("tenant", "int", Kind::Partition),
                column("id", "bigint", Kind::Clustering),
                column("name", "text", Kind::Regular),
                column("qty", "int", Kind::Regular),
                column("tags", "set<text>", Kind::Regular),
                column("hits", "counter", Kind::Regular),
                column("total", "decimal", Kind::Static),
            ],
        }
    }

    fn change(op: &str, key: Value, values: Value) -> SqlRowChange {
        serde_json::from_value(json!({"op": op, "key": key, "values": values})).unwrap()
    }

    fn built(changes: Vec<SqlRowChange>) -> Result<Vec<Stage>, BackendError> {
        build_stages(&changes, &items())
    }

    fn code(error: BackendError) -> String {
        error.code.unwrap().into_owned()
    }

    #[test]
    fn an_insert_writes_the_key_first_and_leaves_nulls_out() {
        let stages = built(vec![change("insert", json!({}), json!({"qty": 3, "name": "it's", "id": "7", "tenant": 1, "note": null}))])
            .err()
            .map(code);
        // `note` is not a column.
        assert_eq!(stages.as_deref(), Some("mutation.bad_request"));
        let stages = built(vec![change("insert", json!({}), json!({"qty": 3, "name": "it's", "id": "7", "tenant": 1}))]).unwrap();
        assert_eq!(
            stages[0].sql,
            "INSERT INTO \"My \"\"Shop\"\"\".\"items\" (\"tenant\", \"id\", \"name\", \"qty\") VALUES (1, 7, 'it''s', 3)"
        );
        assert_eq!(
            stages[0].check,
            "SELECT \"tenant\" FROM \"My \"\"Shop\"\"\".\"items\" WHERE \"tenant\" = 1 AND \"id\" = 7 LIMIT 1"
        );
        assert_eq!(stages[0].key, "1\u{1}7");
        let stages = built(vec![change("insert", json!({}), json!({"tenant": 1, "id": 2, "name": null}))]).unwrap();
        assert_eq!(stages[0].sql, "INSERT INTO \"My \"\"Shop\"\"\".\"items\" (\"tenant\", \"id\") VALUES (1, 2)");
    }

    /// The statement follows the table's column order, not the order the JSON object holds its members in (which a build with
    /// `serde_json/preserve_order` unified in keeps as written).
    #[test]
    fn a_statement_does_not_depend_on_the_order_of_the_json_members() {
        let object = |members: &[(&str, Value)]| -> serde_json::Map<String, Value> {
            members.iter().map(|(name, value)| ((*name).to_owned(), value.clone())).collect()
        };
        let change = |op: &str, values: serde_json::Map<String, Value>| -> SqlRowChange {
            serde_json::from_value(json!({"op": op, "key": {"id": 7, "tenant": 1}, "values": values})).unwrap()
        };
        let forward = [("tenant", json!(1)), ("id", json!(7)), ("name", json!("a")), ("qty", json!(3))];
        let backward: Vec<_> = forward.iter().rev().cloned().collect();
        for op in ["insert", "update"] {
            let (values, reversed) = match op {
                "insert" => (object(&forward), object(&backward)),
                _ => (object(&forward[2..]), object(&backward[..2])),
            };
            let (one, other) = (built(vec![change(op, values)]).unwrap(), built(vec![change(op, reversed)]).unwrap());
            assert_eq!(one[0].sql, other[0].sql, "{op}");
            assert_eq!(one[0].check, other[0].check, "{op}");
        }
        let update = built(vec![change("update", object(&[("qty", json!(3)), ("name", json!("a"))]))]).unwrap();
        assert_eq!(
            update[0].sql,
            "UPDATE \"My \"\"Shop\"\"\".\"items\" SET \"name\" = 'a', \"qty\" = 3 WHERE \"tenant\" = 1 AND \"id\" = 7"
        );
    }

    #[test]
    fn a_null_for_a_column_that_cannot_be_edited_is_left_out_of_an_insert() {
        // The grid sends every column of a new row, the empty ones as null.
        let stages = built(vec![change(
            "insert",
            json!({}),
            json!({"tenant": 1, "id": 2, "qty": 3, "tags": null, "hits": null, "total": null}),
        )])
        .unwrap();
        assert_eq!(
            stages[0].sql,
            "INSERT INTO \"My \"\"Shop\"\"\".\"items\" (\"tenant\", \"id\", \"qty\") VALUES (1, 2, 3)"
        );
        // A value for one of them is still refused.
        let error = built(vec![change("insert", json!({}), json!({"tenant": 1, "id": 2, "tags": ["a"]}))]).err().unwrap();
        assert_eq!(code(error), "mutation.value_not_editable");
        // A null in the key is not an empty cell.
        let error = built(vec![change("insert", json!({}), json!({"tenant": 1, "id": null}))]).err().unwrap();
        assert_eq!(code(error), "mutation.invalid_value");
    }

    #[test]
    fn a_static_column_is_read_only() {
        for change in [
            change("insert", json!({}), json!({"tenant": 1, "id": 2, "total": "9.5"})),
            change("update", json!({"tenant": 1, "id": 2}), json!({"total": "9.5"})),
            change("update", json!({"tenant": 1, "id": 2}), json!({"qty": 1, "total": null})),
        ] {
            let error = built(vec![change]).err().unwrap();
            assert_eq!(code(error.clone()), "mutation.value_not_editable");
            assert!(error.message.contains("`total` is static"), "{}", error.message);
        }
        // The same insert without a value for it is fine.
        assert!(built(vec![change("insert", json!({}), json!({"tenant": 1, "id": 2, "total": null}))]).is_ok());
    }

    #[test]
    fn the_servers_own_keyspaces_are_not_edited() {
        for keyspace in ["system", "system_schema", "system_auth", "system_views", "system_virtual_schema"] {
            assert_eq!(code(keyspace_editable(keyspace).err().unwrap()), "mutation.unsupported", "{keyspace}");
        }
        for keyspace in ["shop", "My Space", "systematic"] {
            assert!(keyspace_editable(keyspace).is_ok(), "{keyspace}");
        }
    }

    #[test]
    fn an_update_and_a_delete_name_the_whole_key_and_nothing_else() {
        let stages = built(vec![
            change("update", json!({"id": 7, "tenant": 1}), json!({"name": "x", "qty": null})),
            change("delete", json!({"tenant": "1", "id": "7"}), json!({})),
        ])
        .unwrap();
        assert_eq!(
            stages[0].sql,
            "UPDATE \"My \"\"Shop\"\"\".\"items\" SET \"name\" = 'x', \"qty\" = null WHERE \"tenant\" = 1 AND \"id\" = 7"
        );
        assert_eq!(
            stages[1].sql,
            "DELETE FROM \"My \"\"Shop\"\"\".\"items\" WHERE \"tenant\" = 1 AND \"id\" = 7"
        );
        // The same key spelled two ways is the same key.
        assert_eq!(stages[0].key, stages[1].key);
        for key in [json!({"tenant": 1}), json!({"tenant": 1, "id": 7, "name": "x"}), json!({"tenant": 1, "name": "x"})] {
            let error = built(vec![change("delete", key, json!({}))]).err().unwrap();
            assert_eq!(code(error), "mutation.bad_request");
        }
        let error = built(vec![change("delete", json!({"tenant": 1, "id": null}), json!({}))]).err().unwrap();
        assert_eq!(code(error), "mutation.invalid_value");
    }

    #[test]
    fn what_cannot_be_written_is_refused_before_anything_is_sent() {
        // The primary key does not change.
        let error = built(vec![change("update", json!({"tenant": 1, "id": 7}), json!({"id": 8}))]).err().unwrap();
        assert_eq!(code(error.clone()), "mutation.invalid_value");
        assert!(error.message.contains("primary key"));
        // An insert without a key column.
        let error = built(vec![change("insert", json!({}), json!({"tenant": 1, "name": "x"}))]).err().unwrap();
        assert_eq!(code(error), "mutation.bad_request");
        // Types text cannot write back.
        for column in ["tags", "hits"] {
            let error = built(vec![change("update", json!({"tenant": 1, "id": 7}), json!({column: "x"}))]).err().unwrap();
            assert_eq!(code(error), "mutation.value_not_editable", "{column}");
        }
        // A value the column cannot hold.
        let error = built(vec![change("update", json!({"tenant": 1, "id": 7}), json!({"qty": "many"}))]).err().unwrap();
        assert_eq!(code(error), "mutation.invalid_value");
        // The failing change is named in a batch.
        let error = built(vec![
            change("delete", json!({"tenant": 1, "id": 1}), json!({})),
            change("delete", json!({"tenant": 1}), json!({})),
        ])
        .err()
        .unwrap();
        assert!(error.message.starts_with("change 1: "), "{}", error.message);
        // A table without a key is not one.
        let table = Table { columns: vec![], ..items() };
        assert_eq!(code(build_stages(&[change("insert", json!({}), json!({"a": 1}))], &table).err().unwrap()), "mutation.unsupported");
    }

    #[test]
    fn a_request_is_checked_before_the_table_is_read() {
        let request = |kind: &str, payload: Value| MutationRequest {
            operation_id: engine_driver_kit::api::OperationId(1),
            kind: kind.into(),
            database: Some("shop".into()),
            object: Some("items".into()),
            identity: Value::Null,
            payload,
        };
        let plan = Plan::parse(&request("insert", json!({"op": "insert", "values": {"tenant": 1}})), None).unwrap();
        assert_eq!((plan.keyspace.as_str(), plan.table.as_str(), plan.batch), ("shop", "items", false));
        let plan = Plan::parse(&request("batch", json!({"changes": [{"op": "delete", "key": {"tenant": 1}}]})), None).unwrap();
        assert!(plan.batch);
        for (kind, payload, expected) in [
            ("insert", json!({"op": "update", "key": {"a": 1}, "values": {"b": 1}}), "mutation.bad_request"),
            ("insert", json!({"op": "insert"}), "mutation.bad_request"),
            ("update", json!({"op": "update", "key": {"a": 1}}), "mutation.bad_request"),
            ("update", json!({"op": "update", "values": {"a": 1}}), "mutation.bad_request"),
            ("delete", json!({"op": "delete"}), "mutation.bad_request"),
            ("batch", json!({"changes": []}), "mutation.bad_request"),
            ("batch", json!("nope"), "mutation.bad_request"),
            ("truncate", json!({}), "mutation.unsupported"),
        ] {
            assert_eq!(code(Plan::parse(&request(kind, payload.clone()), None).err().unwrap()), expected, "{kind} {payload}");
        }
        let mut no_table = request("insert", json!({"op": "insert", "values": {"a": 1}}));
        no_table.object = None;
        assert_eq!(code(Plan::parse(&no_table, None).err().unwrap()), "mutation.bad_request");
        // The URI's keyspace stands in for a missing one.
        let mut no_keyspace = request("insert", json!({"op": "insert", "values": {"a": 1}}));
        no_keyspace.database = None;
        assert_eq!(code(Plan::parse(&no_keyspace, None).err().unwrap()), "mutation.bad_request");
        assert_eq!(Plan::parse(&no_keyspace, Some("home")).unwrap().keyspace, "home");
    }

    #[test]
    fn a_stopped_batch_lists_every_change_by_outcome() {
        let stop = |unknown: bool, unsent: bool| Stop {
            error: BackendError::new("boom"),
            unknown,
            unsent,
        };
        let message = |error: BackendError| error.message.split("applied: ").nth(1).unwrap().to_owned();
        let error = partial_error("t", &stop(false, false), vec![0, 1], 2, &[3, 4]);
        assert_eq!(error.code.as_deref(), Some("mutation.partially_applied"));
        assert_eq!(message(error), "[0, 1]; failed: [2]; unknown: []; not attempted: [3, 4]");
        let error = partial_error("t", &stop(true, false), vec![0], 1, &[2]);
        assert!(error.message.contains("the outcome of change 1"), "{}", error.message);
        assert_eq!(message(error), "[0]; failed: []; unknown: [1]; not attempted: [2]");
        let error = partial_error("t", &stop(false, true), vec![0], 1, &[2]);
        assert_eq!(message(error), "[0]; failed: []; unknown: []; not attempted: [1, 2]");
        // A single change whose write may have been applied is not a plain error.
        let error = single_error("t", stop(true, false));
        assert_eq!(error.code.as_deref(), Some("mutation.commit_unknown"));
        assert_eq!(single_error("t", Stop::unsent()).code.as_deref(), Some("mutation.cancelled"));
        assert_eq!(single_error("t", stop(false, false)).message, "boom");
    }
}
