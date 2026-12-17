//! Query execution under the shared SQL contract (`engine_driver_api::sql`).
//!
//! * `engine_driver_kit::sql::classify` (Trino lexer options) decides what the SQL is. Only a
//!   single pure read is pageable: a `SELECT`/`WITH`/`VALUES`/`TABLE` gets `OFFSET m ROWS LIMIT
//!   n+1` appended server-side when it has no `LIMIT`, `OFFSET` or `FETCH` of its own; anything
//!   else pageable (`SHOW`, `DESCRIBE`, `EXPLAIN`, a `SELECT` with its own `LIMIT`) is paged here
//!   by skipping rows as they arrive, and the query is cancelled on the server as soon as the
//!   rows that are needed are in. Anything else runs once: `offset > 0` is refused with
//!   `query.not_pageable`.
//! * `limit == 0` is the default page of 200 rows, pages are capped at 100 000 rows, and at most
//!   one page (+1 lookahead row) is ever held: rows past the window are skipped without being
//!   decoded. A reply larger than 512 MiB fails with `query.reply_too_large`.
//! * The protocol runs one statement per request: a script is split with the classifier and its
//!   statements run in order, in the connection's session (so `USE`, `SET SESSION`, `PREPARE` and
//!   `START TRANSACTION` carry over), each exactly once. The page is the LAST statement that
//!   returned a result set; a write's `updateCount` is its affected rows.
//! * Dangerous statements need `payload.confirmed == true` (`query.confirmation_required`,
//!   message = reason): the classifier's (`DROP`, `TRUNCATE`, `ALTER`, `GRANT`, `DELETE`/`UPDATE`
//!   without `WHERE`) plus `CALL`, `EXECUTE`, `DENY` and `CREATE OR REPLACE TABLE`.
//! * `payload.run_to_end == true` runs the one statement as written, reads it to its end and keeps
//!   at most `limit` rows.
//! * `SET SESSION AUTHORIZATION` and its `RESET` are refused (`query.unsupported`): the driver
//!   cannot switch the session's user, and running on as the original user would be wrong.
//! * `payload.read_only` is refused (`query.unsupported`): the driver cannot enforce it, and a
//!   promise it cannot keep is worse than none.
//! * The request's `database` is the catalog and `payload.schema` the schema the statements run
//!   in; without them, the session's.
//! * Column types come with the reply (see `types`); there is no `DESCRIBE` round trip.

use crate::http::{Area, Client, Cursor, HttpError, Inflight, Plane, SessionState};
use crate::sql::{extra_danger, scan, unsupported, with_limit};
use crate::types::{ColumnInfo, Decoder, Ty, Window};
use crate::{TrConnection, UserSession};
use arrow_array::RecordBatch;
use engine_driver_kit::api::sql::codes;
use engine_driver_kit::api::{PageColumn, PageFlags, QueryRequest};
use engine_driver_kit::sql::{classify, Classification, Keyword, SqlLexOptions};
use engine_driver_kit::{ActiveOperation, BackendError, OperationGuard, QueryOutput};
use std::cell::RefCell;
use std::sync::MutexGuard;

/// Rows of a page when the request says `limit: 0`.
const DEFAULT_PAGE_ROWS: u64 = 200;
/// No page is larger than this, whatever the request asks.
const MAX_PAGE_ROWS: u64 = 100_000;

/// The running operation together with the connection's user session.
pub(crate) type Active<'a, 'b> = ActiveOperation<'a, MutexGuard<'b, UserSession>>;

/// The page size a request's `limit` stands for.
pub(crate) fn page_rows(limit: u64) -> usize {
    let rows = match limit {
        0 => DEFAULT_PAGE_ROWS,
        limit => limit.min(MAX_PAGE_ROWS),
    };
    rows as usize
}

/// How the rows of one statement are cut into a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// A pageable read the server already cut with `OFFSET skip LIMIT take+1`.
    ServerPaged { take: usize },
    /// A pageable read paged here: skip `skip` rows, keep `take`, read one more.
    ClientPaged { skip: usize, take: usize },
    /// Anything else: keep the first `take` rows; there is never a next page.
    Once { take: usize },
}

impl Mode {
    fn skip(self) -> usize {
        match self {
            Self::ClientPaged { skip, .. } => skip,
            _ => 0,
        }
    }

    fn take(self) -> usize {
        match self {
            Self::ServerPaged { take } | Self::ClientPaged { take, .. } | Self::Once { take } => {
                take
            }
        }
    }

    fn pageable(self) -> bool {
        !matches!(self, Self::Once { .. })
    }

    /// The rows to keep, including the lookahead row of a pageable read.
    fn keep(self) -> usize {
        self.take().saturating_add(usize::from(self.pageable()))
    }

    fn window(self) -> Window {
        Window {
            skip: self.skip(),
            keep: self.keep(),
        }
    }
}

/// One statement ready to send.
struct Step {
    /// The text sent (paged if the server pages it).
    sql: String,
    mode: Mode,
    /// A read the server may be stopped in once the rows that are needed are in: stopping a write
    /// would lose it.
    stoppable: bool,
}

/// What one statement produced.
enum Outcome {
    Rows {
        batch: RecordBatch,
        columns: Vec<PageColumn>,
        truncated: bool,
    },
    Command {
        written_rows: u64,
    },
}

fn refused(code: &'static str, message: impl Into<String>) -> BackendError {
    BackendError::with_code(code, message)
}

/// The classifier's danger plus the Trino-only statements.
fn danger_of(sql: &str, classification: &Classification) -> Option<&'static str> {
    if let Some(danger) = classification.danger {
        return Some(danger.reason);
    }
    classification
        .statements
        .iter()
        .find_map(|statement| extra_danger(&sql[statement.range.clone()]))
}

/// Why a statement of the script cannot be run at all, if one cannot.
fn unsupported_statement(sql: &str, classification: &Classification) -> Option<&'static str> {
    classification
        .statements
        .iter()
        .find_map(|statement| unsupported(&sql[statement.range.clone()]))
}

fn plan(
    sql: &str,
    classification: &Classification,
    index: usize,
    offset: u64,
    take: usize,
    run_to_end: bool,
) -> Step {
    let statement = &classification.statements[index];
    let text = sql[statement.range.clone()].trim().to_owned();
    let reads = matches!(
        statement.keyword,
        Some(Keyword::Select | Keyword::With | Keyword::Values | Keyword::Table)
    );
    // `EXPLAIN ANALYZE` runs its statement, so only the reads that cannot write are stopped early.
    let stoppable = reads
        || matches!(
            statement.keyword,
            Some(Keyword::Show | Keyword::Describe)
        );
    if !classification.pageable || run_to_end {
        return Step {
            sql: text,
            mode: Mode::Once { take },
            stoppable: stoppable && !run_to_end,
        };
    }
    // SHOW, DESCRIBE and EXPLAIN have no LIMIT clause, a SELECT with its own
    // LIMIT/OFFSET/FETCH cannot take another one: skip here instead.
    if reads && scan(&text).accepts_limit() {
        return Step {
            sql: with_limit(&text, offset, take as u64),
            mode: Mode::ServerPaged { take },
            stoppable: false,
        };
    }
    Step {
        sql: text,
        mode: Mode::ClientPaged {
            skip: usize::try_from(offset).unwrap_or(usize::MAX),
            take,
        },
        stoppable,
    }
}

fn flag(request: &QueryRequest, name: &str) -> bool {
    request
        .payload
        .get(name)
        .and_then(serde_json::Value::as_bool)
        == Some(true)
}

/// Runs `request` on the connection and returns the page.
pub(crate) fn open_query(
    connection: &TrConnection,
    request: &QueryRequest,
    operation: &mut OperationGuard<'_>,
) -> Result<QueryOutput, BackendError> {
    let sql = parse_request(request)?;
    let classification = classify(sql, &SqlLexOptions::trino());
    if classification.is_empty() {
        return Err(refused("query.bad_request", "the SQL contains no statement"));
    }
    if flag(request, "read_only") {
        return Err(refused(
            "query.unsupported",
            "the Trino driver cannot run a statement read-only: not every connector enforces a read-only transaction",
        ));
    }
    if let Some(reason) = unsupported_statement(sql, &classification) {
        return Err(refused("query.unsupported", reason));
    }
    let run_to_end = flag(request, "run_to_end");
    if run_to_end && (classification.statements.len() != 1 || request.offset > 0) {
        return Err(refused(
            "query.bad_request",
            "run_to_end takes one statement and offset 0",
        ));
    }
    if let (Some(reason), false) = (danger_of(sql, &classification), flag(request, "confirmed")) {
        return Err(refused(codes::QUERY_CONFIRMATION_REQUIRED, reason));
    }
    if request.offset > 0 && !classification.pageable {
        return Err(refused(
            codes::QUERY_NOT_PAGEABLE,
            "only a single read (SELECT, WITH, SHOW, DESCRIBE, EXPLAIN) can be paged; \
             this statement runs once, at offset 0",
        ));
    }
    connection.check_open(Area::Query)?;
    let take = page_rows(request.limit);
    let guard = connection.lock(Area::Query)?;
    // `active` owns the session guard: the operation stops being active before the connection
    // is released.
    let active = operation.activate(guard)?;
    enter_context(&active, request);
    let mut rows: Option<Outcome> = None;
    let mut written = 0_u64;
    for index in 0..classification.statements.len() {
        if active.cancel_requested() {
            return Err(cancelled());
        }
        let step = plan(sql, &classification, index, request.offset, take, run_to_end);
        match run_statement(connection, &active, &step)? {
            outcome @ Outcome::Rows { .. } => rows = Some(outcome),
            Outcome::Command { written_rows } => written += written_rows,
        }
    }
    match rows {
        // A read that "succeeded" while a cancel was requested (the cancel raced the last page)
        // did not produce the rows the caller asked for.
        Some(_) if active.cancel_requested() => Err(cancelled()),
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
        _ => Ok(QueryOutput::command_complete(written, ())),
    }
}

/// The request's catalog and schema become the session's: the tab the statement came from is
/// where its unqualified names are looked up, and a `USE` in the script moves them on from there.
pub(crate) fn enter_context(active: &Active<'_, '_>, request: &QueryRequest) {
    let schema = request
        .payload
        .get("schema")
        .and_then(serde_json::Value::as_str)
        .filter(|schema| !schema.is_empty());
    let mut state = active.state.borrow_mut();
    match request.database.as_deref().filter(|catalog| !catalog.is_empty()) {
        Some(catalog) if state.catalog.as_deref() != Some(catalog) => {
            state.catalog = Some(catalog.to_owned());
            state.schema = schema.map(str::to_owned);
        }
        _ => {
            if let Some(schema) = schema {
                state.schema = Some(schema.to_owned());
            }
        }
    }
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

fn cancelled() -> BackendError {
    BackendError::with_code(codes::QUERY_CANCELLED, "operation cancelled")
}

/// Sends one statement and collects its page.
fn run_statement(
    connection: &TrConnection,
    active: &Active<'_, '_>,
    step: &Step,
) -> Result<Outcome, BackendError> {
    // Mark first, then look at the cancel flag: a cancel that arrives before the mark has set the
    // flag by now, one that arrives after finds the statement.
    let _mark = connection.inflight.begin(active.operation_id());
    if active.cancel_requested() {
        return Err(cancelled());
    }
    attempt(
        &connection.client,
        &connection.inflight,
        &active.state,
        &|| active.cancel_requested(),
        step,
    )
    .map_err(|error| {
        connection
            .abandoned(Area::Query)
            .unwrap_or_else(|| error.into_backend(Area::Query, active.cancel_requested()))
    })
}

fn protocol(reason: impl std::fmt::Display) -> HttpError {
    HttpError::Protocol(reason.to_string())
}

fn attempt(
    client: &Client,
    inflight: &Inflight,
    session: &RefCell<SessionState>,
    cancel_requested: &dyn Fn() -> bool,
    step: &Step,
) -> Result<Outcome, HttpError> {
    let state = session.borrow().clone();
    let mut cursor = Cursor::start(
        client,
        Plane::Query,
        &step.sql,
        &state,
        Some(session),
        Some(inflight),
    )?;
    let mut decoder: Option<Decoder> = None;
    loop {
        // The first reply is published (its `nextUri`) before the flag is read, so a cancel is
        // seen by one side or the other.
        if cancel_requested() {
            cursor.cancel();
            return Err(HttpError::cancelled());
        }
        if decoder.is_none() {
            if let Some(columns) = cursor.columns() {
                let columns = columns
                    .iter()
                    .map(|column| ColumnInfo {
                        name: column.name.clone(),
                        ty: Ty::parse(&column.ty),
                    })
                    .collect();
                decoder = Some(Decoder::new(columns, step.mode.window()));
            }
        }
        if let Some(data) = cursor.data() {
            let decoder = decoder
                .as_mut()
                .ok_or_else(|| protocol("the reply carries rows before it names the columns"))?;
            decoder.push(data).map_err(protocol)?;
            if step.stoppable && decoder.full() {
                // Everything that is needed is in: stop the query instead of reading the rest.
                cursor.cancel();
                break;
            }
        }
        if !cursor.advance()? {
            break;
        }
    }
    if let Some(update) = cursor.update() {
        return Ok(Outcome::Command {
            written_rows: update.count.unwrap_or(0),
        });
    }
    let Some(decoder) = decoder else {
        return Ok(Outcome::Command { written_rows: 0 });
    };
    let columns = columns_of(&decoder);
    let kept = decoder.kept();
    let take = step.mode.take();
    let batch = decoder.finish().map_err(protocol)?;
    Ok(Outcome::Rows {
        batch: batch.slice(0, kept.min(take)),
        columns,
        truncated: step.mode.pageable() && kept > take,
    })
}

fn columns_of(decoder: &Decoder) -> Vec<PageColumn> {
    decoder
        .columns()
        .iter()
        .enumerate()
        .map(|(index, column)| PageColumn {
            id: index.to_string(),
            name: column.name.clone(),
            data_type: column.ty.label(),
            nullable: true,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(sql: &str, offset: u64, take: usize) -> Step {
        let classification = classify(sql, &SqlLexOptions::trino());
        plan(sql, &classification, 0, offset, take, false)
    }

    #[test]
    fn page_sizes_default_and_cap() {
        assert_eq!(page_rows(0), 200);
        assert_eq!(page_rows(7), 7);
        assert_eq!(page_rows(100_000), 100_000);
        assert_eq!(page_rows(u64::MAX), 100_000);
    }

    #[test]
    fn a_plain_select_is_paged_by_the_server() {
        let planned = step("SELECT n FROM t ORDER BY n", 20, 10);
        assert_eq!(planned.sql, "SELECT n FROM t ORDER BY n\nOFFSET 20 ROWS LIMIT 11");
        assert_eq!(planned.mode, Mode::ServerPaged { take: 10 });
        let planned = step("WITH x AS (SELECT 1) SELECT * FROM x -- hi", 0, 5);
        assert_eq!(planned.sql, "WITH x AS (SELECT 1) SELECT * FROM x -- hi\nLIMIT 6");
        let planned = step("VALUES (1), (2)", 0, 5);
        assert_eq!(planned.mode, Mode::ServerPaged { take: 5 });
        // A server-paged read is left to finish: it ends by itself.
        assert!(!planned.stoppable);
    }

    #[test]
    fn reads_that_cannot_take_a_limit_are_paged_here() {
        for sql in [
            "SELECT * FROM t LIMIT 5",
            "SELECT * FROM t OFFSET 2 ROWS FETCH FIRST 5 ROWS ONLY",
            "SHOW CATALOGS",
            "DESCRIBE t",
            "EXPLAIN SELECT 1",
        ] {
            let planned = step(sql, 3, 10);
            assert_eq!(planned.sql, sql, "{sql}");
            assert_eq!(planned.mode, Mode::ClientPaged { skip: 3, take: 10 }, "{sql}");
        }
        assert!(step("SELECT * FROM t LIMIT 5", 0, 1).stoppable);
        assert!(step("SHOW TABLES", 0, 1).stoppable);
        // EXPLAIN does not run the statement, but ANALYZE does: stopping it is not the same.
        assert!(!step("EXPLAIN SELECT 1", 0, 1).stoppable);
    }

    #[test]
    fn writes_and_scripts_run_once_and_are_never_stopped_early() {
        let sql = "INSERT INTO t VALUES (1); SELECT 1";
        let classification = classify(sql, &SqlLexOptions::trino());
        let first = plan(sql, &classification, 0, 0, 7, false);
        assert_eq!(first.mode, Mode::Once { take: 7 });
        assert_eq!(first.sql, "INSERT INTO t VALUES (1)");
        assert!(!first.stoppable);
        let second = plan(sql, &classification, 1, 0, 7, false);
        assert_eq!((second.sql.as_str(), second.mode), ("SELECT 1", Mode::Once { take: 7 }));
        let delete = step("DELETE FROM t WHERE a = 1", 0, 1);
        assert_eq!(delete.mode, Mode::Once { take: 1 });
        assert!(!delete.stoppable);
        assert!(!step("EXPLAIN ANALYZE INSERT INTO t VALUES (1)", 0, 1).stoppable);
    }

    #[test]
    fn run_to_end_reads_a_statement_as_written_to_its_end() {
        let sql = "SELECT * FROM t";
        let classification = classify(sql, &SqlLexOptions::trino());
        let planned = plan(sql, &classification, 0, 0, 5, true);
        assert_eq!(planned.sql, sql);
        assert_eq!(planned.mode, Mode::Once { take: 5 });
        assert!(!planned.stoppable);
    }

    #[test]
    fn modes_know_which_rows_to_keep() {
        assert_eq!(Mode::ServerPaged { take: 10 }.window(), Window { skip: 0, keep: 11 });
        assert_eq!(Mode::ClientPaged { skip: 25, take: 10 }.window(), Window { skip: 25, keep: 11 });
        assert_eq!(Mode::Once { take: 10 }.window(), Window { skip: 0, keep: 10 });
    }

    #[test]
    fn dangerous_statements_include_the_trino_only_ones() {
        let options = SqlLexOptions::trino();
        let danger = |sql: &str| danger_of(sql, &classify(sql, &options));
        assert!(danger("DROP TABLE t").is_some());
        assert!(danger("ALTER TABLE t ADD COLUMN c integer").is_some());
        assert!(danger("DELETE FROM t").is_some());
        assert!(danger("CALL system.runtime.kill_query('x', 'y')").is_some());
        assert!(danger("SELECT 1; EXECUTE s").is_some());
        assert!(danger("DENY SELECT ON t TO u").is_some());
        assert!(danger("CREATE OR REPLACE TABLE t AS SELECT 1").is_some());
        assert_eq!(danger("CREATE TABLE t AS SELECT 1"), None);
        assert_eq!(danger("DELETE FROM t WHERE id = 1"), None);
        assert_eq!(danger("SELECT 'DROP TABLE t'"), None);
        assert_eq!(danger("PREPARE s FROM SELECT 1"), None);
    }

    #[test]
    fn a_read_that_fills_its_page_stops_the_query_on_the_server() {
        let (base, server) = crate::http::serve(vec![
            r#"{"id":"q","nextUri":"BASE/v1/statement/executing/q/x/1"}"#.into(),
            r#"{"id":"q","nextUri":"BASE/v1/statement/executing/q/x/2","columns":[{"name":"n","type":"integer"}],"data":[[1],[2],[3]]}"#.into(),
            "STATUS:204:".into(),
        ]);
        let client = crate::http::test_client_at(&base);
        let session = RefCell::new(SessionState::default());
        let inflight = Inflight::default();
        let planned = step("SHOW CATALOGS", 0, 2);
        assert!(planned.stoppable);
        let outcome = attempt(&client, &inflight, &session, &|| false, &planned).unwrap();
        let Outcome::Rows { batch, truncated, .. } = outcome else {
            panic!("expected rows")
        };
        // The page and its lookahead row; the rest of the result is not read.
        assert_eq!((batch.num_rows(), truncated), (2, true));
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests[2].starts_with("DELETE /v1/statement/executing/q/x/2"), "{}", requests[2]);
    }

    #[test]
    fn a_session_authorization_switch_is_refused_before_anything_runs() {
        let options = SqlLexOptions::trino();
        let refused = |sql: &str| unsupported_statement(sql, &classify(sql, &options));
        assert!(refused("SELECT 1; SET SESSION AUTHORIZATION bob").is_some_and(|reason| reason.contains("AUTHORIZATION")));
        assert!(refused("RESET SESSION AUTHORIZATION").is_some());
        assert_eq!(refused("SET SESSION query_max_run_time = '1m'; SELECT 1"), None);
    }

    #[test]
    fn requests_other_than_sql_are_refused() {
        let request = |kind: &str, payload: serde_json::Value| QueryRequest {
            kind: kind.into(),
            operation_id: engine_driver_kit::api::OperationId(1),
            database: None,
            object: None,
            offset: 0,
            limit: 0,
            payload,
        };
        let error = parse_request(&request("redis.key", serde_json::json!({"sql": "SELECT 1"}))).unwrap_err();
        assert_eq!(error.code.as_deref(), Some("query.unsupported"));
        let error = parse_request(&request("sql", serde_json::json!({"sql": "  "}))).unwrap_err();
        assert_eq!(error.code.as_deref(), Some("query.bad_request"));
        assert_eq!(
            parse_request(&request("sql", serde_json::json!({"sql": "SELECT 1"}))).unwrap(),
            "SELECT 1"
        );
    }
}
