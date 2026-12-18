//! Query execution under the shared SQL contract (`engine_driver_api::sql`), for two kinds of
//! text: SQL, and console requests (see `console`).
//!
//! * **SQL** goes to the server's own SQL endpoint (see `sql`), one statement per request. Those
//!   endpoints are read-only (`SELECT`, `SHOW`, `DESCRIBE`), so a SQL statement cannot write, and
//!   `payload.read_only` is enforced by `engine_driver_kit::sql::Classification::read_only_refusal`
//!   on top (OpenSearch's legacy SQL has a `DELETE`). A pure read is pageable: the server has no
//!   `OFFSET`, so the first `offset + limit + 1` rows are read and the first `offset` skipped (a
//!   deep page costs as much as the rows before it), and the cursor is closed as soon as they are
//!   in. Anything else runs once: `offset > 0` is refused with `query.not_pageable`.
//! * **A console request** is one REST call. A read is pageable: an unconstrained `_search` gets
//!   `from` and `size` of the page (the server's `index.max_result_window`, 10 000 rows, is the
//!   deepest it reaches), any other read is read whole and skipped here. A write runs once,
//!   needs `payload.confirmed` and is refused by `payload.read_only`: the allow-list is in
//!   `console`.
//! * `limit == 0` is the default page of 200 rows, pages are capped at 100 000 rows, and at most
//!   one page (+1 lookahead row) is ever held. A reply larger than 512 MiB fails with
//!   `query.reply_too_large`.
//! * `payload.run_to_end == true` runs the one statement as written (a `_search` is not given a
//!   window) and keeps at most `limit` rows.
//! * Cancel: the requests of an operation carry an `X-Opaque-Id`; a cancel finds the tasks with it
//!   and cancels them on the server. See `http`.
//! * Column types come with an SQL reply; a console reply's are taken from its values (see
//!   `types`). A `_search` page remembers where `_id` and `_index` are, so `inspect_row` can give
//!   the row's identity and the app can edit it.

use crate::console::{table_of, Console, NOT_A_READ};
use crate::http::{Area, Client, HttpError, Plane, Req};
use crate::sql;
use crate::types::{build, infer, Column};
use crate::EsConnection;
use engine_driver_kit::api::sql::codes;
use engine_driver_kit::api::{PageColumn, PageFlags, QueryRequest};
use engine_driver_kit::sql::{classify, SqlLexOptions};
use engine_driver_kit::{BackendError, OperationGuard, QueryOutput};
use serde_json::Value;

/// Rows of a page when the request says `limit: 0`.
const DEFAULT_PAGE_ROWS: u64 = 200;
/// No page is larger than this, whatever the request asks.
const MAX_PAGE_ROWS: u64 = 100_000;

/// What a `_search` page remembers: where the identity of a row is and which columns can be
/// edited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PageSource {
    pub id: usize,
    pub index: usize,
    pub editable: Vec<bool>,
}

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
pub(crate) enum Mode {
    /// A read the server cuts to the page (`from`, `size`): keep `take`, read one more.
    ServerPaged { from: u64, take: usize },
    /// A pageable read paged here: skip `skip` rows, keep `take`, read one more.
    ClientPaged { skip: usize, take: usize },
    /// Anything else: keep the first `take` rows; there is never a next page.
    Once { take: usize },
}

impl Mode {
    pub(crate) fn skip(self) -> usize {
        match self {
            Self::ClientPaged { skip, .. } => skip,
            _ => 0,
        }
    }

    pub(crate) fn take(self) -> usize {
        match self {
            Self::ServerPaged { take, .. } | Self::ClientPaged { take, .. } | Self::Once { take } => take,
        }
    }

    pub(crate) fn pageable(self) -> bool {
        !matches!(self, Self::Once { .. })
    }

    /// The rows kept after the skipped ones: the page and the lookahead row of a pageable read.
    pub(crate) fn keep(self) -> usize {
        self.take().saturating_add(usize::from(self.pageable()))
    }
}

fn refused(code: &'static str, message: impl Into<String>) -> BackendError {
    BackendError::with_code(code, message)
}

fn cancelled() -> BackendError {
    BackendError::with_code(codes::QUERY_CANCELLED, "operation cancelled")
}

fn flag(request: &QueryRequest, name: &str) -> bool {
    request
        .payload
        .get(name)
        .and_then(Value::as_bool)
        == Some(true)
}

fn parse_request(request: &QueryRequest) -> Result<&str, BackendError> {
    if request.kind != "sql" && request.kind != "sql_query" {
        return Err(refused("query.unsupported", "driver accepts kind=sql"));
    }
    let sql = request
        .payload
        .get("sql")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if sql.trim().is_empty() {
        return Err(refused("query.bad_request", "missing SQL payload"));
    }
    Ok(sql)
}

/// What a request will run, decided before anything is sent.
enum Plan {
    Sql { text: String, mode: Mode },
    Console { request: Console, mode: Mode },
}

fn plan_sql(text: &str, request: &QueryRequest) -> Result<Plan, BackendError> {
    let classification = classify(text, &SqlLexOptions::elasticsearch());
    if classification.is_empty() {
        return Err(refused("query.bad_request", "the SQL contains no statement"));
    }
    if classification.statements.len() > 1 {
        return Err(refused(
            "query.unsupported",
            "the server runs one SQL statement per request: run them one by one",
        ));
    }
    if flag(request, "read_only") {
        if let Some(refusal) = classification.read_only_refusal() {
            return Err(refusal.into());
        }
    }
    if let (Some(danger), false) = (classification.danger, flag(request, "confirmed")) {
        return Err(refused(codes::QUERY_CONFIRMATION_REQUIRED, danger.reason));
    }
    let run_to_end = flag(request, "run_to_end");
    if run_to_end && request.offset > 0 {
        return Err(refused("query.bad_request", "run_to_end takes offset 0"));
    }
    if request.offset > 0 && !classification.pageable {
        return Err(refused(
            codes::QUERY_NOT_PAGEABLE,
            "only a single read (SELECT, SHOW, DESCRIBE) can be paged; this statement runs once, at offset 0",
        ));
    }
    let take = page_rows(request.limit);
    let mode = if classification.pageable && !run_to_end {
        Mode::ClientPaged {
            skip: usize::try_from(request.offset).unwrap_or(usize::MAX),
            take,
        }
    } else {
        Mode::Once { take }
    };
    let statement = &classification.statements[0];
    Ok(Plan::Sql {
        text: text[statement.range.clone()].trim().to_owned(),
        mode,
    })
}

fn plan_console(text: &str, request: &QueryRequest) -> Result<Plan, BackendError> {
    let console = Console::parse(text).map_err(|reason| refused("query.bad_request", reason))?;
    let reads = console.is_read();
    if flag(request, "read_only") && !reads {
        return Err(refused(codes::QUERY_READ_ONLY_VIOLATION, NOT_A_READ));
    }
    if let (Some(reason), false) = (console.danger(), flag(request, "confirmed")) {
        return Err(refused(codes::QUERY_CONFIRMATION_REQUIRED, reason));
    }
    let run_to_end = flag(request, "run_to_end");
    if run_to_end && request.offset > 0 {
        return Err(refused("query.bad_request", "run_to_end takes offset 0"));
    }
    if request.offset > 0 && !reads {
        return Err(refused(
            codes::QUERY_NOT_PAGEABLE,
            "only a read can be paged; this request runs once, at offset 0",
        ));
    }
    let take = page_rows(request.limit);
    let mode = match (reads, run_to_end) {
        (false, _) | (_, true) => Mode::Once { take },
        (true, false) if console.server_pageable() => Mode::ServerPaged { from: request.offset, take },
        (true, false) => Mode::ClientPaged {
            skip: usize::try_from(request.offset).unwrap_or(usize::MAX),
            take,
        },
    };
    Ok(Plan::Console { request: console, mode })
}

/// Runs `request` on the connection and returns the page.
pub(crate) fn open_query(
    connection: &EsConnection,
    request: &QueryRequest,
    operation: &mut OperationGuard<'_>,
) -> Result<QueryOutput<Option<PageSource>>, BackendError> {
    let text = parse_request(request)?;
    let plan = if crate::console::looks_like_console(text) {
        plan_console(text, request)?
    } else {
        plan_sql(text, request)?
    };
    connection.check_open(Area::Query)?;
    let guard = connection.lock(Area::Query)?;
    // `active` owns the session guard: the operation stops being active before the connection
    // is released.
    let active = operation.activate(guard)?;
    // Mark first, then look at the cancel flag: a cancel that arrives before the mark has set the
    // flag by now, one that arrives after finds the operation.
    let (_mark, opaque) = connection
        .inflight
        .begin(active.operation_id(), connection.client.nonce);
    if active.cancel_requested() {
        return Err(cancelled());
    }
    let cancel_requested = || active.cancel_requested();
    let outcome = match &plan {
        Plan::Sql { text, mode } => run_sql(&connection.client, &opaque, text, *mode, &cancel_requested),
        Plan::Console { request, mode } => {
            run_console(&connection.client, &opaque, request, *mode, &cancel_requested)
        }
    };
    let (columns, rows, mode, source, capped) = outcome.map_err(|error| {
        connection.abandoned(Area::Query).unwrap_or_else(|| {
            if active.cancel_requested() {
                cancelled()
            } else {
                error.into_backend(Area::Query, false)
            }
        })
    })?;
    // A read that "succeeded" while a cancel was requested (the cancel raced the last page) did
    // not produce the rows the caller asked for.
    if active.cancel_requested() {
        return Err(cancelled());
    }
    finish(columns, rows, mode, source, capped)
}

fn finish(
    columns: Vec<Column>,
    mut rows: Vec<Vec<Value>>,
    mode: Mode,
    source: Option<PageSource>,
    capped: bool,
) -> Result<QueryOutput<Option<PageSource>>, BackendError> {
    if columns.is_empty() {
        return Ok(QueryOutput::command_complete(0, None));
    }
    // The rows are the window already (skipped ones are gone): the lookahead row decides
    // `truncated` and goes too.
    let take = mode.take();
    // `capped`: the server cut the reply at its size limit; the rows after it cannot be had.
    let truncated = (mode.pageable() && rows.len() > take) || capped;
    rows.truncate(take);
    let (batch, columns) = build(columns, &rows)
        .map_err(|reason| BackendError::with_code("query.failed", reason))?;
    Ok(QueryOutput {
        batch,
        columns: columns
            .iter()
            .enumerate()
            .map(|(index, column)| PageColumn {
                id: index.to_string(),
                name: column.name.clone(),
                data_type: column.label(),
                nullable: true,
            })
            .collect(),
        total_count: None,
        total_is_exact: false,
        flags: PageFlags {
            truncated,
            cancelled: false,
            read_only: true,
        },
        context: source,
    })
}

type Outcome = (Vec<Column>, Vec<Vec<Value>>, Mode, Option<PageSource>, bool);

fn run_sql(
    client: &Client,
    opaque: &str,
    text: &str,
    mode: Mode,
    cancelled: &dyn Fn() -> bool,
) -> Result<Outcome, HttpError> {
    let (columns, rows, _more, capped) = sql::rows(client, opaque, text, mode.skip(), mode.keep(), cancelled)?;
    Ok((columns, rows, mode, None, capped))
}

fn run_console(
    client: &Client,
    opaque: &str,
    console: &Console,
    mode: Mode,
    cancelled: &dyn Fn() -> bool,
) -> Result<Outcome, HttpError> {
    let paged = match mode {
        Mode::ServerPaged { from, take } => Some(console.paged_body(from, take as u64 + 1)),
        _ => None,
    };
    let body = console.body_bytes(paged.as_ref());
    let text = client.call(
        Plane::Query,
        &console.method,
        &console.target(),
        Req {
            body: body.as_deref(),
            ndjson: console.ndjson,
            opaque: Some(opaque),
        },
    )?;
    if cancelled() {
        return Err(HttpError::Cancelled);
    }
    let mut table = table_of(&text);
    // A read the server did not cut is cut here: the skipped rows go, one page and its lookahead stay.
    table.rows.drain(..mode.skip().min(table.rows.len()));
    table.rows.truncate(mode.keep());
    let columns = infer(&table.names, &table.rows);
    // The rows of a `_search` carry their identity: `_id` and `_index` lead the columns.
    let source = (console.is_read()
        && console.segments.last().map(String::as_str) == Some("_search")
        && table.names.starts_with(&["_id".to_owned(), "_index".to_owned()]))
    .then(|| {
        // What can be edited is what the mapping says is one scalar field of the one index the
        // request names; with several indices (or none named) nothing is.
        let fields = console
            .segments
            .first()
            .and_then(|index| crate::mapping::load(client, index).ok().flatten())
            .unwrap_or_default();
        PageSource {
            id: 0,
            index: 1,
            editable: columns
                .iter()
                .map(|column| fields.iter().any(|field| field.name == column.name && field.is_editable()))
                .collect(),
        }
    });
    Ok((columns, table.rows, mode, source, false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine_driver_kit::api::OperationId;
    use serde_json::json;

    fn request(offset: u64, limit: u64, payload: Value) -> QueryRequest {
        QueryRequest {
            kind: "sql".into(),
            operation_id: OperationId(1),
            database: None,
            object: None,
            offset,
            limit,
            payload,
        }
    }

    fn sql_mode(text: &str, offset: u64, extra: Value) -> Result<Mode, BackendError> {
        let mut payload = json!({"sql": text});
        payload.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        match plan_sql(text, &request(offset, 10, payload))? {
            Plan::Sql { mode, .. } => Ok(mode),
            Plan::Console { .. } => unreachable!(),
        }
    }

    fn console_mode(text: &str, offset: u64, extra: Value) -> Result<Mode, BackendError> {
        let mut payload = json!({"sql": text});
        payload.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        match plan_console(text, &request(offset, 10, payload))? {
            Plan::Console { mode, .. } => Ok(mode),
            Plan::Sql { .. } => unreachable!(),
        }
    }

    fn code(result: Result<Mode, BackendError>) -> String {
        result.expect_err("a refusal").code.unwrap().into_owned()
    }

    #[test]
    fn page_sizes_default_and_cap() {
        assert_eq!(page_rows(0), 200);
        assert_eq!(page_rows(7), 7);
        assert_eq!(page_rows(100_000), 100_000);
        assert_eq!(page_rows(u64::MAX), 100_000);
    }

    #[test]
    fn modes_know_how_many_rows_to_keep() {
        assert_eq!(Mode::ClientPaged { skip: 25, take: 10 }.keep(), 11);
        assert_eq!(Mode::ServerPaged { from: 25, take: 10 }.keep(), 11);
        assert_eq!(Mode::Once { take: 10 }.keep(), 10);
        assert_eq!(Mode::ClientPaged { skip: 25, take: usize::MAX }.keep(), usize::MAX);
    }

    #[test]
    fn a_sql_read_is_paged_here_and_everything_else_runs_once() {
        assert_eq!(sql_mode("SELECT 1", 20, json!({})).unwrap(), Mode::ClientPaged { skip: 20, take: 10 });
        assert_eq!(sql_mode("SHOW TABLES", 0, json!({})).unwrap(), Mode::ClientPaged { skip: 0, take: 10 });
        assert_eq!(sql_mode("SELECT 1", 0, json!({"run_to_end": true})).unwrap(), Mode::Once { take: 10 });
        assert_eq!(sql_mode("SYS TABLES", 0, json!({})).unwrap(), Mode::Once { take: 10 });
        assert_eq!(code(sql_mode("SYS TABLES", 5, json!({}))), "query.not_pageable");
        assert_eq!(code(sql_mode("SELECT 1", 5, json!({"run_to_end": true}))), "query.bad_request");
        assert_eq!(code(sql_mode("SELECT 1; SELECT 2", 0, json!({}))), "query.unsupported");
        assert_eq!(code(sql_mode("-- nothing", 0, json!({}))), "query.bad_request");
    }

    #[test]
    fn sql_that_is_not_a_read_is_refused_read_only_and_needs_confirmation_otherwise() {
        let read_only = json!({"read_only": true});
        assert!(sql_mode("SELECT 1", 0, read_only.clone()).is_ok());
        assert!(sql_mode("DESCRIBE t", 0, read_only.clone()).is_ok());
        assert_eq!(code(sql_mode("DELETE FROM t WHERE a = 1", 0, read_only.clone())), "query.read_only_violation");
        assert_eq!(code(sql_mode("SELECT 1; SELECT 2", 0, read_only.clone())), "query.unsupported");
        assert_eq!(code(sql_mode("DELETE FROM t", 0, json!({}))), "query.confirmation_required");
        assert!(sql_mode("DELETE FROM t", 0, json!({"confirmed": true})).is_ok());
        // A comment that the other server might not nest cannot hide code from the classifier.
        assert_eq!(code(sql_mode("/* /* */ DELETE FROM t WHERE a = 1 /* */", 0, read_only)), "query.read_only_violation");
    }

    #[test]
    fn a_console_read_is_paged_by_the_server_or_here_and_a_write_runs_once() {
        assert_eq!(console_mode("GET i/_search", 20, json!({})).unwrap(), Mode::ServerPaged { from: 20, take: 10 });
        assert_eq!(console_mode(r#"GET i/_search {"size":3}"#, 2, json!({})).unwrap(), Mode::ClientPaged { skip: 2, take: 10 });
        assert_eq!(console_mode("GET _cat/indices", 4, json!({})).unwrap(), Mode::ClientPaged { skip: 4, take: 10 });
        assert_eq!(console_mode("GET i/_search", 0, json!({"run_to_end": true})).unwrap(), Mode::Once { take: 10 });
        let confirmed = json!({"confirmed": true});
        assert_eq!(console_mode("POST i/_doc {}", 0, confirmed.clone()).unwrap(), Mode::Once { take: 10 });
        assert_eq!(code(console_mode("POST i/_doc {}", 3, confirmed)), "query.not_pageable");
        assert_eq!(code(console_mode("POST i/_doc {}", 0, json!({}))), "query.confirmation_required");
        assert_eq!(code(console_mode("DELETE i", 0, json!({}))), "query.confirmation_required");
        assert_eq!(code(console_mode("POST i/_doc {}", 0, json!({"read_only": true, "confirmed": true}))), "query.read_only_violation");
        assert_eq!(code(console_mode("GET i/_search {oops", 0, json!({}))), "query.bad_request");
    }

    #[test]
    fn requests_other_than_sql_are_refused() {
        let mut other = request(0, 0, json!({"sql": "SELECT 1"}));
        other.kind = "redis.key".into();
        assert_eq!(parse_request(&other).unwrap_err().code.as_deref(), Some("query.unsupported"));
        let blank = request(0, 0, json!({"sql": "  "}));
        assert_eq!(parse_request(&blank).unwrap_err().code.as_deref(), Some("query.bad_request"));
        assert_eq!(parse_request(&request(0, 0, json!({"sql": "SELECT 1"}))).unwrap(), "SELECT 1");
    }

    #[test]
    fn the_lookahead_row_decides_truncated_and_is_not_shown() {
        let rows = |count: i64| -> Vec<Vec<Value>> { (1..=count).map(|n| vec![json!(n)]).collect() };
        let columns = vec![Column::new("n", "long")];
        let page = |count, mode| finish(columns.clone(), rows(count), mode, None, false).unwrap();
        let output = page(4, Mode::ClientPaged { skip: 2, take: 3 });
        assert_eq!((output.batch.num_rows(), output.flags.truncated), (3, true));
        let output = page(3, Mode::ClientPaged { skip: 5, take: 3 });
        assert_eq!((output.batch.num_rows(), output.flags.truncated), (3, false));
        let output = page(0, Mode::ClientPaged { skip: 20, take: 3 });
        assert_eq!((output.batch.num_rows(), output.flags.truncated), (0, false));
        let output = page(3, Mode::Once { take: 3 });
        assert_eq!((output.batch.num_rows(), output.flags.truncated), (3, false));
        assert_eq!(output.columns[0].data_type, "long");
        // A reply the server cut at its size limit is truncated, whatever the lookahead says.
        let capped = finish(columns.clone(), rows(3), Mode::ClientPaged { skip: 0, take: 3 }, None, true).unwrap();
        assert_eq!((capped.batch.num_rows(), capped.flags.truncated), (3, true));
        assert_eq!(finish(Vec::new(), Vec::new(), Mode::Once { take: 3 }, None, false).unwrap().columns.len(), 0);
    }

    #[test]
    fn a_console_search_is_run_with_the_window_in_its_body() {
        let (base, server) = crate::http::serve(vec![
            r#"{"hits":{"hits":[{"_id":"a","_index":"i","_source":{"n":1}},{"_id":"b","_index":"i","_source":{"n":2}}]}}"#,
            r#"{"i":{"mappings":{"properties":{"n":{"type":"integer"}}}}}"#,
        ]);
        let client = crate::http::test_client_at(&base);
        let console = Console::parse(r#"GET i/_search {"query":{"match_all":{}}}"#).unwrap();
        let (columns, rows, mode, source, _) =
            run_console(&client, "tablex-0-1", &console, Mode::ServerPaged { from: 20, take: 1 }, &|| false).unwrap();
        assert_eq!((columns.len(), rows.len(), mode.take()), (3, 2, 1));
        // `_id` and `_index` carry the identity; `n` is a scalar field of the mapping.
        assert_eq!(source, Some(PageSource { id: 0, index: 1, editable: vec![false, false, true] }));
        let requests = server.join().unwrap();
        assert!(requests[0].starts_with("GET /i/_search"), "{}", requests[0]);
        let body: Value = serde_json::from_str(requests[0].split("\n\n").nth(1).unwrap().trim()).unwrap();
        assert_eq!(body, json!({"query": {"match_all": {}}, "from": 20, "size": 2}));
        assert!(requests[1].starts_with("GET /i/_mapping"), "{}", requests[1]);
    }
}
