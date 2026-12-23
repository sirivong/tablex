//! Query execution under the shared SQL contract (`engine_driver_api::sql`).
//!
//! * A table tab's `SELECT` (see `statement::Browse`) is read with `Query` or `Scan` (`plan`); any
//!   other `SELECT` with `ExecuteStatement`. Both are pageable.
//! * **Paging is by key, not by offset.** Where a page ended (the key of its last item, or the
//!   statement's token) is kept per connection, so the next page goes on from there; a jump to
//!   another offset reads and drops the rows before it. `payload.next_token` goes on from a token a
//!   page gave.
//! * **A call reads a bounded amount.** With a filter, at most [`FILTERED_REQUESTS`] requests (1 MiB
//!   each) however few items matched; any page stops at [`PAGE_BYTES`]. A page that stopped there is
//!   `truncated` and may hold fewer rows than asked, even none.
//! * `INSERT`, `UPDATE` and `DELETE` run once, never retried. `DELETE` and `DROP TABLE` need
//!   `payload.confirmed`; `payload.read_only` takes `SELECT`, `SHOW TABLES` and `DESCRIBE` only.

use crate::describe;
use crate::http::{Area, DdbError, Retry};
use crate::page::{self, key_of};
use crate::plan::plan;
use crate::schema::{self, attribute_names, items_of, Table};
use crate::statement::{self, Select, Statement};
use crate::value::Item;
use crate::{Connection, PageData};
use base64::Engine as _;
use engine_driver_kit::api::sql::codes;
use engine_driver_kit::api::{PageFlags, QueryRequest, NEXT_TOKEN_METADATA, READ_SUMMARY_METADATA};
use engine_driver_kit::{BackendError, OperationGuard, QueryOutput};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::Arc;

/// Rows of a page when the request says `limit: 0`.
const DEFAULT_PAGE_ROWS: u64 = 200;
/// No page is larger than this, whatever the request asks.
const MAX_PAGE_ROWS: u64 = 100_000;
/// Requests one call makes of a read that drops items.
pub(crate) const FILTERED_REQUESTS: u32 = 10;
/// Reply bytes one page is built from at most.
const PAGE_BYTES: usize = 64 * 1024 * 1024;
/// Positions kept per connection.
const MAX_CURSORS: usize = 64;
/// The most one request is asked to evaluate.
const MAX_LIMIT: u64 = 1_000_000;

/// Where a read goes on: the `ExclusiveStartKey` or `NextToken` of a request, and how many of its
/// items are behind (a statement cannot start in the middle of a reply).
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Resume {
    pub start: Option<Value>,
    pub skip: usize,
}

impl Resume {
    fn token(&self) -> String {
        let text = json!({"s": self.start, "k": self.skip}).to_string();
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(text)
    }

    fn from_token(token: &str) -> Option<Self> {
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(token).ok()?;
        let value: Value = serde_json::from_slice(&bytes).ok()?;
        Some(Self {
            start: Some(value.get("s")?.clone()).filter(|start| !start.is_null()),
            skip: usize::try_from(value.get("k")?.as_u64()?).ok()?,
        })
    }
}

/// Where the row `offset` of `statement` starts.
pub(crate) struct Cursor {
    statement: String,
    offset: u64,
    resume: Resume,
}

/// The nearest kept position at or before `offset`.
fn position(cursors: &[Cursor], statement: &str, offset: u64) -> (u64, Resume) {
    cursors
        .iter()
        .filter(|cursor| cursor.statement == statement && cursor.offset <= offset)
        .max_by_key(|cursor| cursor.offset)
        .map_or((0, Resume::default()), |cursor| (cursor.offset, cursor.resume.clone()))
}

fn keep(cursors: &mut Vec<Cursor>, statement: &str, offset: u64, resume: &Resume) {
    cursors.retain(|cursor| !(cursor.statement == statement && cursor.offset == offset));
    if cursors.len() >= MAX_CURSORS {
        cursors.remove(0);
    }
    cursors.push(Cursor { statement: statement.to_owned(), offset, resume: resume.clone() });
}

/// One reply of a read.
struct Fetched {
    items: Vec<Item>,
    next: Option<Value>,
    scanned: u64,
    bytes: usize,
}

struct Window {
    items: Vec<Item>,
    /// Where the row after the last one is; `None` at the end.
    more: Option<Resume>,
    /// Rows still to drop when the call had read its share.
    unskipped: u64,
    scanned: u64,
    /// The call stopped at its bound, not at the end of the page or of the data.
    stopped: bool,
    bytes: usize,
}

/// Reads `take` rows from `skip` rows after `resume`. `key_names`: the read goes on after any item's
/// key (`Query`, `Scan`); without them (a statement) it goes on inside a reply by count.
fn window(
    mut fetch: impl FnMut(Option<&Value>, Option<u64>) -> Result<Fetched, DdbError>,
    key_names: Option<&[String]>,
    resume: Resume,
    skip: u64,
    take: usize,
    filtered: bool,
) -> Result<Window, DdbError> {
    let mut window = Window { items: Vec::new(), more: None, unskipped: skip, scanned: 0, stopped: false, bytes: 0 };
    let (mut start, mut behind) = (resume.start, resume.skip);
    let mut requests = 0;
    loop {
        // Unfiltered, every item read is a row: ask for no more than are wanted, and one to know of a next page.
        let limit = (!filtered).then(|| {
            (window.unskipped.saturating_add((take - window.items.len()) as u64 + 1 + behind as u64)).min(MAX_LIMIT)
        });
        let reply = fetch(start.as_ref(), limit)?;
        requests += 1;
        window.scanned += reply.scanned;
        window.bytes += reply.bytes;
        let mut before: Option<Value> = None;
        for (index, item) in reply.items.into_iter().enumerate() {
            let key = key_names.map(|names| key_of(&item, names));
            if index >= behind {
                if window.unskipped > 0 {
                    window.unskipped -= 1;
                } else if window.items.len() == take {
                    window.more = Some(match (key_names, before) {
                        (Some(_), Some(before)) => Resume { start: Some(before), skip: 0 },
                        (Some(_), None) => Resume { start: start.clone(), skip: 0 },
                        (None, _) => Resume { start: start.clone(), skip: index },
                    });
                    return Ok(window);
                } else {
                    window.items.push(item);
                }
            }
            before = key;
        }
        behind = 0;
        let Some(next) = reply.next else {
            return Ok(window);
        };
        start = Some(next);
        if (filtered && requests >= FILTERED_REQUESTS) || window.bytes >= PAGE_BYTES {
            window.more = Some(Resume { start, skip: 0 });
            window.stopped = true;
            return Ok(window);
        }
    }
}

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
    request.payload.get(name).and_then(Value::as_bool) == Some(true)
}

fn parse_request(request: &QueryRequest) -> Result<&str, BackendError> {
    if request.kind != "sql" && request.kind != "sql_query" {
        return Err(refused("query.unsupported", "driver accepts kind=sql"));
    }
    let sql = request.payload.get("sql").and_then(Value::as_str).unwrap_or_default();
    if sql.trim().is_empty() {
        return Err(refused("query.bad_request", "missing SQL payload"));
    }
    Ok(sql)
}

fn read_failed(error: DdbError) -> BackendError {
    error.into_backend(Area::Query)
}

/// The error of a statement that changes data: when it may have been applied it says so and is not
/// retryable.
fn write_failed(error: DdbError) -> BackendError {
    if !error.outcome_unknown() {
        return error.into_backend(Area::Query);
    }
    let code = if matches!(error, DdbError::Cancelled { .. }) { "cancelled" } else { "failed" };
    Area::Query.error(code, format!("the statement may have been applied: reload the data ({error})"))
}

/// What a request will run, decided before anything is sent.
fn checked(request: &QueryRequest) -> Result<(statement::Parsed, Option<Resume>), BackendError> {
    let sql = parse_request(request)?;
    let parsed = statement::parse(sql).map_err(|(code, message)| Area::Query.error(code, message))?;
    let statement = &parsed.statement;
    if flag(request, "read_only") && !statement.is_read() {
        return Err(refused(
            codes::QUERY_READ_ONLY_VIOLATION,
            "a read-only execution takes SELECT, SHOW TABLES and DESCRIBE only",
        ));
    }
    if let (Some(reason), false) = (statement.danger(), flag(request, "confirmed")) {
        return Err(refused(codes::QUERY_CONFIRMATION_REQUIRED, reason));
    }
    if request.offset > 0 && !statement.is_read() {
        return Err(refused(
            codes::QUERY_NOT_PAGEABLE,
            "only a read can be paged; this statement runs once, at offset 0",
        ));
    }
    let token = match request.payload.get("next_token").and_then(Value::as_str) {
        None => None,
        Some(token) if statement.is_read() => Some(
            Resume::from_token(token).ok_or_else(|| refused("query.bad_request", "next_token is not one a page gave"))?,
        ),
        Some(_) => return Err(refused("query.bad_request", "next_token goes with a read")),
    };
    Ok((parsed, token))
}

pub(crate) fn open_query(
    connection: &Connection,
    request: &QueryRequest,
    operation: &mut OperationGuard<'_>,
) -> Result<QueryOutput<Option<PageData>>, BackendError> {
    let (parsed, token) = checked(request)?;
    connection.check_open(Area::Query)?;
    let guard = connection.lock(Area::Query)?;
    let active = operation.activate(guard)?;
    let cancelled = || active.cancel_requested();
    let client = &connection.client;
    let take = page_rows(request.limit);
    match &parsed.statement {
        Statement::Insert | Statement::Update | Statement::Delete => {
            let mut reply = client
                .call("ExecuteStatement", &json!({"Statement": parsed.text}), Retry::Never, &cancelled)
                .map_err(write_failed)?;
            let returned = items_of(&mut reply.value);
            if !returned.is_empty() {
                // `RETURNING`: the item as it was or is now.
                let names = attribute_names(&[], &returned);
                return output(returned, &names, |_| None, HashMap::new(), false, None);
            }
            // The reply does not count: an INSERT or an UPDATE is of one item, a DELETE of one or none.
            let affected = u64::from(!matches!(parsed.statement, Statement::Delete));
            Ok(QueryOutput::command_complete(affected, None))
        }
        Statement::Drop(table) => {
            client
                .call("DeleteTable", &json!({ "TableName": table }), Retry::Never, &cancelled)
                .map_err(write_failed)?;
            Ok(QueryOutput::command_complete(0, None))
        }
        Statement::ShowTables => {
            let mut names = Vec::new();
            let mut after = None;
            let skip = usize::try_from(request.offset).unwrap_or(usize::MAX);
            loop {
                let (page, next) = list_tables(connection, after.as_deref(), &cancelled).map_err(read_failed)?;
                names.extend(page);
                after = next;
                if after.is_none() || names.len() > skip.saturating_add(take) {
                    break;
                }
            }
            let truncated = names.len() > skip.saturating_add(take);
            let items = names
                .into_iter()
                .skip(skip)
                .take(take)
                .map(|name| Item::from_iter([("table_name".to_owned(), json!({ "S": name }))]))
                .collect();
            output(items, &["table_name".to_owned()], |_| Some("string"), HashMap::new(), truncated, None)
        }
        Statement::Describe(name) => {
            let table = schema::load(client, name, &cancelled).map_err(read_failed)?;
            let ttl = describe::time_to_live(client, name, &cancelled);
            let skip = usize::try_from(request.offset).unwrap_or(usize::MAX);
            let mut rows = describe::summary(&table, ttl.as_deref());
            let truncated = rows.len() > skip.saturating_add(take);
            rows = rows.into_iter().skip(skip).take(take).collect();
            let items = rows
                .into_iter()
                .map(|(property, value)| {
                    Item::from_iter([
                        ("property".to_owned(), json!({ "S": property })),
                        ("value".to_owned(), json!({ "S": value })),
                    ])
                })
                .collect();
            let names = ["property".to_owned(), "value".to_owned()];
            output(items, &names, |_| Some("string"), HashMap::new(), truncated, None)
        }
        Statement::Select(select) => read(connection, request, &parsed.text, select, token, take, &cancelled),
    }
}

/// One `ListTables` reply: the names and where the next one starts.
pub(crate) fn list_tables(
    connection: &Connection,
    after: Option<&str>,
    cancelled: &dyn Fn() -> bool,
) -> Result<(Vec<String>, Option<String>), DdbError> {
    let mut request = json!({"Limit": 100});
    if let Some(after) = after {
        request["ExclusiveStartTableName"] = json!(after);
    }
    let reply = connection.client.call("ListTables", &request, Retry::Read, cancelled)?;
    let names = reply.value["TableNames"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|name| name.as_str().map(str::to_owned))
        .collect();
    Ok((names, reply.value["LastEvaluatedTableName"].as_str().map(str::to_owned)))
}

fn read(
    connection: &Connection,
    request: &QueryRequest,
    text: &str,
    select: &Select,
    token: Option<Resume>,
    take: usize,
    cancelled: &dyn Fn() -> bool,
) -> Result<QueryOutput<Option<PageData>>, BackendError> {
    let client = &connection.client;
    // The keys lead the columns. A `SELECT` left to the server does not need them: it reports its own errors.
    let table: Option<Table> = match (&select.browse, &select.table) {
        (Some(browse), _) => Some(schema::load(client, &browse.table, cancelled).map_err(read_failed)?),
        (None, Some(name)) => schema::load(client, name, cancelled).ok(),
        (None, None) => None,
    };
    let planned = match (&select.browse, &table) {
        (Some(browse), Some(table)) => Some(plan(table, browse).map_err(|reason| refused("query.bad_request", reason))?),
        _ => None,
    };
    let offset = request.offset;
    // Rows reached by a token have no offset of their own: nothing is remembered for them.
    let numbered = token.is_none();
    let (at, resume) = match token {
        Some(resume) => (offset, resume),
        None => {
            let mut state = connection.state();
            // The first page starts over: positions of an earlier run of the statement are behind it.
            if offset == 0 {
                state.cursors.retain(|cursor| cursor.statement != text);
            }
            position(&state.cursors, text, offset)
        }
    };
    let skip = offset - at;
    let fetched = |mut reply: crate::http::Reply, next: &str| {
        let scanned = reply.value["ScannedCount"].as_u64().unwrap_or(0);
        let next = Some(reply.value[next].take()).filter(|next| !next.is_null());
        Fetched { items: items_of(&mut reply.value), next, scanned, bytes: reply.bytes }
    };
    let window = match &planned {
        Some(plan) => window(
            |start, limit| {
                let mut body = plan.request.clone();
                if let Some(start) = start {
                    body.insert("ExclusiveStartKey".into(), start.clone());
                }
                if let Some(limit) = limit {
                    body.insert("Limit".into(), json!(limit));
                }
                let reply = client.call(plan.operation, &Value::Object(body), Retry::Read, cancelled)?;
                Ok(fetched(reply, "LastEvaluatedKey"))
            },
            Some(&plan.key_names),
            resume,
            skip,
            take,
            plan.filtered,
        ),
        None => window(
            |start, limit| {
                let mut body = Map::new();
                body.insert("Statement".into(), json!(text));
                if let Some(start) = start {
                    body.insert("NextToken".into(), start.clone());
                }
                if let Some(limit) = limit {
                    body.insert("Limit".into(), json!(limit));
                }
                let reply = client.call("ExecuteStatement", &Value::Object(body), Retry::Read, cancelled)?;
                Ok(fetched(reply, "NextToken"))
            },
            None,
            resume,
            skip,
            take,
            select.filtered,
        ),
    }
    .map_err(read_failed)?;
    // A cancel that raced the last reply: the caller did not ask for these rows.
    if cancelled() {
        return Err(refused(codes::QUERY_CANCELLED, "operation cancelled"));
    }

    let mut metadata = HashMap::new();
    if let Some(more) = &window.more {
        metadata.insert(NEXT_TOKEN_METADATA.to_owned(), more.token());
        let mut state = connection.state();
        let returned = window.items.len() as u64;
        if !numbered {
        } else if window.unskipped > 0 {
            // Not at the page yet: the next call for it goes on from here.
            keep(&mut state.cursors, text, offset - window.unskipped, more);
        } else {
            // A host asks for the next page by the page size, or by the rows it got.
            keep(&mut state.cursors, text, offset + take as u64, more);
            if returned > 0 && returned < take as u64 {
                keep(&mut state.cursors, text, offset + returned, more);
            }
        }
    }
    if let Some(plan) = &planned {
        let summary = json!({
            "operation": plan.operation.to_ascii_lowercase(),
            "index": plan.index,
            "filtered": plan.filtered,
            "scanned": window.scanned,
            "returned": window.items.len(),
            "stopped_early": window.stopped,
        });
        metadata.insert(READ_SUMMARY_METADATA.to_owned(), summary.to_string());
    }

    let keys = table.as_ref().map(|table| table.keys.names()).unwrap_or_default();
    // Only whole items are remembered and edited: what a projection leaves out is not missing.
    let whole = match &planned {
        Some(plan) => plan.whole,
        None => select.whole,
    } && !keys.is_empty();
    let items = window.items;
    // A projection names what it names; without any row, and for whole items, the keys are columns.
    let listed: &[String] = if whole || items.is_empty() { &keys } else { &[] };
    let mut names = attribute_names(listed, &items);
    if !whole && !items.is_empty() {
        // Keys a projection does return still come first.
        names.sort_by_key(|name| keys.iter().position(|key| key == name).unwrap_or(keys.len()));
    }
    let declared = |name: &str| {
        table
            .as_ref()
            .and_then(|table| table.keys.attrs().find(|attr| attr.name == name))
            .map(|attr| attr.tag.label())
    };
    let editable = table.as_ref().filter(|_| whole).map(|table| table.name.clone());
    let items = Arc::new(items);
    if let Some(table) = &editable {
        connection.state().loaded.remember(table, Arc::clone(&items), window.bytes);
    }
    let (batch, columns) = page::build(&items, &names, declared, metadata).map_err(|reason| refused("query.failed", reason))?;
    let data = PageData {
        keys: if editable.is_some() { keys } else { Vec::new() },
        names,
        items,
    };
    Ok(result(batch, columns, window.more.is_some(), Some(data)))
}

fn result(
    batch: arrow_array::RecordBatch,
    columns: Vec<engine_driver_kit::api::PageColumn>,
    truncated: bool,
    context: Option<PageData>,
) -> QueryOutput<Option<PageData>> {
    QueryOutput {
        batch,
        columns,
        total_count: None,
        total_is_exact: false,
        flags: PageFlags { truncated, cancelled: false, read_only: true },
        context,
    }
}

/// A page of rows that are no items of a table.
fn output(
    items: Vec<Item>,
    names: &[String],
    declared: impl Fn(&str) -> Option<&'static str>,
    metadata: HashMap<String, String>,
    truncated: bool,
    context: Option<PageData>,
) -> Result<QueryOutput<Option<PageData>>, BackendError> {
    let (batch, columns) = page::build(&items, names, declared, metadata).map_err(|reason| refused("query.failed", reason))?;
    Ok(result(batch, columns, truncated, context))
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine_driver_kit::api::OperationId;

    fn request(offset: u64, payload: Value) -> QueryRequest {
        QueryRequest {
            kind: "sql".into(),
            operation_id: OperationId(1),
            database: None,
            object: None,
            offset,
            limit: 10,
            payload,
        }
    }

    fn code(payload: Value, offset: u64) -> String {
        checked(&request(offset, payload)).expect_err("a refusal").code.unwrap().into_owned()
    }

    #[test]
    fn writes_are_guarded_before_anything_is_sent() {
        assert_eq!(code(json!({"sql": "UPDATE t SET a=1 WHERE pk='a'", "read_only": true}), 0), "query.read_only_violation");
        assert_eq!(code(json!({"sql": "DROP TABLE t", "read_only": true, "confirmed": true}), 0), "query.read_only_violation");
        assert_eq!(code(json!({"sql": "DELETE FROM t WHERE pk='a'"}), 0), "query.confirmation_required");
        assert_eq!(code(json!({"sql": "DROP TABLE t"}), 0), "query.confirmation_required");
        assert_eq!(code(json!({"sql": "INSERT INTO t VALUE {'pk':'a'}"}), 10), "query.not_pageable");
        assert_eq!(code(json!({"sql": "SELECT 1; SELECT 2"}), 1), "query.unsupported");
        assert_eq!(code(json!({"sql": "SELECT * FROM t", "next_token": "!"}), 0), "query.bad_request");
        assert_eq!(code(json!({"sql": "  "}), 0), "query.bad_request");
        for sql in ["SELECT * FROM t", "SHOW TABLES", "DESCRIBE t"] {
            assert!(checked(&request(5, json!({"sql": sql, "read_only": true}))).is_ok(), "{sql}");
        }
        assert!(checked(&request(0, json!({"sql": "INSERT INTO t VALUE {'pk':'a'}"}))).is_ok());
        assert!(checked(&request(0, json!({"sql": "DELETE FROM t WHERE pk='a'", "confirmed": true}))).is_ok());
    }

    #[test]
    fn page_sizes_default_and_cap() {
        assert_eq!((page_rows(0), page_rows(7), page_rows(u64::MAX)), (200, 7, 100_000));
    }

    #[test]
    fn a_token_is_the_position_it_was_made_of() {
        for resume in [Resume::default(), Resume { start: Some(json!({"pk": {"S": "a"}})), skip: 3 }, Resume { start: Some(json!("t")), skip: 0 }] {
            assert_eq!(Resume::from_token(&resume.token()), Some(resume));
        }
        assert_eq!(Resume::from_token("e30"), None);
    }

    /// Replies of `per` items numbered from 0 to `total`, resumed by the key or token `{"n": last}`.
    fn numbers(total: u64, per: u64, matching: fn(u64) -> bool) -> impl FnMut(Option<&Value>, Option<u64>) -> Result<Fetched, DdbError> {
        move |start, limit| {
            let from = start.map_or(0, |start| {
                start["n"]["N"].as_str().unwrap().parse::<u64>().unwrap() + 1
            });
            let until = total.min(from + limit.unwrap_or(per).min(per));
            Ok(Fetched {
                items: (from..until)
                    .filter(|n| matching(*n))
                    .map(|n| Item::from_iter([("n".to_owned(), json!({"N": n.to_string()}))]))
                    .collect(),
                next: (until < total).then(|| json!({"n": {"N": (until - 1).to_string()}})),
                scanned: until - from,
                bytes: 10,
            })
        }
    }

    fn of(items: &[Item]) -> Vec<u64> {
        items.iter().map(|item| item["n"]["N"].as_str().unwrap().parse().unwrap()).collect()
    }

    #[test]
    fn a_page_goes_on_where_the_last_one_ended() {
        let keys = ["n".to_owned()];
        let read = |resume, skip, take| window(numbers(25, 7, |_| true), Some(&keys), resume, skip, take, false).unwrap();
        let first = read(Resume::default(), 0, 10);
        assert_eq!(of(&first.items), (0..10).collect::<Vec<_>>());
        let second = read(first.more.unwrap(), 0, 10);
        assert_eq!(of(&second.items), (10..20).collect::<Vec<_>>());
        let last = read(second.more.unwrap(), 0, 10);
        assert_eq!((of(&last.items), last.more, last.stopped), ((20..25).collect(), None, false));
        // Exactly the whole result is not truncated.
        assert_eq!(read(Resume::default(), 0, 25).more, None);
        // A jump reads and drops the rows before it.
        assert_eq!(of(&read(Resume::default(), 20, 3).items), [20, 21, 22]);
    }

    #[test]
    fn a_statement_goes_on_inside_a_reply() {
        // A filtered statement gets whole replies: the position is the reply's token and the rows behind.
        let read = |resume| window(numbers(25, 7, |n| n % 2 == 0), None, resume, 0, 5, true).unwrap();
        let first = read(Resume::default());
        assert_eq!(of(&first.items), [0, 2, 4, 6, 8]);
        let second = read(first.more.unwrap());
        assert_eq!(of(&second.items), [10, 12, 14, 16, 18]);
    }

    #[test]
    fn a_filter_that_matches_nothing_stops_after_its_share() {
        let keys = ["n".to_owned()];
        let none = window(numbers(1000, 7, |_| false), Some(&keys), Resume::default(), 0, 10, true).unwrap();
        assert_eq!((none.items.len(), none.scanned, none.stopped), (0, 70, true));
        // And says where to go on.
        assert_eq!(none.more, Some(Resume { start: Some(json!({"n": {"N": "69"}})), skip: 0 }));
        // A jump that does not reach its page within the share says how far it is.
        let far = window(numbers(1000, 7, |_| true), Some(&keys), Resume::default(), 100, 10, true).unwrap();
        assert_eq!((far.items.len(), far.unskipped, far.stopped), (0, 30, true));
    }

    #[test]
    fn positions_are_found_by_statement_and_offset() {
        let mut cursors = Vec::new();
        let resume = |skip| Resume { start: None, skip };
        keep(&mut cursors, "a", 10, &resume(1));
        keep(&mut cursors, "a", 20, &resume(2));
        keep(&mut cursors, "b", 15, &resume(3));
        keep(&mut cursors, "a", 10, &resume(4));
        assert_eq!(cursors.len(), 3);
        assert_eq!(position(&cursors, "a", 19), (10, resume(4)));
        assert_eq!(position(&cursors, "a", 20), (20, resume(2)));
        assert_eq!(position(&cursors, "a", 9), (0, resume(0)));
        for offset in 100..200 {
            keep(&mut cursors, "c", offset, &resume(0));
        }
        assert_eq!(cursors.len(), MAX_CURSORS);
    }
}
