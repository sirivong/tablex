//! Query execution under the shared SQL contract (`engine_driver_api::sql`).
//!
//! * `cql::split` (the kit's lexer with the CQL options, a `BEGIN BATCH ... APPLY BATCH` kept in
//!   one piece) decides what the text is. Only a single `SELECT` is pageable; anything else runs
//!   once, and `offset > 0` is refused with `query.not_pageable`.
//! * **Paging is the server's.** CQL has no `OFFSET`: a page is read with `page_size = rows still
//!   needed` and the paging state of the previous reply. The state a page leaves is kept (a few per
//!   connection, `Cursor`), so the next page continues where the last one stopped, and no row is
//!   read twice. A jump to another offset starts from the nearest kept state (or the start) and
//!   skips rows by counting them (`rows_num`), without decoding. One more row, read with a page of
//!   one, tells whether a next page exists (`truncated` is exact); the state the page keeps is the
//!   one before that row. A read is never re-run for a page: it is continued.
//! * `limit == 0` is the default page of 200 rows, pages are capped at 100 000 rows, and at most
//!   one page (+1 lookahead row) is ever decoded.
//! * A script runs its statements in order, each once; the page is the LAST statement that
//!   returned rows. `USE` is run on the session (`use_keyspace`, never as raw text: the session
//!   has several connections). The request's `database` is the keyspace the statements run in.
//! * Dangerous statements need `payload.confirmed == true` (`query.confirmation_required`,
//!   message = reason): the classifier's (`DROP`, `TRUNCATE`, `ALTER`, `GRANT`, `REVOKE`, `UPDATE`
//!   or `DELETE` without `WHERE`), `CREATE KEYSPACE` and `CREATE ROLE`, and a `DELETE` whose
//!   `WHERE` does not pin the whole primary key of its table, found in the keyspace the table names or
//!   the one a `USE` before it in the script set, and any `DELETE` whose table is not found (it
//!   removes a partition, or a column of every row in it); a batch is as dangerous as the statements in it.
//! * `payload.read_only == true` runs only `SELECT` and `DESCRIBE` statements, or one `USE` (not among
//!   others: it would move the keyspace of what follows): the lexer is exact
//!   about CQL statements, so a write is refused before anything is sent
//!   (`query.read_only_violation`).
//! * `payload.run_to_end == true` runs the one statement as written, reads it to its end and
//!   keeps at most `limit` rows.
//! * A write reports no affected rows (CQL says none): the page is a zero-column page with 0.

use crate::cql::{self, Kind, Script};
use crate::errors::{failure, Area, Failure};
use crate::schema;
use crate::types::{ColumnInfo, Decoder, Ty};
use crate::{CassConnection, UserState, Waited, Watch, RUNTIME};
use engine_driver_kit::api::sql::codes;
use engine_driver_kit::api::{PageColumn, PageFlags, QueryRequest};
use engine_driver_kit::{ActiveOperation, BackendError, OperationGuard, QueryOutput};
use scylla::response::query_result::QueryRowsResult;
use scylla::response::{PagingState, PagingStateResponse};
use scylla::statement::Statement;
use scylla::value::Row;
use std::cell::RefCell;
use std::sync::MutexGuard;

/// Rows of a page when the request says `limit: 0`.
const DEFAULT_PAGE_ROWS: u64 = 200;
/// No page is larger than this, whatever the request asks.
const MAX_PAGE_ROWS: u64 = 100_000;
/// Rows a skip asks the server for in one round trip.
const SKIP_CHUNK: u64 = 5000;
/// Pages kept per connection.
const MAX_CURSORS: usize = 8;
/// Consecutive empty pages that end a read (a server that keeps answering "more" with nothing).
const MAX_EMPTY_PAGES: usize = 1000;

/// Where a read left off: the next page of the same text in the same keyspace starts here.
pub(crate) struct Cursor {
    keyspace: Option<String>,
    cql: String,
    offset: u64,
    state: PagingState,
}

/// The running operation together with the connection's user state.
pub(crate) type Active<'a, 'b> = ActiveOperation<'a, MutexGuard<'b, RefCell<UserState>>>;

/// The page size a request's `limit` stands for.
pub(crate) fn page_rows(limit: u64) -> usize {
    let rows = match limit {
        0 => DEFAULT_PAGE_ROWS,
        limit => limit.min(MAX_PAGE_ROWS),
    };
    rows as usize
}

fn refused(code: &'static str, message: impl Into<String>) -> BackendError {
    BackendError::with_code(code, message)
}

fn flag(request: &QueryRequest, name: &str) -> bool {
    request.payload.get(name).and_then(serde_json::Value::as_bool) == Some(true)
}

fn parse_request(request: &QueryRequest) -> Result<&str, BackendError> {
    if request.kind != "sql" && request.kind != "sql_query" {
        return Err(refused("query.unsupported", "driver accepts kind=sql"));
    }
    let sql = request
        .payload
        .get("sql")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if sql.trim().is_empty() {
        return Err(refused("query.bad_request", "missing SQL payload"));
    }
    Ok(sql)
}

/// How one `SELECT` of the script is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// The one pageable read: rows `offset..offset + take`, with the lookahead.
    Paged { offset: u64 },
    /// `run_to_end`: every row is read, the first `take` kept.
    ToEnd,
    /// A read inside a script: the first `take` rows, never a next page.
    Once,
}

/// What one statement produced.
enum Outcome {
    Rows {
        batch: arrow_array::RecordBatch,
        columns: Vec<PageColumn>,
        truncated: bool,
    },
    Command,
}

/// Runs `request` on the connection and returns the page.
pub(crate) fn open_query(
    connection: &CassConnection,
    request: &QueryRequest,
    operation: &mut OperationGuard<'_>,
) -> Result<QueryOutput, BackendError> {
    let sql = parse_request(request)?;
    let script = cql::split(sql);
    if script.statements.is_empty() {
        return Err(refused("query.bad_request", "the SQL contains no statement"));
    }
    let run_to_end = flag(request, "run_to_end");
    if flag(request, "read_only") && !script.reads_only() {
        return Err(refused(
            codes::QUERY_READ_ONLY_VIOLATION,
            "a read-only execution takes SELECT, DESCRIBE and USE statements only",
        ));
    }
    if run_to_end && (script.statements.len() != 1 || request.offset > 0) {
        return Err(refused("query.bad_request", "run_to_end takes one statement and offset 0"));
    }
    if request.offset > 0 && !script.pageable() {
        return Err(refused(
            codes::QUERY_NOT_PAGEABLE,
            "only a single SELECT can be paged; this statement runs once, at offset 0",
        ));
    }
    connection.check_open(Area::Query)?;
    let take = page_rows(request.limit);
    let guard = connection.lock(Area::Query)?;
    // `active` owns the state guard: the operation stops being active before the connection is released.
    let active = operation.activate(guard)?;
    RUNTIME.block_on(run(connection, &active, request, sql, &script, run_to_end, take))
}

async fn run(
    connection: &CassConnection,
    active: &Active<'_, '_>,
    request: &QueryRequest,
    sql: &str,
    script: &Script,
    run_to_end: bool,
    take: usize,
) -> Result<QueryOutput, BackendError> {
    let cancelled = || active.cancel_requested();
    let watch = connection.watch(active.operation_id(), &cancelled);
    if watch.cancelled() {
        return Err(Area::Query.cancelled());
    }
    if let Some(keyspace) = request.database.as_deref().filter(|keyspace| !keyspace.is_empty()) {
        if active.borrow().keyspace.as_deref() != Some(keyspace) {
            use_keyspace(connection, &watch, active, keyspace).await?;
        }
    }
    if !flag(request, "confirmed") {
        if let Some(reason) = danger(connection, &watch, active, sql, script).await? {
            return Err(refused(codes::QUERY_CONFIRMATION_REQUIRED, reason));
        }
    }
    let mut rows: Option<Outcome> = None;
    for statement in &script.statements {
        if watch.cancelled() {
            return Err(Area::Query.cancelled());
        }
        // A `--` or `//` comment at the end needs its line break: CQL's comment token has none without.
        let text = format!("{}\n", sql[statement.range.clone()].trim());
        let text = text.as_str();
        let mode = if run_to_end {
            Mode::ToEnd
        } else if script.pageable() {
            Mode::Paged { offset: request.offset }
        } else {
            Mode::Once
        };
        let outcome = match &statement.kind {
            Kind::Use(Some(keyspace)) => {
                use_keyspace(connection, &watch, active, keyspace).await?;
                Outcome::Command
            }
            Kind::Select => read(connection, &watch, active, text, mode, take).await?,
            kind => execute(connection, &watch, text, take, *kind != Kind::Describe).await?,
        };
        if matches!(outcome, Outcome::Rows { .. }) {
            rows = Some(outcome);
        }
    }
    match rows {
        // A read that "succeeded" while a cancel was requested (the cancel raced the last page)
        // did not produce the rows the caller asked for.
        Some(_) if watch.cancelled() => Err(Area::Query.cancelled()),
        Some(Outcome::Rows {
            batch,
            columns,
            truncated,
        }) => Ok(QueryOutput {
            batch,
            columns,
            total_count: None,
            total_is_exact: false,
            flags: PageFlags {
                truncated,
                cancelled: false,
                read_only: true,
            },
            context: (),
        }),
        _ => Ok(QueryOutput::command_complete(0, ())),
    }
}

/// The statement that makes the session's keyspace `keyspace` (and remembers it).
async fn use_keyspace(
    connection: &CassConnection,
    watch: &Watch<'_>,
    active: &Active<'_, '_>,
    keyspace: &str,
) -> Result<(), BackendError> {
    match watch.wait(connection.session.use_keyspace(keyspace, true)).await {
        Waited::Done(Ok(())) => {
            active.borrow_mut().keyspace = Some(keyspace.to_owned());
            Ok(())
        }
        Waited::Done(Err(error)) => Err(BackendError::with_code("query.failed", error.to_string())),
        Waited::Cancelled => Err(Area::Query.cancelled()),
        Waited::TimedOut => Err(timed_out()),
    }
}

fn timed_out() -> BackendError {
    BackendError::with_code(
        "query.timeout",
        "the server did not answer in time; the statement may still run there",
    )
    .retryable()
}

/// The error of a statement that is not a plain read: when the node may have applied it
/// (`unknown`), asking again could apply it twice, so it is never `retryable`.
fn write_error(failed: Failure) -> BackendError {
    let mut error = failed.error;
    if failed.unknown {
        error.retryable = false;
    }
    error
}

fn write_timed_out() -> BackendError {
    let mut error = timed_out();
    error.retryable = false;
    error
}

/// Whether a `DELETE` pinning `pinned` removes more than one row of a table with `keys` as its
/// primary key. No key columns (the table is not there, or not readable) cannot be told: it is
/// asked about, never waved through.
fn removes_more_than_a_row(keys: &[&str], pinned: &[String]) -> bool {
    keys.is_empty() || !keys.iter().all(|key| pinned.iter().any(|name| name == key))
}

/// Why the script needs the user's confirmation, if it does.
async fn danger(
    connection: &CassConnection,
    watch: &Watch<'_>,
    active: &Active<'_, '_>,
    sql: &str,
    script: &Script,
) -> Result<Option<String>, BackendError> {
    if let Some(reason) = script.danger {
        return Ok(Some(reason.to_owned()));
    }
    for statement in &script.statements {
        for part in &statement.parts {
            if let Some(reason) = cql::extra_danger(&sql[part.clone()]) {
                return Ok(Some(reason.to_owned()));
            }
        }
    }
    let session = active.borrow().keyspace.clone();
    let targets = match cql::delete_targets(sql, script, session.as_deref()) {
        Ok(targets) => targets,
        Err(reason) => return Ok(Some(reason.to_owned())),
    };
    for (keyspace, scope) in targets {
        let Some(keyspace) = keyspace else {
            return Ok(Some(
                "this DELETE names no keyspace and the session has none: the driver cannot tell which table it removes from"
                    .to_owned(),
            ));
        };
        let columns = match watch.wait(schema::columns(&connection.session, &keyspace, &scope.table)).await {
            Waited::Done(Ok(columns)) => columns,
            Waited::Done(Err(error)) => return Err(error.into_backend(Area::Query)),
            Waited::Cancelled => return Err(Area::Query.cancelled()),
            Waited::TimedOut => return Err(timed_out()),
        };
        let keys: Vec<&str> = columns
            .iter()
            .filter(|column| column.kind.is_key())
            .map(|column| column.name.as_str())
            .collect();
        if removes_more_than_a_row(&keys, &scope.pinned) {
            return Ok(Some(
                "this DELETE does not name the whole primary key of its table (or the driver cannot find the table's key): it may remove a partition, a range of rows, or a column of many rows"
                    .to_owned(),
            ));
        }
    }
    Ok(None)
}

fn columns_of(rows: &QueryRowsResult) -> Vec<ColumnInfo> {
    rows.column_specs()
        .iter()
        .map(|spec| ColumnInfo {
            name: spec.name().to_owned(),
            ty: Ty::of(spec.typ()),
        })
        .collect()
}

/// Appends the rows of one reply to `decoder`, up to `room` of them; the number appended.
fn decode(decoder: &mut Decoder, rows: &QueryRowsResult, room: usize) -> Result<usize, BackendError> {
    let mut added = 0;
    for row in rows
        .rows::<Row>()
        .map_err(|error| BackendError::with_code("query.failed", error.to_string()))?
    {
        if added == room {
            break;
        }
        decoder.push(&row.map_err(|error| BackendError::with_code("query.failed", error.to_string()))?);
        added += 1;
    }
    Ok(added)
}

fn finish(decoder: Decoder, truncated: bool) -> Result<Outcome, BackendError> {
    let (batch, columns) = decoder
        .finish()
        .map_err(|message| BackendError::with_code("query.failed", message))?;
    Ok(Outcome::Rows {
        batch,
        columns,
        truncated,
    })
}

/// One page of `text` from `state`, `size` rows at most.
async fn page(
    connection: &CassConnection,
    watch: &Watch<'_>,
    text: &str,
    size: i32,
    state: PagingState,
) -> Result<(QueryRowsResult, PagingStateResponse), BackendError> {
    let statement = Statement::new(text).with_page_size(size);
    match watch
        .wait(connection.session.query_single_page(statement, &[], state))
        .await
    {
        Waited::Done(Ok((result, next))) => {
            let rows = result
                .into_rows_result()
                .map_err(|error| BackendError::with_code("query.failed", error.to_string()))?;
            Ok((rows, next))
        }
        Waited::Done(Err(error)) => Err(failure(Area::Query, &error).error),
        Waited::Cancelled => Err(Area::Query.cancelled()),
        Waited::TimedOut => Err(timed_out()),
    }
}

/// Reads one `SELECT` as `mode` says.
async fn read(
    connection: &CassConnection,
    watch: &Watch<'_>,
    active: &Active<'_, '_>,
    text: &str,
    mode: Mode,
    take: usize,
) -> Result<Outcome, BackendError> {
    let chunk = connection.settings.page_size.max(1);
    match mode {
        Mode::Once => {
            let (rows, _) = page(connection, watch, text, take.min(i32::MAX as usize) as i32, PagingState::start()).await?;
            let mut decoder = Decoder::new(columns_of(&rows), rows.rows_num().min(take));
            decode(&mut decoder, &rows, take)?;
            finish(decoder, false)
        }
        Mode::ToEnd => {
            let mut state = PagingState::start();
            let mut decoder: Option<Decoder> = None;
            loop {
                let (rows, next) = page(connection, watch, text, chunk, state).await?;
                let decoder = decoder.get_or_insert_with(|| Decoder::new(columns_of(&rows), take.min(chunk as usize)));
                let room = take.saturating_sub(decoder.rows());
                // What is past the page is counted, not decoded.
                decode(decoder, &rows, room)?;
                match next {
                    PagingStateResponse::HasMorePages { state: following } => state = following,
                    PagingStateResponse::NoMorePages => break,
                }
            }
            finish(decoder.expect("a read has a first page"), false)
        }
        Mode::Paged { offset } => read_window(connection, watch, active, text, offset, take, chunk).await,
    }
}

/// The kept state nearest before `offset` for this text, taken out of the cache.
fn take_cursor(active: &Active<'_, '_>, text: &str, offset: u64) -> (u64, PagingState) {
    let mut user = active.borrow_mut();
    let keyspace = user.keyspace.clone();
    let best = user
        .cursors
        .iter()
        .enumerate()
        .filter(|(_, cursor)| cursor.keyspace == keyspace && cursor.cql == text && cursor.offset <= offset)
        .max_by_key(|(_, cursor)| cursor.offset)
        .map(|(index, _)| index);
    match best {
        Some(index) => {
            let cursor = user.cursors.remove(index);
            (cursor.offset, cursor.state)
        }
        None => (0, PagingState::start()),
    }
}

fn keep_cursor(active: &Active<'_, '_>, text: &str, offset: u64, state: PagingState) {
    let mut user = active.borrow_mut();
    let keyspace = user.keyspace.clone();
    user.cursors.retain(|cursor| !(cursor.keyspace == keyspace && cursor.cql == text));
    if user.cursors.len() == MAX_CURSORS {
        user.cursors.remove(0);
    }
    user.cursors.push(Cursor {
        keyspace,
        cql: text.to_owned(),
        offset,
        state,
    });
}

/// Rows `offset..offset + take` of `text`, and whether a row follows them.
async fn read_window(
    connection: &CassConnection,
    watch: &Watch<'_>,
    active: &Active<'_, '_>,
    text: &str,
    offset: u64,
    take: usize,
    chunk: i32,
) -> Result<Outcome, BackendError> {
    let (position, mut state) = take_cursor(active, text, offset);
    let mut skip = offset - position;
    let mut columns: Option<Vec<ColumnInfo>> = None;
    let mut more = true;
    let mut empty = 0;
    while skip > 0 && more {
        let size = skip.min(SKIP_CHUNK) as i32;
        let (rows, next) = page(connection, watch, text, size, state.clone()).await?;
        columns.get_or_insert_with(|| columns_of(&rows));
        let got = rows.rows_num() as u64;
        skip = skip.saturating_sub(got);
        empty = if got == 0 { empty + 1 } else { 0 };
        match next {
            PagingStateResponse::HasMorePages { state: following } if empty < MAX_EMPTY_PAGES => state = following,
            _ => more = false,
        }
    }
    // Past the end: nothing to show (and no way to know the columns without a read: one row).
    if skip > 0 {
        let columns = match columns {
            Some(columns) => columns,
            None => columns_of(&page(connection, watch, text, 1, PagingState::start()).await?.0),
        };
        return finish(Decoder::new(columns, 0), false);
    }
    let mut decoder: Option<Decoder> = columns.map(|columns| Decoder::new(columns, take.min(chunk as usize)));
    let mut got = 0;
    let mut empty = 0;
    while more && got < take {
        let size = (take - got).min(chunk as usize) as i32;
        let (rows, next) = page(connection, watch, text, size, state.clone()).await?;
        let decoder = decoder.get_or_insert_with(|| Decoder::new(columns_of(&rows), take.min(chunk as usize)));
        let added = decode(decoder, &rows, take - got)?;
        got += added;
        empty = if added == 0 { empty + 1 } else { 0 };
        match next {
            PagingStateResponse::HasMorePages { state: following } if empty < MAX_EMPTY_PAGES => state = following,
            _ => more = false,
        }
    }
    // The decoder exists: the first loop turn, or the skip, read a page (`take >= 1`).
    let decoder = decoder.unwrap_or_else(|| Decoder::new(Vec::new(), 0));
    // One more row, from the state after the page, tells whether a next page exists; the state
    // kept for it is the one the lookahead started from.
    let mut truncated = false;
    if more && got == take {
        let mut probe = state.clone();
        let mut empty = 0;
        loop {
            let (rows, next) = page(connection, watch, text, 1, probe).await?;
            if rows.rows_num() > 0 {
                truncated = true;
                break;
            }
            empty += 1;
            match next {
                PagingStateResponse::HasMorePages { state: following } if empty < MAX_EMPTY_PAGES => probe = following,
                _ => break,
            }
        }
    }
    if truncated {
        keep_cursor(active, text, offset + take as u64, state);
    }
    finish(decoder, truncated)
}

/// Runs a statement that is not a `SELECT` once; rows it returns (a conditional write's
/// `[applied]`, `LIST ROLES`, `DESCRIBE`) are the page.
async fn execute(
    connection: &CassConnection,
    watch: &Watch<'_>,
    text: &str,
    take: usize,
    write: bool,
) -> Result<Outcome, BackendError> {
    match watch
        .wait(connection.session.query_unpaged(Statement::new(text), &[]))
        .await
    {
        Waited::Done(Ok(result)) => {
            if !result.is_rows() {
                return Ok(Outcome::Command);
            }
            let rows = result
                .into_rows_result()
                .map_err(|error| BackendError::with_code("query.failed", error.to_string()))?;
            let mut decoder = Decoder::new(columns_of(&rows), rows.rows_num().min(take));
            decode(&mut decoder, &rows, take)?;
            finish(decoder, false)
        }
        Waited::Done(Err(error)) => {
            let failed = failure(Area::Query, &error);
            Err(if write { write_error(failed) } else { failed.error })
        }
        // The statement was sent: CQL has no way to take it back, so a write may have been applied.
        Waited::Cancelled => Err(BackendError::with_code(
            codes::QUERY_CANCELLED,
            "operation cancelled; the statement had been sent and the server may still apply it",
        )),
        Waited::TimedOut => Err(if write { write_timed_out() } else { timed_out() }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_write_that_may_have_been_applied_is_not_retryable() {
        let timeout = || failure(Area::Query, &scylla::errors::ExecutionError::RequestTimeout(std::time::Duration::from_secs(1)));
        // A read that timed out is asked again freely; a write is not.
        assert!(timeout().error.retryable);
        let error = write_error(timeout());
        assert_eq!(error.code.as_deref(), Some("query.timeout"));
        assert!(!error.retryable);
        assert!(!write_timed_out().retryable && timed_out().retryable);
        assert_eq!(write_timed_out().code.as_deref(), Some("query.timeout"));
        // A refusal that applied nothing keeps what it was.
        let unavailable = failure(Area::Query, &scylla::errors::ExecutionError::EmptyPlan);
        assert!(!unavailable.unknown && write_error(unavailable).retryable);
    }

    #[test]
    fn a_delete_that_does_not_pin_every_key_column_asks_first() {
        let pinned = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect::<Vec<_>>();
        assert!(!removes_more_than_a_row(&["a", "b"], &pinned(&["b", "a"])));
        assert!(!removes_more_than_a_row(&["a"], &pinned(&["a", "x"])));
        assert!(removes_more_than_a_row(&["a", "b"], &pinned(&["a"])));
        assert!(removes_more_than_a_row(&["a"], &pinned(&[])));
        // No key columns found (an unknown table, or one the driver cannot read): never waved through.
        assert!(removes_more_than_a_row(&[], &pinned(&["a"])));
        assert!(removes_more_than_a_row(&[], &pinned(&[])));
    }

    #[test]
    fn pages_default_and_cap() {
        assert_eq!(page_rows(0), 200);
        assert_eq!(page_rows(50), 50);
        assert_eq!(page_rows(1_000_000), 100_000);
    }

    #[test]
    fn a_request_is_read_from_its_payload() {
        let request = |kind: &str, payload: serde_json::Value| QueryRequest {
            kind: kind.into(),
            operation_id: engine_driver_kit::api::OperationId(1),
            database: None,
            object: None,
            payload,
            offset: 0,
            limit: 0,
        };
        assert_eq!(parse_request(&request("sql", serde_json::json!({"sql": "SELECT 1"}))).unwrap(), "SELECT 1");
        assert_eq!(parse_request(&request("sql_query", serde_json::json!({"sql": "SELECT 1"}))).unwrap(), "SELECT 1");
        let error = parse_request(&request("mongo", serde_json::json!({"sql": "SELECT 1"}))).err().unwrap();
        assert_eq!(error.code.as_deref(), Some("query.unsupported"));
        let error = parse_request(&request("sql", serde_json::json!({"sql": "  "}))).err().unwrap();
        assert_eq!(error.code.as_deref(), Some("query.bad_request"));
        assert!(flag(&request("sql", serde_json::json!({"confirmed": true})), "confirmed"));
        assert!(!flag(&request("sql", serde_json::json!({"confirmed": "yes"})), "confirmed"));
    }
}
