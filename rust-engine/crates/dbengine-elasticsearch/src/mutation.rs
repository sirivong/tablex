//! Mutations under the shared SQL contract (`engine_driver_api::sql`): document changes by `_id`.
//!
//! | kind              | database | object             | payload                          |
//! |-------------------|----------|--------------------|----------------------------------|
//! | `insert`          | cluster  | index / alias      | one `SqlRowChange`, `op: insert` |
//! | `update`/`delete` | cluster  | index / alias      | one `SqlRowChange` with a `key`  |
//! | `batch`           | cluster  | index / alias      | `SqlBatch`: ordered changes      |
//!
//! `object` is the index (or the alias with one write index) the documents are in; for a row of a
//! `_search` page, the row's `_index` is that index (`identity._index` is read when `object` is
//! absent).
//!
//! # What Elasticsearch and OpenSearch can and cannot do here
//!
//! * **A document is addressed by `_id`.** A `key` is exactly `{"_id": "<id>"}` (a number is its
//!   text; any other member is refused, and so is a null id). `values` are the fields to change,
//!   as dotted paths (`address.city`); they are written as nested objects and merged into the
//!   document (`_update` with `doc`), so the fields not named stay. An `insert` creates the
//!   document (`create`: it never replaces one): `values` may carry `_id` to choose the id,
//!   otherwise the server generates it, and `inserted_keys` reports it (`{"_id": ...}`) when a batch asks.
//! * **Values are typed here** from the index's mapping: a field that is not in the mapping is
//!   refused (`mutation.bad_request`, a typo would add a field), and so are `object`, `nested`,
//!   `geo_*`, multi-fields and every type that is not one JSON scalar
//!   (`mutation.value_not_editable`). A date written as `2024-01-31 10:20:30.123` is a UTC instant
//!   (the label of the column says `(utc)`); a `binary` takes `0x` and hex digits; a number or a
//!   boolean may arrive as text. A value the field cannot hold is `mutation.invalid_value` and
//!   nothing is written.
//! * **Data streams are append-only**: an `insert` into one works (`create` is the only operation
//!   they take), an `update` or `delete` is `mutation.unsupported`. Edit a backing index through
//!   its own name only if the cluster allows it; the driver does not try.
//! * **Visibility**: every request carries `refresh=true`: the change is visible to the next
//!   search, and the request never waits for the next scheduled refresh (`wait_for` hangs on an
//!   index whose refresh is off). One refresh per request, so a batch pays it once.
//! * A missing document is `mutation.no_rows_affected` (checked with one `_mget` before anything is
//!   written, in a batch as well; a key may address a document an earlier change of the batch
//!   creates). An update that changes nothing is a success (the document exists).
//!
//! # `batch` is validated, not atomic
//!
//! Elasticsearch has no transaction: a batch is one `_bulk` request, in which every item succeeds
//! or fails on its own. Every change is **validated first** (mapping, keys, values, that the
//! documents exist), so a bad batch changes nothing and is the plain error. When the server then
//! refuses some items, **the rest is applied**: that is `mutation.partially_applied`, with the
//! request's own change indexes (`applied: [..]; failed: [..]; not attempted: []`) and the first
//! refusal's reason. When every item failed, nothing is applied and the error is the plain one.
//! A request whose outcome is unknown (the connection broke, the wait was cut short) is
//! `mutation.commit_unknown`: the app must reload.

use crate::http::{Area, HttpError, Plane, Req};
use crate::mapping::{self, Field};
use crate::types::{kind_of, parse_timestamp, Kind};
use crate::EsConnection;
use engine_driver_kit::api::sql::{codes, SqlBatch, SqlRowChange, SqlRowOp};
use engine_driver_kit::api::MutationRequest;
use engine_driver_kit::{BackendError, MutationOutcome, OperationGuard};
use serde_json::{json, Map, Value};
use std::collections::HashSet;

fn bad_request(message: impl Into<String>) -> BackendError {
    BackendError::with_code(codes::MUTATION_BAD_REQUEST, message)
}

fn invalid(message: impl Into<String>) -> BackendError {
    BackendError::with_code(codes::MUTATION_INVALID_VALUE, message)
}

fn unsupported(message: impl Into<String>) -> BackendError {
    BackendError::with_code(codes::MUTATION_UNSUPPORTED, message)
}

/// A request after validation of its shape (no network).
#[derive(Debug, PartialEq)]
pub(crate) struct Plan {
    pub index: String,
    pub changes: Vec<SqlRowChange>,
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
        let index = request
            .object
            .clone()
            .filter(|object| !object.is_empty())
            .or_else(|| {
                request
                    .identity
                    .get("_index")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .ok_or_else(|| bad_request("missing index (object)"))?;
        mapping::segment(&index).map_err(bad_request)?;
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
            index,
            changes,
            batch: request.kind == "batch",
        })
    }
}

/// The `_id` a key names.
fn key_id(key: &Map<String, Value>, index: &str) -> Result<String, BackendError> {
    for name in key.keys() {
        if name != "_id" && name != "_index" {
            return Err(bad_request(format!(
                "a document is addressed by its `_id`; `{name}` is not part of a key"
            )));
        }
    }
    if let Some(named) = key.get("_index").and_then(Value::as_str) {
        if named != index {
            return Err(bad_request(format!(
                "the key names the index `{named}`, the request `{index}`"
            )));
        }
    }
    match key.get("_id") {
        Some(Value::String(id)) if !id.is_empty() && id.len() <= 512 => Ok(id.clone()),
        Some(Value::Number(id)) => Ok(id.to_string()),
        Some(Value::Null) => Err(bad_request("a null `_id` matches no document")),
        Some(_) => Err(bad_request("`_id` is a non-empty text of at most 512 bytes")),
        None => Err(bad_request("the key has no `_id`")),
    }
}

/// `text` (`0x` and hex digits) as base64.
fn hex_to_base64(text: &str) -> Option<String> {
    use base64::Engine as _;
    let digits = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X"))?;
    if digits.len() % 2 != 0 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let bytes: Vec<u8> = (0..digits.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&digits[at..at + 2], 16))
        .collect::<Result<_, _>>()
        .ok()?;
    Some(base64::engine::general_purpose::STANDARD.encode(bytes))
}

/// A date as the grid shows it (`2024-01-31 10:20:30.123`, UTC) in the ISO form the server reads.
fn iso_date(text: &str) -> Option<String> {
    let text = text.trim();
    parse_timestamp(text)?;
    let mut iso = text.replacen(' ', "T", 1);
    let clock = iso.split_once('T').map_or("", |(_, clock)| clock);
    if !clock.is_empty() && !clock.ends_with('Z') && !clock.contains(['+', '-']) {
        iso.push('Z');
    }
    Some(iso)
}

/// The JSON a field takes for `value`, or why it cannot.
pub(crate) fn prepare(field: &Field, value: &Value) -> Result<Value, BackendError> {
    if !field.is_editable() {
        return Err(BackendError::with_code(
            codes::MUTATION_VALUE_NOT_EDITABLE,
            format!(
                "`{}` ({}) cannot be written as text{}",
                field.name,
                field.ty,
                if field.multi { ": the server computes it from its parent field" } else { "" }
            ),
        ));
    }
    if value.is_null() {
        return Ok(Value::Null);
    }
    let wrong = |what: &str| invalid(format!("`{}` ({}) takes {what}, not `{value}`", field.name, field.ty));
    Ok(match kind_of(&field.ty) {
        Kind::Bool => match value {
            Value::Bool(_) => value.clone(),
            Value::String(text) if text.eq_ignore_ascii_case("true") => json!(true),
            Value::String(text) if text.eq_ignore_ascii_case("false") => json!(false),
            _ => return Err(wrong("true or false")),
        },
        Kind::I8 | Kind::I16 | Kind::I32 | Kind::I64 => match value {
            Value::Number(number) if number.is_i64() || number.is_u64() => value.clone(),
            Value::String(text) => json!(text.trim().parse::<i64>().map_err(|_| wrong("an integer"))?),
            _ => return Err(wrong("an integer")),
        },
        Kind::U64 => match value {
            Value::Number(number) if number.is_u64() => value.clone(),
            Value::String(text) => json!(text.trim().parse::<u64>().map_err(|_| wrong("an unsigned integer"))?),
            _ => return Err(wrong("an unsigned integer")),
        },
        Kind::F32 | Kind::F64 => match value {
            Value::Number(_) => value.clone(),
            Value::String(text) => json!(text
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|number| number.is_finite())
                .ok_or_else(|| wrong("a number"))?),
            _ => return Err(wrong("a number")),
        },
        Kind::Timestamp => match value {
            Value::String(text) => json!(iso_date(text).ok_or_else(|| wrong("an ISO date (2024-01-31 10:20:30.123, UTC)"))?),
            _ => return Err(wrong("an ISO date (2024-01-31 10:20:30.123, UTC)")),
        },
        Kind::Binary => match value {
            Value::String(text) => json!(hex_to_base64(text).ok_or_else(|| wrong("0x and an even number of hex digits"))?),
            _ => return Err(wrong("0x and an even number of hex digits")),
        },
        Kind::Text | Kind::ServerText => match value {
            Value::String(_) => value.clone(),
            other => json!(other.to_string()),
        },
    })
}

/// `{"a": {"b": 1}}` from the dotted path `a.b`.
fn set_path(target: &mut Map<String, Value>, path: &str, value: Value) {
    match path.split_once('.') {
        None => {
            target.insert(path.to_owned(), value);
        }
        Some((head, rest)) => {
            let entry = target
                .entry(head.to_owned())
                .or_insert_with(|| Value::Object(Map::new()));
            if !entry.is_object() {
                *entry = Value::Object(Map::new());
            }
            if let Value::Object(map) = entry {
                set_path(map, rest, value);
            }
        }
    }
}

fn document(
    fields: &[Field],
    values: &Map<String, Value>,
    index: &str,
    allow_id: bool,
) -> Result<(Option<String>, Map<String, Value>), BackendError> {
    let mut id = None;
    let mut doc = Map::new();
    for (name, value) in values {
        if allow_id && name == "_id" {
            id = Some(key_id(&Map::from_iter([(name.clone(), value.clone())]), index)?);
            continue;
        }
        let field = fields
            .iter()
            .find(|field| field.name == *name)
            .ok_or_else(|| bad_request(format!("`{name}` is not a field of `{index}`")))?;
        set_path(&mut doc, name, prepare(field, value)?);
    }
    Ok((id, doc))
}

/// One item of the `_bulk` request.
#[derive(Debug, PartialEq)]
pub(crate) enum Action {
    Create { id: Option<String>, doc: Map<String, Value> },
    Update { id: String, doc: Map<String, Value> },
    Delete { id: String },
}

pub(crate) fn actions(
    plan: &Plan,
    fields: &[Field],
) -> Result<Vec<Action>, BackendError> {
    plan.changes
        .iter()
        .map(|change| {
            Ok(match change.op {
                SqlRowOp::Insert => {
                    let (id, doc) = document(fields, &change.values, &plan.index, true)?;
                    Action::Create { id, doc }
                }
                SqlRowOp::Update => {
                    let id = key_id(&change.key, &plan.index)?;
                    let (_, doc) = document(fields, &change.values, &plan.index, false)?;
                    Action::Update { id, doc }
                }
                SqlRowOp::Delete => Action::Delete {
                    id: key_id(&change.key, &plan.index)?,
                },
            })
        })
        .collect()
}

/// The ids that must exist before the request: those an update or delete names that no earlier
/// insert of the request creates.
pub(crate) fn ids_to_find(actions: &[Action]) -> Vec<String> {
    let mut created = HashSet::new();
    let mut wanted = Vec::new();
    for action in actions {
        match action {
            Action::Create { id: Some(id), .. } => {
                created.insert(id.clone());
            }
            Action::Update { id, .. } | Action::Delete { id }
                if !created.contains(id) && !wanted.contains(id) =>
            {
                wanted.push(id.clone());
            }
            _ => {}
        }
    }
    wanted
}

pub(crate) fn bulk_body(index: &str, actions: &[Action]) -> String {
    let mut body = String::new();
    for action in actions {
        let (line, source) = match action {
            Action::Create { id, doc } => {
                let mut meta = json!({"_index": index});
                if let Some(id) = id {
                    meta["_id"] = json!(id);
                }
                (json!({"create": meta}), Some(Value::Object(doc.clone())))
            }
            Action::Update { id, doc } => (
                json!({"update": {"_index": index, "_id": id}}),
                Some(json!({"doc": doc})),
            ),
            Action::Delete { id } => (json!({"delete": {"_index": index, "_id": id}}), None),
        };
        body.push_str(&line.to_string());
        body.push('\n');
        if let Some(source) = source {
            body.push_str(&source.to_string());
            body.push('\n');
        }
    }
    body
}

/// What the server said of each item of a `_bulk` request.
#[derive(Debug, PartialEq)]
pub(crate) struct Items {
    /// The `_id` of every item that succeeded, `None` for one that failed.
    pub ids: Vec<Option<String>>,
    /// The error of every item that failed, by position.
    pub errors: Vec<(usize, BackendError)>,
}

pub(crate) fn read_items(reply: &Value) -> Result<Items, HttpError> {
    let items = reply
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| HttpError::Protocol("the bulk reply has no items".into()))?;
    let mut ids = Vec::new();
    let mut errors = Vec::new();
    for (position, item) in items.iter().enumerate() {
        let result = item
            .as_object()
            .and_then(|map| map.values().next())
            .ok_or_else(|| HttpError::Protocol("a bulk item is not an object".into()))?;
        let status = result.get("status").and_then(Value::as_u64).unwrap_or(0);
        if status >= 300 || result.get("error").is_some() {
            ids.push(None);
            errors.push((position, item_error(result, status)));
        } else {
            ids.push(result.get("_id").and_then(Value::as_str).map(str::to_owned));
        }
    }
    Ok(Items { ids, errors })
}

fn item_error(result: &Value, status: u64) -> BackendError {
    let kind = result
        .get("error")
        .and_then(|error| error.get("type"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let reason = result
        .get("error")
        .and_then(|error| error.get("reason"))
        .and_then(Value::as_str)
        .unwrap_or("the server refused the change");
    let text = if kind.is_empty() { reason.to_owned() } else { format!("{reason} ({kind})") };
    match (kind, status) {
        ("document_missing_exception", _) | (_, 404) => {
            BackendError::with_code(codes::MUTATION_NO_ROWS_AFFECTED, text)
        }
        ("mapper_parsing_exception" | "illegal_argument_exception" | "number_format_exception", _) => invalid(text),
        (_, 429 | 502 | 503 | 504) => BackendError::with_code(codes::MUTATION_FAILED, text).retryable(),
        _ => BackendError::with_code(codes::MUTATION_FAILED, text),
    }
}

fn list(indexes: &[usize]) -> String {
    indexes.iter().map(usize::to_string).collect::<Vec<_>>().join(", ")
}

/// The outcome of a bulk request whose items were read.
fn outcome(items: Items, batch: bool, wants_keys: bool) -> Result<MutationOutcome, BackendError> {
    let total = items.ids.len();
    if items.errors.is_empty() {
        let keys = items
            .ids
            .iter()
            .map(|id| {
                let mut key = Map::new();
                if let Some(id) = id {
                    key.insert("_id".into(), json!(id));
                }
                key
            })
            .collect();
        let outcome = MutationOutcome::new(total as u64);
        return Ok(if wants_keys { outcome.with_inserted_keys(keys) } else { outcome });
    }
    let failed: Vec<usize> = items.errors.iter().map(|(position, _)| *position).collect();
    let applied: Vec<usize> = (0..total).filter(|position| !failed.contains(position)).collect();
    let (_, first) = items.errors.into_iter().next().expect("an error");
    // Nothing applied (or one change): the plain error. Otherwise the rest IS applied.
    if applied.is_empty() || !batch {
        return Err(first);
    }
    Err(BackendError::with_code(
        codes::MUTATION_PARTIALLY_APPLIED,
        format!(
            "{}; applied: [{}]; failed: [{}]; not attempted: []",
            first.message,
            list(&applied),
            list(&failed)
        ),
    ))
}

pub(crate) fn mutate(
    connection: &EsConnection,
    request: &MutationRequest,
    operation: &mut OperationGuard<'_>,
) -> Result<MutationOutcome, BackendError> {
    let plan = Plan::parse(request)?;
    connection.check_open(Area::Mutation)?;
    let guard = connection.lock(Area::Mutation)?;
    let active = operation.activate(guard)?;
    let client = &connection.client;
    let (_mark, opaque) = connection
        .inflight
        .begin(active.operation_id(), client.nonce);
    let map = |error: HttpError| {
        connection
            .abandoned(Area::Mutation)
            .unwrap_or_else(|| error.into_backend(Area::Mutation, active.cancel_requested()))
    };
    if active.cancel_requested() {
        return Err(BackendError::with_code(codes::MUTATION_CANCELLED, "operation cancelled"));
    }
    let fields = mapping::load(client, &plan.index)
        .map_err(map)?
        .ok_or_else(|| bad_request(format!("`{}` does not exist", plan.index)))?;
    let actions = actions(&plan, &fields)?;
    if actions.iter().any(|action| !matches!(action, Action::Create { .. })) && is_data_stream(connection, &plan.index).map_err(map)? {
        return Err(unsupported(format!(
            "`{}` is a data stream: it is append-only, only an insert works",
            plan.index
        )));
    }
    let wanted = ids_to_find(&actions);
    if !wanted.is_empty() {
        if let Some(id) = first_missing(connection, &plan.index, &wanted).map_err(map)? {
            return Err(BackendError::with_code(
                codes::MUTATION_NO_ROWS_AFFECTED,
                format!("no document with `_id` `{id}` in `{}`", plan.index),
            ));
        }
    }
    if active.cancel_requested() {
        return Err(BackendError::with_code(codes::MUTATION_CANCELLED, "operation cancelled"));
    }
    let body = bulk_body(&plan.index, &actions);
    let reply = client.json(
        Plane::Query,
        "POST",
        "/_bulk?refresh=true",
        Req {
            body: Some(body.as_bytes()),
            ndjson: true,
            opaque: Some(&opaque),
        },
    );
    let reply = reply.map_err(|error| bulk_failure(connection, error, active.cancel_requested()))?;
    let items = read_items(&reply).map_err(map)?;
    outcome(items, plan.batch, request.wants_inserted_keys())
}

/// The error of a `_bulk` request that was sent. When the wait broke, the server may have applied
/// it: `mutation.commit_unknown`, also when the cancel's grace ran out (the connection is lost
/// then, and the abandon flag stays up, but the outcome is still unknown, not "not connected").
fn bulk_failure(connection: &EsConnection, error: HttpError, cancel_requested: bool) -> BackendError {
    if !error.outcome_unknown() {
        return error.into_backend(Area::Mutation, cancel_requested);
    }
    let message = if connection.abandoned(Area::Mutation).is_some() {
        format!(
            "the server did not react to the cancel and the request was dropped: it may have been applied; reconnect and reload the data ({error})"
        )
    } else {
        format!("the request may have been applied: reload the data ({error})")
    };
    BackendError::with_code(codes::MUTATION_COMMIT_UNKNOWN, message)
}

fn is_data_stream(connection: &EsConnection, name: &str) -> Result<bool, HttpError> {
    let path = format!("/_data_stream/{}", mapping::segment(name).map_err(HttpError::Protocol)?);
    match connection.client.meta("GET", &path, None) {
        Ok(reply) => Ok(reply
            .get("data_streams")
            .and_then(Value::as_array)
            .is_some_and(|list| !list.is_empty())),
        // No such stream (or a server without data streams): an ordinary index.
        Err(error) if error.status().is_some() => Ok(false),
        Err(error) => Err(error),
    }
}

/// The first of `ids` that is not a document of `index`.
fn first_missing(connection: &EsConnection, index: &str, ids: &[String]) -> Result<Option<String>, HttpError> {
    let path = format!(
        "/{}/_mget?_source=false",
        mapping::segment(index).map_err(HttpError::Protocol)?
    );
    let reply = connection
        .client
        .meta("POST", &path, Some(&json!({"ids": ids})))?;
    let docs = reply
        .get("docs")
        .and_then(Value::as_array)
        .ok_or_else(|| HttpError::Protocol("the _mget reply has no docs".into()))?;
    Ok(docs
        .iter()
        .find(|doc| doc.get("found").and_then(Value::as_bool) != Some(true))
        .map(|doc| doc.get("_id").and_then(Value::as_str).unwrap_or_default().to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http;
    use engine_driver_kit::api::OperationId;

    #[test]
    fn a_date_offset_with_a_multi_byte_character_is_no_date_and_no_panic() {
        for text in ["2024-01-31T10:20:30+a\u{e9}1", "2024-01-31 10:20:30-\u{e9}\u{e9}", "2024-01-31T10:20:30+0\u{e9}"] {
            assert_eq!(iso_date(text), None, "{text}");
        }
        assert_eq!(iso_date("2024-01-31 10:20:30.123").as_deref(), Some("2024-01-31T10:20:30.123Z"));
        assert_eq!(iso_date("2024-01-31T10:20:30+01:00").as_deref(), Some("2024-01-31T10:20:30+01:00"));
    }

    #[test]
    fn a_bad_date_is_an_invalid_value_before_anything_is_sent() {
        let field = Field { name: "at".into(), ty: "date".into(), multi: false };
        let error = prepare(&field, &json!("2024-01-31T10:20:30+a\u{e9}1")).unwrap_err();
        assert_eq!(error.code.as_deref(), Some(codes::MUTATION_INVALID_VALUE));
    }

    #[test]
    fn a_bulk_whose_wait_broke_is_commit_unknown_even_when_the_connection_was_abandoned() {
        let connection = EsConnection::new(http::test_client());
        let broke = || HttpError::Stream("reset".into());
        // The wait broke: the request may have been applied.
        let error = bulk_failure(&connection, broke(), false);
        assert_eq!(error.code.as_deref(), Some(codes::MUTATION_COMMIT_UNKNOWN));
        assert!(error.message.contains("reload"), "{}", error.message);
        // The cancel's grace ran out: the connection is lost, the outcome is still unknown.
        let (_mark, _) = connection.inflight.begin(OperationId(1), 0);
        let (generation, _) = connection.inflight.target(OperationId(1)).unwrap();
        connection.inflight.abandon(generation);
        assert!(connection.abandoned(Area::Mutation).is_some(), "the connection stays marked lost");
        let error = bulk_failure(&connection, broke(), true);
        assert_eq!(error.code.as_deref(), Some(codes::MUTATION_COMMIT_UNKNOWN));
        assert!(
            error.message.contains("may have been applied") && error.message.contains("reconnect"),
            "{}",
            error.message
        );
        // A refusal by the server is no unknown: nothing was applied.
        let refused = HttpError::Server { status: 400, kind: Some("x".into()), message: "bad".into() };
        assert_eq!(bulk_failure(&connection, refused, false).code.as_deref(), Some("mutation.failed"));
    }
}
