//! Query execution under the shared SQL contract (`engine_driver_api::sql`).
//!
//! * A table tab's `SELECT` (see `statement::Browse`) is read with `Query` or `Scan` (`plan`); any
//!   other `SELECT` with `ExecuteStatement`. Both are pageable.
//! * **Paging is by key, not by offset.** Where a page ended (the key of its last item, or the
//!   statement's token) is kept per connection, statement and page size, so the next page goes on
//!   from there. An offset with no kept position is reached by reading and dropping the rows before
//!   it, only while it is still a row number: once a page of the statement held fewer rows than
//!   asked, or on a filtered read this connection keeps nothing of, the position is lost and the call
//!   says so instead of skipping rows. `payload.next_token` goes on from a token a page gave, with that statement, in that
//!   region and endpoint only.
//! * **A call reads a bounded amount.** With a filter, at most [`FILTERED_REQUESTS`] requests (1 MiB
//!   each) however few items matched; any page stops at [`PAGE_BYTES`] or [`MAX_REQUESTS`]. A page
//!   that stopped there is `truncated` and may hold fewer rows than asked, even none.
//!   `payload.page_bytes` lowers the byte bound of a page: it ends before the item that would pass it (never before its
//!   first), with the token that goes on from there.
//! * **The marks of a page travel on its columns**, so a page with rows or more behind it has one: a projection none of the
//!   page's items has is listed as columns that are `MISSING` in every row.
//! * `INSERT`, `UPDATE` and `DELETE` run once, never retried. `DELETE` and `DROP TABLE` need
//!   `payload.confirmed`; `payload.read_only` takes `SELECT`, `SHOW TABLES` and `DESCRIBE` only.

use crate::describe;
use crate::http::{Area, Client, DdbError, Retry};
use crate::page::{self, key_of};
use crate::plan::plan;
use crate::schema::{self, attribute_names, items_of, Table};
use crate::statement::{self, Select, Statement};
use crate::value::Item;
use crate::{Connection, PageData};
use base64::Engine as _;
use engine_driver_kit::api::sql::codes;
use engine_driver_kit::api::{PageFlags, QueryRequest, BYTE_BOUND_METADATA, NEXT_TOKEN_METADATA, READ_SUMMARY_METADATA};
use engine_driver_kit::{BackendError, OperationGuard, QueryOutput};
use serde_json::{json, Map, Value};
use sha2::{Digest as _, Sha256};
use std::collections::HashMap;

/// Rows of a page when the request says `limit: 0`.
const DEFAULT_PAGE_ROWS: u64 = 200;
/// No page is larger than this, whatever the request asks.
const MAX_PAGE_ROWS: u64 = 100_000;
/// Requests one call makes of a read that drops items.
pub(crate) const FILTERED_REQUESTS: u32 = 10;
/// Reply bytes one page is built from at most.
const PAGE_BYTES: usize = 64 * 1024 * 1024;
/// Requests one call makes of a read at all.
const MAX_REQUESTS: u32 = 1000;
/// Positions kept per statement, and the statements a connection keeps them for.
const MAX_CURSORS: usize = 64;
const MAX_READINGS: usize = 16;
/// `ListTables` requests of one listing (100 names each).
const LIST_REQUESTS: u32 = 1000;
/// The most one request is asked to evaluate.
const MAX_LIMIT: u64 = 1_000_000;

/// Where a read goes on: the `ExclusiveStartKey` or `NextToken` of a request, and how many of its
/// items are behind (a statement cannot start in the middle of a reply).
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Resume {
    pub start: Option<Value>,
    pub skip: usize,
}

/// What ties a token to its statement and to where it read (`scope`: region and endpoint): a position of one read would
/// skip rows of another without a word.
fn fingerprint(scope: &str, statement: &str) -> String {
    let digest = Sha256::new().chain_update(scope).chain_update([0]).chain_update(statement).finalize();
    digest.iter().take(8).map(|byte| format!("{byte:02x}")).collect()
}

impl Resume {
    fn token(&self, scope: &str, statement: &str) -> String {
        let text = json!({"s": self.start, "k": self.skip, "q": fingerprint(scope, statement)}).to_string();
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(text)
    }

    fn from_token(token: &str, scope: &str, statement: &str) -> Result<Self, &'static str> {
        let odd = "next_token is not one a page gave";
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(token).map_err(|_| odd)?;
        let value: Value = serde_json::from_slice(&bytes).map_err(|_| odd)?;
        let resume = || {
            Some(Self {
                start: Some(value.get("s")?.clone()).filter(|start| !start.is_null()),
                skip: usize::try_from(value.get("k")?.as_u64()?).ok()?,
            })
        };
        let resume = resume().ok_or(odd)?;
        if value["q"].as_str() != Some(fingerprint(scope, statement).as_str()) {
            return Err("next_token goes with the statement and connection that gave it: send that statement again as it was, or read the first page without next_token");
        }
        Ok(resume)
    }
}

/// Where the pages of one statement start. Kept only for a result with a next page.
#[derive(Default)]
pub(crate) struct Reading {
    statement: String,
    /// A page of it, at some page size, held fewer rows than were asked and had more behind it: an
    /// offset counted by page size may be no row number, for this page size or for a caller that came
    /// from that one. It stays so: another tab running the statement does not clear it.
    short: bool,
    /// `(page size, offset, where it starts)`.
    cursors: Vec<(usize, u64, Resume)>,
}

/// Where to read the row `offset` of `statement` from, for pages of `take` rows: `(offset of the
/// position, position)`, or `None` when that cannot be told without skipping rows nobody saw.
fn position(readings: &[Reading], statement: &str, take: usize, offset: u64, filtered: bool) -> Option<(u64, Resume)> {
    let start = (0, Resume::default());
    if offset == 0 {
        return Some(start);
    }
    let Some(reading) = readings.iter().find(|reading| reading.statement == statement) else {
        // Nothing is known of earlier pages: a filtered read may have had short ones.
        return (!filtered).then_some(start);
    };
    let kept = || reading.cursors.iter().filter(|cursor| cursor.0 == take);
    if let Some((_, at, resume)) = kept().find(|cursor| cursor.1 == offset) {
        return Some((*at, resume.clone()));
    }
    (!reading.short).then(|| {
        kept()
            .filter(|cursor| cursor.1 < offset)
            .max_by_key(|cursor| cursor.1)
            .map_or(start, |(_, at, resume)| (*at, resume.clone()))
    })
}

/// The kept positions of `statement`, now the latest used.
fn reading<'a>(readings: &'a mut Vec<Reading>, statement: &str) -> &'a mut Reading {
    let kept = match readings.iter().position(|reading| reading.statement == statement) {
        Some(at) => readings.remove(at),
        None => {
            if readings.len() >= MAX_READINGS {
                readings.remove(0);
            }
            Reading { statement: statement.to_owned(), ..Reading::default() }
        }
    };
    readings.push(kept);
    readings.last_mut().expect("just pushed")
}

impl Reading {
    fn keep(&mut self, take: usize, offset: u64, resume: &Resume) {
        self.cursors.retain(|cursor| (cursor.0, cursor.1) != (take, offset));
        if self.cursors.len() >= MAX_CURSORS {
            self.cursors.remove(0);
        }
        self.cursors.push((take, offset, resume.clone()));
    }
}

/// Keeps what the calls after a page need: `returned` rows of `take` at `offset`, and `more`, where
/// the row after them is.
fn record(readings: &mut Vec<Reading>, statement: &str, take: usize, offset: u64, returned: usize, more: Option<&Resume>) {
    // The first page starts over: positions of an earlier run at this page size are behind it.
    if offset == 0 {
        if let Some(reading) = readings.iter_mut().find(|reading| reading.statement == statement) {
            reading.cursors.retain(|cursor| cursor.0 != take);
        }
    }
    let Some(more) = more else {
        return;
    };
    let reading = reading(readings, statement);
    // A host asks for the next page by the page size, or by the rows it got.
    reading.keep(take, offset + take as u64, more);
    if returned < take {
        reading.short = true;
        if returned > 0 {
            reading.keep(take, offset + returned as u64, more);
        }
    }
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
    /// About what the items take, when the request bounds it.
    item_bytes: usize,
    /// It stopped short of its rows because of their bytes.
    by_bytes: bool,
}

/// About the bytes `value` takes on the wire: its names and texts.
fn weight(value: &Value) -> usize {
    match value {
        Value::String(text) => text.len() + 2,
        Value::Array(list) => list.iter().map(weight).sum(),
        Value::Object(map) => map.iter().map(|(name, value)| name.len() + weight(value)).sum(),
        _ => 4,
    }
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
    page_bytes: usize,
) -> Result<Window, DdbError> {
    let mut window = Window {
        items: Vec::new(),
        more: None,
        unskipped: skip,
        scanned: 0,
        stopped: false,
        bytes: 0,
        item_bytes: 0,
        by_bytes: false,
    };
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
                let bytes = match window.unskipped {
                    0 if page_bytes < usize::MAX => item.values().map(weight).sum::<usize>() + item.keys().map(String::len).sum::<usize>(),
                    _ => 0,
                };
                // The first item of a page is always in it, however large.
                let full = !window.items.is_empty() && window.item_bytes.saturating_add(bytes) > page_bytes;
                if window.unskipped > 0 {
                    window.unskipped -= 1;
                } else if window.items.len() == take || full {
                    window.stopped = window.items.len() < take;
                    window.by_bytes = window.stopped;
                    window.more = Some(match (key_names, before) {
                        (Some(_), Some(before)) => Resume { start: Some(before), skip: 0 },
                        (Some(_), None) => Resume { start: start.clone(), skip: 0 },
                        (None, _) => Resume { start: start.clone(), skip: index },
                    });
                    return Ok(window);
                } else {
                    window.item_bytes = window.item_bytes.saturating_add(bytes);
                    window.items.push(item);
                }
            }
            before = key;
        }
        behind = 0;
        let Some(next) = reply.next else {
            return Ok(window);
        };
        if start.as_ref() == Some(&next) {
            return Err(DdbError::Protocol("the server answered the same position again: the read cannot go on".into()));
        }
        start = Some(next);
        let most = if filtered { FILTERED_REQUESTS } else { MAX_REQUESTS };
        let heavy = window.bytes >= PAGE_BYTES || window.item_bytes >= page_bytes;
        if requests >= most || heavy {
            window.more = Some(Resume { start, skip: 0 });
            window.stopped = window.items.len() < take;
            window.by_bytes = heavy && window.stopped;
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
fn checked(request: &QueryRequest, scope: &str) -> Result<(statement::Parsed, Option<Resume>), BackendError> {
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
    let token = match request.payload.get("next_token") {
        None | Some(Value::Null) => None,
        Some(Value::String(token)) if statement.is_read() => {
            Some(Resume::from_token(token, scope, &parsed.text).map_err(|message| refused("query.bad_request", message))?)
        }
        Some(Value::String(_)) => return Err(refused("query.bad_request", "next_token goes with a read")),
        // Read as "no token", it would answer with the first page again.
        Some(_) => return Err(refused("query.bad_request", "next_token is the text a page gave")),
    };
    Ok((parsed, token))
}

pub(crate) fn open_query(
    connection: &Connection,
    request: &QueryRequest,
    operation: &mut OperationGuard<'_>,
) -> Result<QueryOutput<Option<PageData>>, BackendError> {
    let (parsed, token) = checked(request, &connection.client.scope())?;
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
            // The reply does not count. An INSERT or an UPDATE that succeeded wrote one item; a DELETE succeeds with an item
            // there or not, so how many it removed is unknown.
            let mut done = QueryOutput::command_complete(1, None);
            if matches!(parsed.statement, Statement::Delete) {
                done.total_count = None;
                done.total_is_exact = false;
            }
            Ok(done)
        }
        Statement::Drop(table) => {
            client
                .call("DeleteTable", &json!({ "TableName": table }), Retry::Never, &cancelled)
                .map_err(write_failed)?;
            Ok(QueryOutput::command_complete(0, None))
        }
        Statement::ShowTables => {
            let skip = usize::try_from(request.offset).unwrap_or(usize::MAX);
            let names = list_tables(client, None, &cancelled, |_| true, skip.saturating_add(take)).map_err(read_failed)?;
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

/// The table names after `after` that `matches` takes, until there are more than `enough` or none are left.
pub(crate) fn list_tables(
    client: &Client,
    after: Option<&str>,
    cancelled: &dyn Fn() -> bool,
    matches: impl Fn(&str) -> bool,
    enough: usize,
) -> Result<Vec<String>, DdbError> {
    let mut names = Vec::new();
    let mut after = after.map(str::to_owned);
    for _ in 0..LIST_REQUESTS {
        let mut request = json!({"Limit": 100});
        if let Some(after) = &after {
            request["ExclusiveStartTableName"] = json!(after);
        }
        let reply = client.call("ListTables", &request, Retry::Read, cancelled)?;
        names.extend(
            reply.value["TableNames"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|name| matches(name))
                .map(str::to_owned),
        );
        let next = reply.value["LastEvaluatedTableName"].as_str().map(str::to_owned);
        if next.is_none() || names.len() > enough {
            return Ok(names);
        }
        if next == after {
            return Err(DdbError::Protocol("the server answered the same table name again: the list cannot go on".into()));
        }
        after = next;
    }
    Err(DdbError::Protocol("the list of tables did not end".into()))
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
    let filtered = planned.as_ref().map_or(select.filtered, |plan| plan.filtered);
    // Rows reached by a token have no offset of their own: nothing is remembered for them.
    let numbered = token.is_none();
    let (at, resume) = match token {
        Some(resume) => (offset, resume),
        None => {
            position(&connection.state().readings, text, take, offset, filtered).ok_or_else(|| {
                refused(
                    "query.failed",
                    format!(
                        "where row {} of this read starts is no longer known (a page before it may have held fewer rows than asked): run it again from the first page",
                        offset + 1
                    ),
                )
            })?
        }
    };
    let skip = offset - at;
    let page_bytes = request
        .payload
        .get("page_bytes")
        .and_then(Value::as_u64)
        .map_or(usize::MAX, |bytes| usize::try_from(bytes).unwrap_or(usize::MAX));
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
            filtered,
            page_bytes,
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
            filtered,
            page_bytes,
        ),
    }
    .map_err(read_failed)?;
    // A cancel that raced the last reply: the caller did not ask for these rows.
    if cancelled() {
        return Err(refused(codes::QUERY_CANCELLED, "operation cancelled"));
    }

    let mut metadata = HashMap::new();
    if numbered {
        let mut state = connection.state();
        match &window.more {
            // Not at the page yet: the position reached is a row number, and the next call goes on from it.
            Some(more) if window.unskipped > 0 => {
                reading(&mut state.readings, text).keep(take, offset - window.unskipped, more);
                return Err(BackendError::with_code(
                    "query.failed",
                    format!("the read did not reach row {} in one call: run the page again to read on", offset + 1),
                )
                .retryable());
            }
            more => record(&mut state.readings, text, take, offset, window.items.len(), more.as_ref()),
        }
    }
    if let Some(more) = &window.more {
        metadata.insert(NEXT_TOKEN_METADATA.to_owned(), more.token(&client.scope(), text));
    }
    if window.by_bytes {
        metadata.insert(BYTE_BOUND_METADATA.to_owned(), "true".to_owned());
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
    // Only whole items are edited: what a projection leaves out is not missing.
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
    // No item of the page has any of what was asked for: the names asked for are the columns, all of them missing. And the
    // page's marks travel on a column, so one with more behind it has one.
    if names.is_empty() {
        let mut seen = std::collections::HashSet::new();
        names = select.projection.iter().filter(|name| seen.insert(name.as_str())).cloned().collect();
    }
    if names.is_empty() && window.more.is_some() {
        names = vec!["item".to_owned()];
    }
    let declared = |name: &str| {
        table
            .as_ref()
            .and_then(|table| table.keys.attrs().find(|attr| attr.name == name))
            .map(|attr| attr.tag.label())
    };
    let (batch, columns) = page::build(&items, &names, declared, metadata).map_err(|reason| refused("query.failed", reason))?;
    let data = PageData {
        keys: if whole { keys } else { Vec::new() },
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
    use engine_driver_kit::api::{OperationId, MISSING_CELLS_METADATA};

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

    const SCOPE: &str = "us-east-1\nhttps://dynamodb.us-east-1.amazonaws.com/";

    fn code(payload: Value, offset: u64) -> String {
        checked(&request(offset, payload), SCOPE).expect_err("a refusal").code.unwrap().into_owned()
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
            assert!(checked(&request(5, json!({"sql": sql, "read_only": true})), SCOPE).is_ok(), "{sql}");
        }
        assert!(checked(&request(0, json!({"sql": "INSERT INTO t VALUE {'pk':'a'}"})), SCOPE).is_ok());
        assert!(checked(&request(0, json!({"sql": "DELETE FROM t WHERE pk='a'", "confirmed": true})), SCOPE).is_ok());
    }

    /// The list the agent tools are tested against too.
    #[test]
    fn every_text_of_the_shared_list_is_guarded() {
        let cases: &[(&str, &str)] = include!("../../engine-driver-kit/tests/data/partiql_guard.rs");
        for &(sql, class) in cases {
            let run = |payload: Value| checked(&request(0, payload), "").map(|_| ()).map_err(|error| error.code.unwrap().into_owned());
            let read_only = run(json!({"sql": sql, "read_only": true, "confirmed": true}));
            let unconfirmed = run(json!({"sql": sql}));
            let confirmed = run(json!({"sql": sql, "confirmed": true}));
            match class {
                "read" => assert_eq!((read_only, unconfirmed), (Ok(()), Ok(())), "{sql}"),
                "write" => {
                    assert_eq!(read_only, Err("query.read_only_violation".into()), "{sql}");
                    assert_eq!(unconfirmed, Ok(()), "{sql}");
                }
                "dangerous" => {
                    assert_eq!(read_only, Err("query.read_only_violation".into()), "{sql}");
                    assert_eq!(unconfirmed, Err("query.confirmation_required".into()), "{sql}");
                    assert_eq!(confirmed, Ok(()), "{sql}");
                }
                "refused" => assert!(read_only.is_err() && confirmed.is_err(), "{sql}"),
                other => panic!("{other}"),
            }
        }
    }

    #[test]
    fn page_sizes_default_and_cap() {
        assert_eq!((page_rows(0), page_rows(7), page_rows(u64::MAX)), (200, 7, 100_000));
    }

    #[test]
    fn a_token_is_the_position_it_was_made_of_and_goes_with_its_statement_and_scope() {
        for resume in [Resume::default(), Resume { start: Some(json!({"pk": {"S": "a"}})), skip: 3 }, Resume { start: Some(json!("t")), skip: 0 }] {
            let token = resume.token(SCOPE, "SELECT 1");
            assert_eq!(Resume::from_token(&token, SCOPE, "SELECT 1"), Ok(resume.clone()));
            // Another statement, another region and another endpoint.
            for (scope, statement) in [(SCOPE, "SELECT 2"), ("eu-west-1\nhttps://dynamodb.us-east-1.amazonaws.com/", "SELECT 1"), ("us-east-1\nhttp://localhost:8000/", "SELECT 1")] {
                assert!(Resume::from_token(&token, scope, statement).is_err_and(|message| message.contains("that gave it")), "{scope} {statement}");
            }
        }
        assert!(Resume::from_token("e30", SCOPE, "SELECT 1").is_err_and(|message| message.contains("not one a page gave")));
        // The text of the parsed statement is what counts: a `;` or a comment around it changes nothing.
        let token = Resume::default().token(SCOPE, "SELECT * FROM t");
        assert!(checked(&request(0, json!({"sql": " -- again\n SELECT * FROM t ;", "next_token": token})), SCOPE).is_ok());
        assert_eq!(code(json!({"sql": "SELECT * FROM u", "next_token": token}), 0), "query.bad_request");
        // What is no text is not taken for no token.
        for token in [json!(1), json!(true), json!([]), json!({})] {
            assert_eq!(code(json!({"sql": "SELECT * FROM t", "next_token": token}), 0), "query.bad_request", "{token}");
        }
        assert!(checked(&request(0, json!({"sql": "SELECT * FROM t", "next_token": null})), SCOPE).is_ok_and(|(_, token)| token.is_none()));
    }

    #[test]
    fn a_page_ends_before_the_item_that_would_pass_its_bytes() {
        let keys = ["n".to_owned()];
        // Each item weighs 5: the name `n`, the tag `N`, one digit and two quotes.
        let read = |resume, bytes| window(numbers(10, 7, |_| true), Some(&keys), resume, 0, 10, false, bytes).unwrap();
        let first = read(Resume::default(), 11);
        assert_eq!((of(&first.items), first.stopped, first.by_bytes), (vec![0, 1], true, true));
        let second = read(first.more.unwrap(), 11);
        assert_eq!(of(&second.items), [2, 3]);
        // One item is always read, and a statement goes on inside its reply.
        let one = window(numbers(10, 7, |_| true), None, Resume::default(), 0, 10, false, 0).unwrap();
        assert_eq!((of(&one.items), one.more), (vec![0], Some(Resume { start: None, skip: 1 })));
        let all = read(Resume::default(), usize::MAX);
        assert_eq!((all.items.len(), all.more, all.stopped, all.by_bytes), (10, None, false, false));
        // A page of its rows is not one the bytes ended, and neither is a read that stopped at its requests.
        let full = window(numbers(10, 7, |_| true), Some(&keys), Resume::default(), 0, 2, false, usize::MAX).unwrap();
        assert!(full.more.is_some() && !full.by_bytes);
        let share = window(numbers(1000, 7, |_| false), Some(&keys), Resume::default(), 0, 10, true, 11).unwrap();
        assert!(share.stopped && !share.by_bytes);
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
        let read = |resume, skip, take| window(numbers(25, 7, |_| true), Some(&keys), resume, skip, take, false, usize::MAX).unwrap();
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
        let read = |resume| window(numbers(25, 7, |n| n % 2 == 0), None, resume, 0, 5, true, usize::MAX).unwrap();
        let first = read(Resume::default());
        assert_eq!(of(&first.items), [0, 2, 4, 6, 8]);
        let second = read(first.more.unwrap());
        assert_eq!(of(&second.items), [10, 12, 14, 16, 18]);
    }

    #[test]
    fn a_filter_that_matches_nothing_stops_after_its_share() {
        let keys = ["n".to_owned()];
        let none = window(numbers(1000, 7, |_| false), Some(&keys), Resume::default(), 0, 10, true, usize::MAX).unwrap();
        assert_eq!((none.items.len(), none.scanned, none.stopped), (0, 70, true));
        // And says where to go on.
        assert_eq!(none.more, Some(Resume { start: Some(json!({"n": {"N": "69"}})), skip: 0 }));
        // A jump that does not reach its page within the share says how far it is.
        let far = window(numbers(1000, 7, |_| true), Some(&keys), Resume::default(), 100, 10, true, usize::MAX).unwrap();
        assert_eq!((far.items.len(), far.unskipped, far.stopped), (0, 30, true));
    }

    fn resume(skip: usize) -> Resume {
        Resume { start: None, skip }
    }

    #[test]
    fn an_offset_is_never_reached_by_skipping_rows_nobody_saw() {
        let mut readings = Vec::new();
        // Nothing known: the first page, and a jump only where rows can be counted.
        assert_eq!(position(&readings, "a", 10, 0, true), Some((0, resume(0))));
        assert_eq!(position(&readings, "a", 10, 20, true), None);
        assert_eq!(position(&readings, "a", 10, 20, false), Some((0, resume(0))));
        // Full pages: offsets are row numbers, so the nearest position before counts the rest.
        record(&mut readings, "a", 10, 0, 10, Some(&resume(1)));
        record(&mut readings, "a", 10, 10, 10, Some(&resume(2)));
        assert_eq!(position(&readings, "a", 10, 20, true), Some((20, resume(2))));
        assert_eq!(position(&readings, "a", 10, 25, true), Some((20, resume(2))));
        assert_eq!(position(&readings, "a", 10, 9, true), Some((0, resume(0))));
        // Another page size has no position of its own: its rows are counted from the start.
        assert_eq!(position(&readings, "a", 5, 20, true), Some((0, resume(0))));
        // After a short page only the kept positions are known, at any page size.
        record(&mut readings, "a", 10, 20, 3, Some(&resume(3)));
        assert_eq!(position(&readings, "a", 10, 30, true), Some((30, resume(3))));
        assert_eq!(position(&readings, "a", 10, 23, true), Some((23, resume(3))));
        for (take, unknown) in [(10, 9), (10, 25), (10, 40), (5, 20), (5, 30)] {
            assert_eq!(position(&readings, "a", take, unknown, true), None, "{take} {unknown}");
            assert_eq!(position(&readings, "a", take, unknown, false), None, "{take} {unknown}");
        }
    }

    #[test]
    fn another_tab_does_not_forget_that_pages_were_short() {
        let mut readings = Vec::new();
        record(&mut readings, "a", 10, 0, 3, Some(&resume(1)));
        // The same text in another tab, with another page size and then with this one, all pages full or the last.
        for (take, returned, more) in [(5, 5, Some(resume(2))), (5, 5, None), (10, 10, Some(resume(3)))] {
            record(&mut readings, "a", take, 0, returned, more.as_ref());
            assert_eq!(position(&readings, "a", take, 30, true), None, "{take}");
        }
        assert_eq!(position(&readings, "a", 10, 10, true), Some((10, resume(3))));
    }

    #[test]
    fn nothing_is_kept_of_a_result_with_no_next_page() {
        let mut readings = Vec::new();
        for offset in [0, 10] {
            record(&mut readings, "a", 10, offset, 4, None);
        }
        assert!(readings.is_empty());
        // Statements that fit a page do not push out the one being paged.
        record(&mut readings, "paged", 10, 0, 10, Some(&resume(1)));
        for other in 0..100 {
            record(&mut readings, &other.to_string(), 10, 0, 1, None);
        }
        assert_eq!(position(&readings, "paged", 10, 10, true), Some((10, resume(1))));
    }

    #[test]
    fn the_positions_kept_are_bounded() {
        let mut readings = Vec::new();
        for offset in 0..200 {
            reading(&mut readings, "b").keep(1, offset, &resume(0));
        }
        assert_eq!(reading(&mut readings, "b").cursors.len(), MAX_CURSORS);
        // The statement unused longest is forgotten, and then is unknown.
        for other in 0..MAX_READINGS {
            record(&mut readings, &other.to_string(), 10, 0, 10, Some(&resume(0)));
        }
        assert_eq!(readings.len(), MAX_READINGS);
        assert_eq!(position(&readings, "b", 1, 199, true), None);
    }

    #[test]
    fn a_table_list_that_does_not_move_is_stopped() {
        let same = json!({"TableNames": ["a"], "LastEvaluatedTableName": "a"}).to_string();
        let (address, server) = crate::http::test_server::serve(vec![(200, same.clone()), (200, same.clone()), (200, same)]);
        let client = Client::new(crate::http::test_server::config(&address));
        let error = list_tables(&client, None, &|| false, |_| true, 10).unwrap_err();
        assert!(error.to_string().contains("same table name"), "{error}");
        assert_eq!(server.join().unwrap().len(), 2);
    }

    #[test]
    fn a_read_that_does_not_move_is_stopped() {
        let same = |_: Option<&Value>, _: Option<u64>| {
            Ok(Fetched { items: Vec::new(), next: Some(json!("again")), scanned: 0, bytes: 1 })
        };
        for filtered in [false, true] {
            let error = window(same, None, Resume::default(), 0, 10, filtered, usize::MAX).err().expect("an error");
            assert!(error.to_string().contains("same position"), "{error}");
        }
        // New tokens for ever and nothing in them: stopped too.
        let mut count = 0;
        let endless = |_: Option<&Value>, _: Option<u64>| {
            count += 1;
            Ok(Fetched { items: Vec::new(), next: Some(json!(count)), scanned: 0, bytes: 1 })
        };
        let stopped = window(endless, None, Resume::default(), 0, 10, false, usize::MAX).unwrap();
        assert!(stopped.stopped && stopped.items.is_empty());
        assert_eq!(stopped.more, Some(Resume { start: Some(json!(MAX_REQUESTS)), skip: 0 }));
    }

    /// Items that have none of the names asked for are `{}`: the page still has their columns, every cell of them marked
    /// missing, and the token of the page, whether or not the table may be described.
    #[test]
    fn a_page_of_items_without_the_names_keeps_its_columns_marks_and_token() {
        let described = json!({ "Table": crate::schema::test_table().description }).to_string();
        let denied = json!({"__type": "com.amazonaws.dynamodb.v20120810#AccessDeniedException", "message": "no"}).to_string();
        let sparse = json!({"Items": [{}, {}], "NextToken": "x"}).to_string();
        for first in [(200, described), (400, denied)] {
            let (address, server) = crate::http::test_server::serve(vec![first, (200, sparse.clone()), (200, sparse.clone())]);
            let connection = Connection::new(Client::new(crate::http::test_server::config(&address)));
            let parsed = statement::parse("SELECT d[0], rare FROM orders").expect("parsed");
            let Statement::Select(select) = &parsed.statement else { panic!("a select") };
            let request = request(0, json!({}));
            let output = read(&connection, &request, &parsed.text, select, None, 2, &|| false).expect("a page");
            let asked: Vec<String> = server.join().expect("the server").iter().map(|asked| asked.operation().to_owned()).collect();
            assert_eq!(asked, ["DescribeTable", "ExecuteStatement", "ExecuteStatement"]);
            assert_eq!((output.batch.num_rows(), output.flags.truncated), (2, true));
            let schema = output.batch.schema();
            let names: Vec<&str> = schema.fields().iter().map(|field| field.name().as_str()).collect();
            assert_eq!(names, ["d[0]", "rare"]);
            for field in schema.fields() {
                assert_eq!(field.metadata().get(MISSING_CELLS_METADATA).map(String::as_str), Some("03"), "{}", field.name());
            }
            assert!(schema.field(0).metadata().contains_key(NEXT_TOKEN_METADATA));
        }
    }
}
