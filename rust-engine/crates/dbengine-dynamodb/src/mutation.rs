//! Mutations under the shared SQL contract (`engine_driver_api::sql`): items by their primary key.
//!
//! | kind              | object | payload                          |
//! |-------------------|--------|----------------------------------|
//! | `insert`          | table  | one `SqlRowChange`, `op: insert` |
//! | `update`/`delete` | table  | one `SqlRowChange` with a `key`  |
//! | `batch`           | table  | `SqlBatch`: ordered changes      |
//!
//! * A `key` names the partition key and, when the table has one, the sort key, and nothing else.
//! * `insert` never replaces an item (`attribute_not_exists` on the key); an attribute given as
//!   `null` is left out, so the item does not have it.
//! * `update` says what it replaces: every column of `values` is in `original` (what was loaded) or in
//!   `original_missing`, else the request is refused. Before anything is written the items of all
//!   updates are read with a strongly consistent `BatchGetItem`; an item that is gone, or an edited
//!   attribute that no longer shows what was loaded, refuses the whole request. The write is then
//!   conditional on the exact typed values that were read, so a change in between fails it too.
//! * The new value takes the type of the value there is now (a number stays a number, a set a set);
//!   for a NULL or missing one, and for an insert, the key or index declaration, else the column type
//!   in `types`. A text with neither (a `null` or `mixed` column, or no `types`) takes the one type a
//!   sample of the table has the attribute in; without one it is a string only when it can be nothing
//!   else (not a number, `true`/`false`, `0x..` or JSON), and is refused otherwise. No type is
//!   guessed. A key attribute cannot be changed.
//! * One change is one `PutItem`, `UpdateItem` or `DeleteItem`. A `batch` of several is one
//!   `TransactWriteItems`: all of it or none, at most [`MAX_TRANSACTION`] changes, one per item.
//!   More is refused before anything is sent.
//! * A write is sent once. When its outcome is not known it is `mutation.commit_unknown`.

use crate::http::{self, random, Area, Client, DdbError, Retry};
use crate::plan::Expression;
use crate::schema::{self, items_of_value, Table};
use crate::value::{self, base64_of_hex, from_json, has_key, nests_typed, parts, Item, Tag};
use crate::Connection;
use engine_driver_kit::api::sql::{codes, SqlBatch, SqlRowChange, SqlRowOp};
use engine_driver_kit::api::MutationRequest;
use engine_driver_kit::{BackendError, MutationOutcome, OperationGuard};
use serde_json::{json, Map, Value};
use std::cell::OnceCell;
use std::collections::BTreeSet;

/// The most one `TransactWriteItems` takes.
pub(crate) const MAX_TRANSACTION: usize = 100;
/// The most one `BatchGetItem` takes.
const KEYS_PER_READ: usize = 100;
/// Requests one lot of keys is read with: a reply holds 16 MB at most, and the keys the server was
/// too busy for come back to be asked again.
const READ_ROUNDS: u32 = 32;

fn bad_request(message: impl Into<String>) -> BackendError {
    BackendError::with_code(codes::MUTATION_BAD_REQUEST, message)
}

fn invalid(message: impl Into<String>) -> BackendError {
    BackendError::with_code(codes::MUTATION_INVALID_VALUE, message)
}

/// A request after validation of its shape (no network).
#[derive(Debug, PartialEq)]
pub(crate) struct Request {
    pub table: String,
    pub changes: Vec<SqlRowChange>,
}

impl Request {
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
            other => {
                return Err(BackendError::with_code(
                    codes::MUTATION_UNSUPPORTED,
                    format!("unsupported mutation kind `{other}`"),
                ))
            }
        };
        if changes.len() > MAX_TRANSACTION {
            return Err(bad_request(format!(
                "DynamoDB applies at most {MAX_TRANSACTION} changes at once and {} are staged: apply fewer; nothing was sent",
                changes.len()
            )));
        }
        let table = request
            .object
            .clone()
            .filter(|table| !table.is_empty())
            .ok_or_else(|| bad_request("missing table (object)"))?;
        for change in &changes {
            match change.op {
                SqlRowOp::Update if change.values.is_empty() => {
                    return Err(bad_request("nothing to update: values is empty"));
                }
                SqlRowOp::Update | SqlRowOp::Delete if change.key.is_empty() => return Err(bad_request("key is empty")),
                _ => {}
            }
            if change.op == SqlRowOp::Update {
                // Never an unconditional write.
                for name in change.values.keys() {
                    match (change.original.contains_key(name), change.original_missing.contains(name)) {
                        (true, false) | (false, true) => {}
                        (true, true) => {
                            return Err(bad_request(format!("`{name}` is in both `original` and `original_missing`")))
                        }
                        (false, false) => {
                            return Err(bad_request(format!(
                                "an update says what it replaces: `{name}` is in neither `original` nor `original_missing`; nothing was sent"
                            )))
                        }
                    }
                }
            }
        }
        Ok(Self { table, changes })
    }
}

/// One change as the API takes it.
#[derive(Debug, PartialEq)]
pub(crate) struct Write {
    pub op: SqlRowOp,
    pub key: Item,
    /// `PutItem`, `UpdateItem` or `DeleteItem` (and its member of a transaction).
    pub body: Map<String, Value>,
}

impl Write {
    fn api(&self) -> (&'static str, &'static str) {
        match self.op {
            SqlRowOp::Insert => ("PutItem", "Put"),
            SqlRowOp::Update => ("UpdateItem", "Update"),
            SqlRowOp::Delete => ("DeleteItem", "Delete"),
        }
    }
}

fn key_item(table: &Table, key: &Map<String, Value>) -> Result<Item, BackendError> {
    let names = table.keys.names();
    if key.len() != names.len() || !names.iter().all(|name| key.contains_key(name)) {
        return Err(bad_request(format!(
            "the key of `{}` is ({}), nothing else",
            table.name,
            names.join(", ")
        )));
    }
    table
        .keys
        .attrs()
        .map(|attr| {
            let value = &key[&attr.name];
            if value.is_null() {
                return Err(invalid(format!("the key attribute `{}` is never null", attr.name)));
            }
            let value = from_json(value, Some(attr.tag)).map_err(|error| invalid(format!("`{}`: {error}", attr.name)))?;
            Ok((attr.name.clone(), value))
        })
        .collect()
}

/// The key of the item a change is of: an insert's is among its values.
fn key_of_change(change: &SqlRowChange, table: &Table) -> Result<Item, BackendError> {
    if change.op != SqlRowOp::Insert {
        return key_item(table, &change.key);
    }
    let key = table
        .keys
        .names()
        .into_iter()
        .map(|name| match change.values.get(&name) {
            Some(value) if !value.is_null() => Ok((name, value.clone())),
            _ => Err(invalid(format!("an insert needs the key attribute `{name}`"))),
        })
        .collect::<Result<Map<_, _>, _>>()?;
    key_item(table, &key)
}

/// Items of the table, read the first time a value of no known type needs them, once for a request.
pub(crate) struct Sample<'a> {
    read: &'a dyn Fn() -> Result<Vec<Item>, BackendError>,
    items: OnceCell<Vec<Item>>,
}

impl<'a> Sample<'a> {
    pub(crate) fn new(read: &'a dyn Fn() -> Result<Vec<Item>, BackendError>) -> Self {
        Self { read, items: OnceCell::new() }
    }

    /// The one type the sampled items have `name` in; NULLs tell none.
    fn tag(&self, name: &str) -> Result<Option<Tag>, BackendError> {
        let items = match self.items.get() {
            Some(items) => items,
            None => {
                let read = (self.read)()?;
                self.items.get_or_init(|| read)
            }
        };
        let mut found = None;
        for (tag, _) in items.iter().filter_map(|item| parts(item.get(name)?)) {
            if tag != Tag::Null && found.replace(tag).is_some_and(|seen| seen != tag) {
                return Ok(None);
            }
        }
        Ok(found)
    }
}

/// Whether `text` could be meant as something else than a string.
fn may_be_typed(text: &str) -> bool {
    let text = text.trim();
    value::number(text).is_some()
        || text.eq_ignore_ascii_case("true")
        || text.eq_ignore_ascii_case("false")
        || text.starts_with("0x")
        || text.starts_with("0X")
        || text.starts_with(['{', '['])
}

/// The value to write to `name`, in the type of the value there is now; for a NULL or missing one, and
/// for a new item, the type its declaration or its column says, else the one the table has it in.
fn typed(
    table: &Table,
    change: &SqlRowChange,
    name: &str,
    value: &Value,
    held: Option<&Value>,
    sample: &Sample<'_>,
) -> Result<Value, BackendError> {
    if value.is_null() {
        return Ok(json!({"NULL": true}));
    }
    let held = held.and_then(parts).map(|(tag, _)| tag).filter(|tag| *tag != Tag::Null);
    let mut tag = held.or_else(|| table.declared(name));
    if tag.is_none() {
        if let Some(label) = change.types.get(name) {
            // `null` and `mixed` columns have no one type.
            tag = Tag::of_label(label).ok_or_else(|| bad_request(format!("`{name}`: `{label}` is no column type")))?;
        }
    }
    // A number, a boolean, a list or an object says its own type; a text is never stored by guess.
    if let (None, Some(text)) = (tag, value.as_str()) {
        tag = match sample.tag(name)? {
            Some(tag) => Some(tag),
            None if may_be_typed(text) => {
                return Err(invalid(format!(
                    "the type of `{name}` cannot be told (its column has none, and the items sampled have none or several) and the text could be more than a string: write it with PartiQL, where the type is explicit"
                )))
            }
            None => Some(Tag::S),
        };
    }
    from_json(value, tag).map_err(|error| invalid(format!("`{name}`: {error}")))
}

/// Whether `held` is what was loaded: the text a page shows for it, a NULL being `null`.
fn as_loaded(loaded: &Value, held: &Value) -> bool {
    match (loaded, value::text(held)) {
        (Value::Null, shown) => shown.is_none(),
        (_, None) => false,
        (Value::String(loaded), Some(shown)) => {
            *loaded == *shown
                || matches!(parts(held), Some((Tag::B, content)) if base64_of_hex(loaded).as_deref() == content.as_str())
        }
        // A boolean or a number sent as one: its text is its JSON.
        (loaded, Some(shown)) => {
            let text = loaded.to_string();
            *shown == *text
        }
    }
}

fn gone(key: &Item) -> BackendError {
    BackendError::with_code(
        codes::MUTATION_NO_ROWS_AFFECTED,
        format!("the item with {} was deleted since it was loaded", describe_key(key)),
    )
}

/// Validates one change against the table and, for an update, `current`: the item as it is now.
/// Nothing is sent.
pub(crate) fn prepare(
    change: &SqlRowChange,
    table: &Table,
    current: Option<&Item>,
    sample: &Sample<'_>,
) -> Result<Write, BackendError> {
    let mut expression = Expression::default();
    let mut body = Map::new();
    body.insert("TableName".into(), json!(table.name));
    let key = key_of_change(change, table)?;
    match change.op {
        SqlRowOp::Insert => {
            let item = change
                .values
                .iter()
                .filter(|(_, value)| !value.is_null())
                .map(|(name, value)| Ok((name.clone(), typed(table, change, name, value, None, sample)?)))
                .collect::<Result<Item, BackendError>>()?;
            let name = expression.name(&table.keys.partition.name);
            body.insert("ConditionExpression".into(), json!(format!("attribute_not_exists({name})")));
            body.insert("Item".into(), Value::Object(item));
        }
        SqlRowOp::Delete => {
            let name = expression.name(&table.keys.partition.name);
            body.insert("ConditionExpression".into(), json!(format!("attribute_exists({name})")));
            body.insert("Key".into(), Value::Object(key.clone()));
        }
        SqlRowOp::Update => {
            let current = current.ok_or_else(|| gone(&key))?;
            let partition = expression.name(&table.keys.partition.name);
            let mut conditions = vec![format!("attribute_exists({partition})")];
            let mut sets = Vec::with_capacity(change.values.len());
            for (name, value) in &change.values {
                if table.keys.contains(name) {
                    return Err(invalid(format!(
                        "`{name}` is part of the key and cannot be changed: delete the item and insert it again"
                    )));
                }
                let held = current.get(name);
                let unchanged = match (change.original.get(name), held) {
                    (Some(loaded), Some(held)) => as_loaded(loaded, held),
                    (Some(_), None) => false,
                    // In `original_missing`.
                    (None, held) => held.is_none(),
                };
                if !unchanged {
                    return Err(BackendError::with_code(
                        codes::MUTATION_NO_ROWS_AFFECTED,
                        format!(
                            "`{name}` of the item with {} was changed since it was loaded: reload and edit it again",
                            describe_key(&key)
                        ),
                    ));
                }
                if held.is_some_and(nests_typed) {
                    return Err(BackendError::with_code(
                        codes::MUTATION_VALUE_NOT_EDITABLE,
                        format!("`{name}` holds binary values or sets, which JSON text cannot write back: change it with PartiQL"),
                    ));
                }
                let new = typed(table, change, name, value, held, sample)?;
                let attribute = expression.name(name);
                sets.push(format!("{attribute} = {}", expression.value(new)));
                conditions.push(match held {
                    None => format!("attribute_not_exists({attribute})"),
                    Some(held) if matches!(parts(held), Some((Tag::Null, _))) => {
                        format!("attribute_type({attribute}, {})", expression.value(json!({"S": "NULL"})))
                    }
                    Some(held) => format!("{attribute} = {}", expression.value(held.clone())),
                });
            }
            body.insert("UpdateExpression".into(), json!(format!("SET {}", sets.join(", "))));
            body.insert("ConditionExpression".into(), json!(conditions.join(" AND ")));
            body.insert("Key".into(), Value::Object(key.clone()));
        }
    }
    expression.into_request(&mut body);
    body.insert("ReturnValuesOnConditionCheckFailure".into(), json!("ALL_OLD"));
    Ok(Write { op: change.op, key, body })
}

/// The items of `keys` as they are now: their key and the `attributes`, strongly consistent.
fn read_current(
    client: &Client,
    table: &Table,
    keys: &[&Item],
    attributes: &BTreeSet<&str>,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<Item>, DdbError> {
    let mut expression = Expression::default();
    let projection: Vec<String> = attributes.iter().map(|name| expression.name(name)).collect();
    let mut read = Map::new();
    read.insert("ConsistentRead".into(), json!(true));
    read.insert("ProjectionExpression".into(), json!(projection.join(", ")));
    expression.into_request(&mut read);
    let mut items = Vec::with_capacity(keys.len());
    for lot in keys.chunks(KEYS_PER_READ) {
        let mut pending: Vec<Value> = lot.iter().map(|key| Value::Object((*key).clone())).collect();
        let (mut rounds, mut idle) = (0, 0);
        while !pending.is_empty() {
            if rounds == READ_ROUNDS {
                return Err(DdbError::Protocol(
                    "the items as they are now could not be read: the server kept leaving keys out; nothing was sent".into(),
                ));
            }
            rounds += 1;
            let asked = pending.len();
            let mut read = read.clone();
            read.insert("Keys".into(), Value::Array(std::mem::take(&mut pending)));
            let request = json!({"RequestItems": Map::from_iter([(table.name.clone(), Value::Object(read))])});
            let mut reply = client.call("BatchGetItem", &request, Retry::Read, cancelled)?;
            items.extend(items_of_value(reply.value["Responses"][&table.name].take()));
            if let Value::Array(left) = reply.value["UnprocessedKeys"][&table.name]["Keys"].take() {
                pending = left;
            }
            // Nothing read at all: the table is throttled.
            if pending.len() >= asked {
                idle += 1;
                http::pause(idle, cancelled)?;
            }
        }
    }
    Ok(items)
}

fn describe_key(key: &Item) -> String {
    key.iter()
        .map(|(name, value)| format!("{name} = {}", value::text(value).unwrap_or_default()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Why the condition of `write` did not hold; `held` is the item there is, when the server sent it.
fn condition_failed(write: &Write, held: Option<&Value>) -> BackendError {
    let key = describe_key(&write.key);
    match (write.op, held) {
        (SqlRowOp::Insert, _) => BackendError::with_code(codes::MUTATION_FAILED, format!("an item with {key} already exists")),
        (SqlRowOp::Update, Some(_)) => BackendError::with_code(
            codes::MUTATION_NO_ROWS_AFFECTED,
            format!("the item with {key} was changed since it was loaded: reload and edit it again"),
        ),
        (SqlRowOp::Update, None) => gone(&write.key),
        (SqlRowOp::Delete, _) => {
            BackendError::with_code(codes::MUTATION_NO_ROWS_AFFECTED, format!("there is no item with {key}"))
        }
    }
}

/// The error of a write that was sent (or was about to be).
fn write_failed(error: DdbError, writes: &[Write]) -> BackendError {
    if error.outcome_unknown() {
        return BackendError::with_code(
            codes::MUTATION_COMMIT_UNKNOWN,
            format!("the change may have been applied: reload the data ({error})"),
        );
    }
    let numbered = |index: usize, error: BackendError| {
        let code = error.code.unwrap_or_default();
        BackendError::with_code(code, format!("change {index}: {}; nothing was applied", error.message))
    };
    if let DdbError::Service { code, body, .. } = &error {
        if code == "ConditionalCheckFailedException" {
            if let [write] = writes {
                return condition_failed(write, body.get("Item"));
            }
        }
        // A cancelled transaction says why, change by change.
        if code == "TransactionCanceledException" {
            let reasons = body["CancellationReasons"].as_array().map(Vec::as_slice).unwrap_or_default();
            for (index, (reason, write)) in reasons.iter().zip(writes).enumerate() {
                match reason["Code"].as_str() {
                    None | Some("None") => {}
                    Some("ConditionalCheckFailed") => return numbered(index, condition_failed(write, reason.get("Item"))),
                    Some(other) => {
                        let message = reason["Message"].as_str().unwrap_or(other);
                        return numbered(index, BackendError::with_code(codes::MUTATION_FAILED, format!("{message} ({other})")));
                    }
                }
            }
        }
    }
    error.into_backend(Area::Mutation)
}

/// `error` about change `index` of `count`, before anything was sent.
fn refused(index: usize, count: usize, error: BackendError) -> BackendError {
    if count == 1 {
        return error;
    }
    let code = error.code.unwrap_or_default();
    BackendError::with_code(code, format!("change {index}: {}; nothing was sent", error.message))
}

pub(crate) fn mutate(
    connection: &Connection,
    request: &MutationRequest,
    operation: &mut OperationGuard<'_>,
) -> Result<MutationOutcome, BackendError> {
    let plan = Request::parse(request)?;
    connection.check_open(Area::Mutation)?;
    let guard = connection.lock(Area::Mutation)?;
    let active = operation.activate(guard)?;
    let cancelled = || active.cancel_requested();
    let client = &connection.client;
    let table = schema::load(client, &plan.table, &cancelled).map_err(|error| {
        if error.code() == "ResourceNotFoundException" {
            bad_request(format!("`{}` does not exist", plan.table))
        } else {
            error.into_backend(Area::Mutation)
        }
    })?;
    let count = plan.changes.len();
    let keys = plan
        .changes
        .iter()
        .enumerate()
        .map(|(index, change)| key_of_change(change, &table).map_err(|error| refused(index, count, error)))
        .collect::<Result<Vec<_>, _>>()?;
    for (index, key) in keys.iter().enumerate() {
        if let Some(other) = keys[..index].iter().position(|other| has_key(other, key)) {
            return Err(bad_request(format!(
                "changes {other} and {index} address the same item: a transaction takes one change per item; nothing was sent"
            )));
        }
    }
    let updates = || plan.changes.iter().zip(&keys).filter(|(change, _)| change.op == SqlRowOp::Update);
    let edited: Vec<&Item> = updates().map(|(_, key)| key).collect();
    let current = if edited.is_empty() {
        Vec::new()
    } else {
        let attributes = updates()
            .flat_map(|(change, _)| change.values.keys().map(String::as_str))
            .chain(table.keys.attrs().map(|attr| attr.name.as_str()))
            .collect();
        read_current(client, &table, &edited, &attributes, &cancelled).map_err(|error| error.into_backend(Area::Mutation))?
    };
    let read_sample = || match schema::sample(client, &table.name, &cancelled) {
        Ok(items) => Ok(items),
        // An account may write items it may not scan: nothing is learned, and nothing guessed.
        Err(error) if error.code() == "AccessDeniedException" => Ok(Vec::new()),
        Err(error) => Err(error.into_backend(Area::Mutation)),
    };
    let sample = Sample::new(&read_sample);
    let writes = plan
        .changes
        .iter()
        .zip(&keys)
        .enumerate()
        .map(|(index, (change, key))| {
            let item = current.iter().find(|item| has_key(item, key));
            prepare(change, &table, item, &sample).map_err(|error| refused(index, count, error))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let result = match writes.as_slice() {
        [write] => client.call(write.api().0, &Value::Object(write.body.clone()), Retry::Never, &cancelled),
        _ => {
            let items: Vec<Value> = writes
                .iter()
                .map(|write| Value::Object(Map::from_iter([(write.api().1.to_owned(), Value::Object(write.body.clone()))])))
                .collect();
            // The token makes a request that reaches the server twice apply once.
            let token = format!("{:016x}{:016x}", random(), random());
            let body = json!({"TransactItems": items, "ClientRequestToken": token});
            client.call("TransactWriteItems", &body, Retry::Never, &cancelled)
        }
    };
    result.map_err(|error| write_failed(error, &writes))?;
    Ok(MutationOutcome::new(writes.len() as u64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::test_server::{config, serve};
    use crate::schema::test_table;
    use engine_driver_kit::api::OperationId;

    fn items(value: Value) -> Vec<Item> {
        serde_json::from_value(value).unwrap()
    }

    /// The item `a` / 1 as it is now.
    fn current() -> Item {
        items(json!([{
            "pk": {"S": "a"}, "sk": {"N": "1"}, "total": {"N": "5"}, "tags": {"SS": ["y", "x"]}, "gone": {"NULL": true},
            "bytes": {"B": "Cv8="}, "raw": {"M": {"b": {"B": "Cv8="}}}
        }]))
        .remove(0)
    }

    fn change(value: Value) -> SqlRowChange {
        serde_json::from_value(value).unwrap()
    }

    /// `prepare` with a table whose sample is `sampled`.
    fn with_sample(change: &SqlRowChange, current: Option<&Item>, sampled: Value) -> Result<Write, BackendError> {
        let read = || Ok(items(sampled.clone()));
        prepare(change, &test_table(), current, &Sample::new(&read))
    }

    fn update(values: Value, original: Value, original_missing: Value, types: Value) -> Result<Write, BackendError> {
        let change = change(json!({
            "op": "update", "key": {"pk": "a", "sk": "1"}, "values": values,
            "original": original, "original_missing": original_missing, "types": types
        }));
        with_sample(&change, Some(&current()), json!([]))
    }

    fn prepared(value: Value) -> Result<Write, BackendError> {
        with_sample(&change(value), Some(&current()), json!([]))
    }

    fn code(result: Result<Write, BackendError>) -> String {
        result.expect_err("a refusal").code.unwrap().into_owned()
    }

    #[test]
    fn an_update_is_conditional_on_the_values_it_read() {
        let write = update(
            json!({"total": "7", "tags": "[\"z\"]", "gone": "g", "note": "n"}),
            json!({"total": "5", "tags": "[\"x\",\"y\"]", "gone": null}),
            json!(["note"]),
            json!({"gone": "string", "note": "string"}),
        )
        .unwrap();
        assert_eq!(
            Value::Object(write.body),
            json!({
                "TableName": "orders",
                "Key": {"pk": {"S": "a"}, "sk": {"N": "1"}},
                "UpdateExpression": "SET #a1 = :v0, #a2 = :v2, #a3 = :v4, #a4 = :v6",
                "ConditionExpression": "attribute_exists(#a0) AND #a1 = :v1 AND #a2 = :v3 AND attribute_type(#a3, :v5) AND attribute_not_exists(#a4)",
                "ExpressionAttributeNames": {"#a0": "pk", "#a1": "total", "#a2": "tags", "#a3": "gone", "#a4": "note"},
                "ExpressionAttributeValues": {
                    ":v0": {"N": "7"}, ":v1": {"N": "5"}, ":v2": {"SS": ["z"]}, ":v3": {"SS": ["y", "x"]},
                    ":v4": {"S": "g"}, ":v5": {"S": "NULL"}, ":v6": {"S": "n"}
                },
                "ReturnValuesOnConditionCheckFailure": "ALL_OLD"
            })
        );
        // Binary is loaded as hex, either case.
        assert!(update(json!({"bytes": "0x01"}), json!({"bytes": "0x0AFF"}), json!([]), json!({})).is_ok());
    }

    #[test]
    fn a_value_that_is_no_longer_what_was_loaded_refuses_the_edit() {
        let refused = |original: Value, missing: Value| {
            let name = original.as_object().unwrap().keys().next().cloned().unwrap_or_else(|| missing[0].as_str().unwrap().to_owned());
            let values = Value::Object(Map::from_iter([(name, json!("1"))]));
            let error = update(values, original, missing, json!({})).expect_err("a refusal");
            assert_eq!(error.code.as_deref(), Some(codes::MUTATION_NO_ROWS_AFFECTED), "{}", error.message);
            assert!(error.message.contains("changed since it was loaded"), "{}", error.message);
        };
        refused(json!({"total": "4"}), json!([]));
        // Loaded NULL or missing, holding a value now, and the other way round.
        refused(json!({"total": null}), json!([]));
        refused(json!({}), json!(["total"]));
        refused(json!({"note": "x"}), json!([]));
        refused(json!({"gone": "NULL"}), json!([]));
        refused(json!({}), json!(["gone"]));
        let gone = with_sample(
            &change(json!({"op": "update", "key": {"pk": "a", "sk": "1"}, "values": {"total": "1"}, "original": {"total": "5"}})),
            None,
            json!([]),
        )
        .unwrap_err();
        assert!(gone.message.contains("was deleted"), "{}", gone.message);
    }

    #[test]
    fn a_null_or_missing_value_takes_the_type_its_column_says() {
        let written = |value: Value, types: Value| {
            update(json!({"gone": value}), json!({"gone": null}), json!([]), types).map(|write| write.body["ExpressionAttributeValues"][":v0"].clone())
        };
        assert_eq!(written(json!("7"), json!({"gone": "decimal"})).unwrap(), json!({"N": "7"}));
        assert_eq!(written(json!("0x01"), json!({"gone": "binary"})).unwrap(), json!({"B": "AQ=="}));
        assert_eq!(written(json!("true"), json!({"gone": "boolean"})).unwrap(), json!({"BOOL": true}));
        assert_eq!(written(json!("[\"a\"]"), json!({"gone": "set<string>"})).unwrap(), json!({"SS": ["a"]}));
        // A number, a boolean or an object says its own type.
        assert_eq!(written(json!(7), json!({})).unwrap(), json!({"N": "7"}));
        assert_eq!(written(json!(true), json!({"gone": "mixed"})).unwrap(), json!({"BOOL": true}));
        assert_eq!(written(Value::Null, json!({})).unwrap(), json!({"NULL": true}));
        assert_eq!(written(json!("7"), json!({"gone": "number"})).unwrap_err().code.as_deref(), Some(codes::MUTATION_BAD_REQUEST));
        assert_eq!(written(json!("x"), json!({"gone": "decimal"})).unwrap_err().code.as_deref(), Some(codes::MUTATION_INVALID_VALUE));
    }

    #[test]
    fn a_text_of_no_type_takes_the_table_s_type_or_is_a_string_only_when_it_can_be_nothing_else() {
        let written = |text: &str, types: Value, sampled: Value| {
            let edit = change(json!({
                "op": "update", "key": {"pk": "a", "sk": "1"}, "values": {"gone": text}, "original": {"gone": null}, "types": types
            }));
            with_sample(&edit, Some(&current()), sampled).map(|write| write.body["ExpressionAttributeValues"][":v0"].clone())
        };
        let numbers = json!([{"gone": {"N": "1"}}, {"gone": {"NULL": true}}, {}]);
        let several = json!([{"gone": {"N": "1"}}, {"gone": {"S": "x"}}]);
        for label in [json!({}), json!({"gone": "null"}), json!({"gone": "mixed"})] {
            assert_eq!(written("5", label.clone(), numbers.clone()).unwrap(), json!({"N": "5"}));
            assert_eq!(written("many", label.clone(), numbers.clone()).unwrap_err().code.as_deref(), Some(codes::MUTATION_INVALID_VALUE));
            for sampled in [json!([]), several.clone(), json!([{"gone": {"NULL": true}}])] {
                for text in ["5", " -1.5e3 ", "true", "FALSE", "0x0a", "0X", "{\"a\":1}", " [1]"] {
                    let error = written(text, label.clone(), sampled.clone()).unwrap_err();
                    assert_eq!(error.code.as_deref(), Some(codes::MUTATION_INVALID_VALUE), "{text}");
                    assert!(error.message.contains("`gone`") && error.message.contains("PartiQL"), "{}", error.message);
                }
                for text in ["many", "", "yes", "5 apples", "nil", "x0"] {
                    assert_eq!(written(text, label.clone(), sampled.clone()).unwrap(), json!({ "S": text }), "{text}");
                }
            }
        }
        // A column type needs no sample.
        assert_eq!(written("5", json!({"gone": "decimal"}), json!([{"gone": {"S": "x"}}])).unwrap(), json!({"N": "5"}));
    }

    #[test]
    fn an_insert_without_types_goes_the_same_way_and_the_table_is_sampled_once() {
        let reads = std::cell::Cell::new(0);
        let read = || {
            reads.set(reads.get() + 1);
            Ok(items(json!([{"total": {"N": "1"}, "note": {"S": "x"}}])))
        };
        let sample = Sample::new(&read);
        let insert = |values: Value| prepare(&change(json!({"op": "insert", "values": values})), &test_table(), None, &sample);
        let write = insert(json!({"pk": "n", "sk": "3", "total": "7", "note": "8", "other": "text", "city": "9"})).unwrap();
        assert_eq!(
            write.body["Item"],
            json!({"pk": {"S": "n"}, "sk": {"N": "3"}, "total": {"N": "7"}, "note": {"S": "8"}, "other": {"S": "text"}, "city": {"S": "9"}})
        );
        assert_eq!(code(insert(json!({"pk": "n", "sk": "4", "other": "7"}))), "mutation.invalid_value");
        assert_eq!(reads.get(), 1);
        // Keys and index keys are declared: nothing to sample.
        let unread = || -> Result<Vec<Item>, BackendError> { panic!("not needed") };
        let declared = json!({"op": "insert", "values": {"pk": "n", "sk": "5", "at": "1"}});
        assert!(prepare(&change(declared), &test_table(), None, &Sample::new(&unread)).is_ok());
    }

    #[test]
    fn a_number_key_written_another_way_finds_its_item() {
        let change = change(json!({
            "op": "update", "key": {"pk": "a", "sk": "1.0"}, "values": {"total": "7"}, "original": {"total": "5"}
        }));
        let key = key_of_change(&change, &test_table()).unwrap();
        assert!(has_key(&current(), &key));
    }

    #[test]
    fn an_update_that_does_not_say_what_it_replaces_is_refused() {
        let request = |change: Value| {
            Request::parse(&MutationRequest {
                operation_id: OperationId(1),
                kind: "update".into(),
                database: None,
                object: Some("t".into()),
                identity: json!({}),
                payload: change,
            })
        };
        for change in [
            json!({"op": "update", "key": {"pk": "a"}, "values": {"n": "1"}}),
            json!({"op": "update", "key": {"pk": "a"}, "values": {"n": "1", "m": "2"}, "original": {"n": "0"}}),
            json!({"op": "update", "key": {"pk": "a"}, "values": {"n": "1"}, "original": {"n": "0"}, "original_missing": ["n"]}),
        ] {
            assert_eq!(request(change).unwrap_err().code.as_deref(), Some(codes::MUTATION_BAD_REQUEST));
        }
        assert!(request(json!({"op": "update", "key": {"pk": "a"}, "values": {"n": "1"}, "original_missing": ["n"]})).is_ok());
    }

    #[test]
    fn what_cannot_be_written_is_refused_before_it_is_sent() {
        let edit = |values: Value, original: Value| update(values, original, json!([]), json!({}));
        assert_eq!(code(edit(json!({"pk": "b"}), json!({"pk": "a"}))), "mutation.invalid_value");
        assert_eq!(code(edit(json!({"total": "many"}), json!({"total": "5"}))), "mutation.invalid_value");
        assert_eq!(code(edit(json!({"raw": "{}"}), json!({"raw": "{\"b\":\"0x0aff\"}"}))), "mutation.value_not_editable");
        assert_eq!(code(prepared(json!({"op": "delete", "key": {"pk": "a"}}))), "mutation.bad_request");
        assert_eq!(code(prepared(json!({"op": "delete", "key": {"pk": "a", "sk": "1", "total": "5"}}))), "mutation.bad_request");
        assert_eq!(code(prepared(json!({"op": "delete", "key": {"pk": "a", "sk": null}}))), "mutation.invalid_value");
        assert_eq!(code(prepared(json!({"op": "insert", "values": {"pk": "a", "sk": null}}))), "mutation.invalid_value");
    }

    #[test]
    fn an_insert_never_replaces_takes_column_types_and_leaves_nulls_out() {
        let write = prepared(json!({
            "op": "insert", "values": {"pk": "n", "sk": "3", "total": "1.50", "city": "Hue", "note": null}, "types": {"total": "decimal"}
        }))
        .unwrap();
        assert_eq!(
            write.body["Item"],
            json!({"pk": {"S": "n"}, "sk": {"N": "3"}, "total": {"N": "1.50"}, "city": {"S": "Hue"}})
        );
        assert_eq!(write.body["ConditionExpression"], "attribute_not_exists(#a0)");
    }

    #[test]
    fn keys_left_unread_are_asked_again() {
        let reply = |items: Value, left: Value| (200, json!({"Responses": {"orders": items}, "UnprocessedKeys": left}).to_string());
        let second = json!({"pk": {"S": "b"}, "sk": {"N": "2"}});
        let (address, server) = serve(vec![
            reply(json!([{"pk": {"S": "a"}, "sk": {"N": "1"}}]), json!({"orders": {"Keys": [second]}})),
            // Nothing at all: a pause, then again.
            reply(json!([]), json!({"orders": {"Keys": [second]}})),
            reply(json!([second]), json!({})),
        ]);
        let client = Client::new(config(&address));
        let keys = items(json!([{"pk": {"S": "a"}, "sk": {"N": "1"}}, second]));
        let found = read_current(&client, &test_table(), &keys.iter().collect::<Vec<_>>(), &BTreeSet::from(["pk", "total"]), &|| false).unwrap();
        assert_eq!(found.len(), 2);
        let asked = server.join().unwrap();
        assert_eq!(asked.len(), 3);
        let first = &asked[0].body["RequestItems"]["orders"];
        assert_eq!((first["ConsistentRead"].as_bool(), first["ProjectionExpression"].as_str()), (Some(true), Some("#a0, #a1")));
        assert_eq!(first["Keys"].as_array().unwrap().len(), 2);
        assert_eq!(asked[2].body["RequestItems"]["orders"]["Keys"], json!([second]));
    }

    #[test]
    fn a_batch_over_the_limit_is_refused_before_anything() {
        let request = |count: usize| MutationRequest {
            operation_id: OperationId(1),
            kind: "batch".into(),
            database: None,
            object: Some("t".into()),
            identity: json!({}),
            payload: json!({"changes": vec![json!({"op": "delete", "key": {"pk": "a"}}); count]}),
        };
        assert_eq!(Request::parse(&request(100)).unwrap().changes.len(), 100);
        let error = Request::parse(&request(101)).unwrap_err();
        assert_eq!(error.code.as_deref(), Some(codes::MUTATION_BAD_REQUEST));
        assert!(error.message.contains("101") && error.message.contains("nothing was sent"), "{}", error.message);
    }

    #[test]
    fn a_failed_condition_says_what_happened() {
        let write = |op: &str| {
            match op {
                "insert" => prepared(json!({"op": "insert", "values": {"pk": "a", "sk": 1}})),
                "update" => update(json!({"total": "1"}), json!({"total": "5"}), json!([]), json!({})),
                _ => prepared(json!({"op": "delete", "key": {"pk": "a", "sk": 1}})),
            }
            .unwrap()
        };
        let service = |code: &str, body: Value| DdbError::Service { status: 400, code: code.into(), message: "m".into(), body };
        let one = |op, body| write_failed(service("ConditionalCheckFailedException", body), &[write(op)]);
        assert_eq!(one("insert", json!({})).code.as_deref(), Some("mutation.failed"));
        assert!(one("update", json!({"Item": {}})).message.contains("changed since"));
        assert!(one("update", json!({})).message.contains("was deleted"));
        assert_eq!(one("delete", json!({})).code.as_deref(), Some("mutation.no_rows_affected"));
        let writes = [write("insert"), write("update")];
        let cancelled = write_failed(
            service("TransactionCanceledException", json!({"CancellationReasons": [{"Code": "None"}, {"Code": "ConditionalCheckFailed", "Item": {}}]})),
            &writes,
        );
        assert_eq!(cancelled.code.as_deref(), Some("mutation.no_rows_affected"));
        assert!(cancelled.message.starts_with("change 1:") && cancelled.message.ends_with("nothing was applied"), "{}", cancelled.message);
        for unknown in [DdbError::NoReply("reset".into()), DdbError::Cancelled { sent: true }, service_fault()] {
            assert_eq!(write_failed(unknown, &writes).code.as_deref(), Some("mutation.commit_unknown"));
        }
        assert_eq!(write_failed(DdbError::Cancelled { sent: false }, &writes).code.as_deref(), Some("mutation.cancelled"));
        assert_eq!(write_failed(DdbError::NotSent("x".into()), &writes).code.as_deref(), Some("mutation.failed"));
    }

    fn service_fault() -> DdbError {
        DdbError::Service { status: 500, code: "InternalServerError".into(), message: String::new(), body: Value::Null }
    }
}
