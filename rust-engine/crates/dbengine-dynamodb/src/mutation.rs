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
//! * `update` sets attributes, each with the attribute's own type (see `value::from_json`): a
//!   number stays a number, a set a set. It applies only while the item exists **and every edited
//!   attribute still holds what the driver last read of it** (or is still not there): an edit made
//!   on stale rows changes nothing. An item this connection has not read has only the existence to
//!   go by. A key attribute cannot be changed.
//! * One change is one `PutItem`, `UpdateItem` or `DeleteItem`. A `batch` of several is one
//!   `TransactWriteItems`: all of it or none, at most [`MAX_TRANSACTION`] changes, one per item.
//!   More is refused before anything is sent.
//! * A write is sent once. When its outcome is not known it is `mutation.commit_unknown`.

use crate::http::{random, Area, DdbError, Retry};
use crate::plan::Expression;
use crate::schema::{self, Table};
use crate::value::{self, from_json, nests_typed, parts, Item, Tag};
use crate::Connection;
use engine_driver_kit::api::sql::{codes, SqlBatch, SqlRowChange, SqlRowOp};
use engine_driver_kit::api::MutationRequest;
use engine_driver_kit::{BackendError, MutationOutcome, OperationGuard};
use serde_json::{json, Map, Value};
use std::collections::VecDeque;
use std::sync::Arc;

/// The most one `TransactWriteItems` takes.
pub(crate) const MAX_TRANSACTION: usize = 100;
/// Pages of items remembered per connection.
const MAX_PAGES: usize = 16;
/// Reply bytes the remembered pages came in; the newest page is kept whatever its size.
const MAX_BYTES: usize = 8 * 1024 * 1024;

/// The items read last, newest page first: an edit is conditional on what its row held.
#[derive(Default)]
pub(crate) struct Loaded {
    /// `(table, items, bytes)`.
    pages: VecDeque<(String, Arc<Vec<Item>>, usize)>,
}

impl Loaded {
    pub(crate) fn remember(&mut self, table: &str, items: Arc<Vec<Item>>, bytes: usize) {
        if items.is_empty() {
            return;
        }
        self.pages.push_front((table.to_owned(), items, bytes));
        let mut total = 0;
        let mut kept = 0;
        for (_, _, bytes) in &self.pages {
            total += bytes;
            if kept > 0 && (total > MAX_BYTES || kept == MAX_PAGES) {
                break;
            }
            kept += 1;
        }
        self.pages.truncate(kept);
    }

    fn items<'a, 'b: 'a>(&'a self, table: &'b str) -> impl Iterator<Item = &'a Item> {
        self.pages
            .iter()
            .filter(move |(name, _, _)| name == table)
            .flat_map(|(_, items, _)| items.iter())
    }

    /// The item with `key`, as last read.
    pub(crate) fn item<'a>(&'a self, table: &str, key: &Item) -> Option<&'a Item> {
        self.pages
            .iter()
            .filter(|(name, _, _)| name == table)
            .flat_map(|(_, items, _)| items.iter())
            .find(|item| key.iter().all(|(name, value)| item.get(name) == Some(value)))
    }

    /// The type of `attribute` in the items read, when they agree on one.
    pub(crate) fn tag(&self, table: &str, attribute: &str) -> Option<Tag> {
        let mut found = None;
        for (tag, _) in self.items(table).filter_map(|item| parts(item.get(attribute)?)) {
            match found {
                _ if tag == Tag::Null => {}
                None => found = Some(tag),
                Some(seen) if seen == tag => {}
                Some(_) => return None,
            }
        }
        found
    }
}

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
    /// The item as it is once written, when it is known whole.
    pub after: Option<Item>,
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

/// Validates one change against the table and what was read of it; nothing is sent.
pub(crate) fn prepare(change: &SqlRowChange, table: &Table, loaded: &Loaded) -> Result<Write, BackendError> {
    let mut expression = Expression::default();
    let mut body = Map::new();
    body.insert("TableName".into(), json!(table.name));
    let typed = |name: &str, value: &Value, known: Option<Tag>| {
        let key = table.keys.attrs().find(|attr| attr.name == name).map(|attr| attr.tag);
        // An index key attribute has one type too.
        let index = || {
            table
                .indexes
                .iter()
                .flat_map(|index| index.keys.attrs())
                .find(|attr| attr.name == name)
                .map(|attr| attr.tag)
        };
        let tag = key.or_else(index).or(known).or_else(|| loaded.tag(&table.name, name));
        from_json(value, tag).map_err(|error| invalid(format!("`{name}`: {error}")))
    };
    let (key, after) = match change.op {
        SqlRowOp::Insert => {
            let item = change
                .values
                .iter()
                .filter(|(_, value)| !value.is_null())
                .map(|(name, value)| Ok((name.clone(), typed(name, value, None)?)))
                .collect::<Result<Item, BackendError>>()?;
            let mut key = Item::new();
            for name in table.keys.names() {
                let value = item
                    .get(&name)
                    .ok_or_else(|| invalid(format!("an insert needs the key attribute `{name}`")))?;
                key.insert(name, value.clone());
            }
            let name = expression.name(&table.keys.partition.name);
            body.insert("ConditionExpression".into(), json!(format!("attribute_not_exists({name})")));
            body.insert("Item".into(), Value::Object(item.clone()));
            (key, Some(item))
        }
        SqlRowOp::Delete => {
            let key = key_item(table, &change.key)?;
            let name = expression.name(&table.keys.partition.name);
            body.insert("ConditionExpression".into(), json!(format!("attribute_exists({name})")));
            body.insert("Key".into(), Value::Object(key.clone()));
            (key, None)
        }
        SqlRowOp::Update => {
            let key = key_item(table, &change.key)?;
            let old = loaded.item(&table.name, &key);
            let mut after = old.cloned();
            let partition = expression.name(&table.keys.partition.name);
            let mut conditions = vec![format!("attribute_exists({partition})")];
            let mut sets = Vec::with_capacity(change.values.len());
            for (name, value) in &change.values {
                if table.keys.contains(name) {
                    return Err(invalid(format!(
                        "`{name}` is part of the key and cannot be changed: delete the item and insert it again"
                    )));
                }
                let held = old.and_then(|item| item.get(name));
                if held.is_some_and(nests_typed) {
                    return Err(BackendError::with_code(
                        codes::MUTATION_VALUE_NOT_EDITABLE,
                        format!("`{name}` holds binary values or sets, which JSON text cannot write back: change it with PartiQL"),
                    ));
                }
                let new = typed(name, value, held.and_then(parts).map(|(tag, _)| tag))?;
                let attribute = expression.name(name);
                sets.push(format!("{attribute} = {}", expression.value(new.clone())));
                match (old, held) {
                    (_, Some(held)) => conditions.push(format!("{attribute} = {}", expression.value(held.clone()))),
                    (Some(_), None) => conditions.push(format!("attribute_not_exists({attribute})")),
                    (None, None) => {}
                }
                if let Some(after) = &mut after {
                    after.insert(name.clone(), new);
                }
            }
            body.insert("UpdateExpression".into(), json!(format!("SET {}", sets.join(", "))));
            body.insert("ConditionExpression".into(), json!(conditions.join(" AND ")));
            body.insert("Key".into(), Value::Object(key.clone()));
            (key, after)
        }
    };
    expression.into_request(&mut body);
    body.insert("ReturnValuesOnConditionCheckFailure".into(), json!("ALL_OLD"));
    Ok(Write { op: change.op, key, body, after })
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
            format!("the item with {key} changed since it was read: reload and edit it again"),
        ),
        _ => BackendError::with_code(codes::MUTATION_NO_ROWS_AFFECTED, format!("there is no item with {key}")),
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
    let writes = {
        let state = connection.state();
        let writes = plan
            .changes
            .iter()
            .map(|change| prepare(change, &table, &state.loaded))
            .collect::<Result<Vec<_>, _>>()?;
        writes
    };
    for (index, write) in writes.iter().enumerate() {
        if let Some(other) = writes[..index].iter().position(|other| other.key == write.key) {
            return Err(bad_request(format!(
                "changes {other} and {index} address the same item: a transaction takes one change per item; nothing was sent"
            )));
        }
    }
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
    let affected = writes.len() as u64;
    let written: Vec<Item> = writes.into_iter().filter_map(|write| write.after).collect();
    let bytes = written.iter().map(|item| item.len() * 64).sum();
    connection.state().loaded.remember(&table.name, Arc::new(written), bytes);
    Ok(MutationOutcome::new(affected))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::test_table;
    use engine_driver_kit::api::OperationId;

    fn items(value: Value) -> Vec<Item> {
        serde_json::from_value(value).unwrap()
    }

    fn loaded() -> Loaded {
        let mut loaded = Loaded::default();
        loaded.remember(
            "orders",
            Arc::new(items(json!([{
                "pk": {"S": "a"}, "sk": {"N": "1"}, "total": {"N": "5"}, "tags": {"SS": ["x"]},
                "raw": {"M": {"b": {"B": "Cv8="}}}
            }]))),
            100,
        );
        loaded
    }

    fn change(value: Value) -> SqlRowChange {
        serde_json::from_value(value).unwrap()
    }

    fn prepared(value: Value) -> Result<Write, BackendError> {
        prepare(&change(value), &test_table(), &loaded())
    }

    fn code(result: Result<Write, BackendError>) -> String {
        result.expect_err("a refusal").code.unwrap().into_owned()
    }

    #[test]
    fn an_update_is_bound_to_the_key_and_to_what_was_read() {
        let write = prepared(json!({"op": "update", "key": {"pk": "a", "sk": "1"}, "values": {"total": "7", "tags": "[\"y\"]", "note": "n"}})).unwrap();
        assert_eq!(
            Value::Object(write.body),
            json!({
                "TableName": "orders",
                "Key": {"pk": {"S": "a"}, "sk": {"N": "1"}},
                "UpdateExpression": "SET #a1 = :v0, #a2 = :v2, #a3 = :v4",
                "ConditionExpression": "attribute_exists(#a0) AND #a1 = :v1 AND #a2 = :v3 AND attribute_not_exists(#a3)",
                "ExpressionAttributeNames": {"#a0": "pk", "#a1": "total", "#a2": "tags", "#a3": "note"},
                "ExpressionAttributeValues": {
                    ":v0": {"N": "7"}, ":v1": {"N": "5"}, ":v2": {"SS": ["y"]}, ":v3": {"SS": ["x"]}, ":v4": {"S": "n"}
                },
                "ReturnValuesOnConditionCheckFailure": "ALL_OLD"
            })
        );
        assert_eq!(write.after.unwrap()["total"], json!({"N": "7"}));
        // An item that was not read: only its existence is asked.
        let other = prepared(json!({"op": "update", "key": {"pk": "z", "sk": 2}, "values": {"total": "7"}})).unwrap();
        assert_eq!(other.body["ConditionExpression"], "attribute_exists(#a0)");
        // The type comes from the other items of the table.
        assert_eq!(other.body["ExpressionAttributeValues"], json!({":v0": {"N": "7"}}));
    }

    #[test]
    fn what_cannot_be_written_is_refused_before_it_is_sent() {
        let update = |values: Value| prepared(json!({"op": "update", "key": {"pk": "a", "sk": "1"}, "values": values}));
        assert_eq!(code(update(json!({"pk": "b"}))), "mutation.invalid_value");
        assert_eq!(code(update(json!({"total": "many"}))), "mutation.invalid_value");
        assert_eq!(code(update(json!({"raw": "{}"}))), "mutation.value_not_editable");
        assert_eq!(code(prepared(json!({"op": "delete", "key": {"pk": "a"}}))), "mutation.bad_request");
        assert_eq!(code(prepared(json!({"op": "delete", "key": {"pk": "a", "sk": "1", "total": "5"}}))), "mutation.bad_request");
        assert_eq!(code(prepared(json!({"op": "delete", "key": {"pk": "a", "sk": null}}))), "mutation.invalid_value");
        assert_eq!(code(prepared(json!({"op": "insert", "values": {"pk": "a", "sk": null}}))), "mutation.invalid_value");
    }

    #[test]
    fn an_insert_never_replaces_and_leaves_nulls_out() {
        let write = prepared(json!({"op": "insert", "values": {"pk": "n", "sk": 3, "total": "1.50", "city": "Hue", "note": null}})).unwrap();
        assert_eq!(
            write.body["Item"],
            json!({"pk": {"S": "n"}, "sk": {"N": "3"}, "total": {"N": "1.50"}, "city": {"S": "Hue"}})
        );
        assert_eq!(write.body["ConditionExpression"], "attribute_not_exists(#a0)");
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
        let write = |op: &str| prepared(match op {
            "insert" => json!({"op": "insert", "values": {"pk": "a", "sk": 1}}),
            "update" => json!({"op": "update", "key": {"pk": "a", "sk": 1}, "values": {"total": "1"}}),
            _ => json!({"op": "delete", "key": {"pk": "a", "sk": 1}}),
        })
        .unwrap();
        let service = |code: &str, body: Value| DdbError::Service { status: 400, code: code.into(), message: "m".into(), body };
        let one = |op, body| write_failed(service("ConditionalCheckFailedException", body), &[write(op)]);
        assert_eq!(one("insert", json!({})).code.as_deref(), Some("mutation.failed"));
        assert!(one("update", json!({"Item": {}})).message.contains("changed since"));
        assert!(one("update", json!({})).message.contains("no item"));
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

    #[test]
    fn the_remembered_pages_are_bounded_and_the_newest_wins() {
        let mut loaded = Loaded::default();
        let page = |total: &str| Arc::new(items(json!([{"pk": {"S": "a"}, "total": {"N": total}}])));
        let key = items(json!([{"pk": {"S": "a"}}])).remove(0);
        loaded.remember("t", page("1"), 10);
        loaded.remember("t", page("2"), 10);
        assert_eq!(loaded.item("t", &key).unwrap()["total"], json!({"N": "2"}));
        assert!(loaded.item("u", &key).is_none());
        for _ in 0..40 {
            loaded.remember("t", page("3"), 10);
        }
        assert_eq!(loaded.pages.len(), MAX_PAGES);
        loaded.remember("t", page("4"), MAX_BYTES + 1);
        assert_eq!(loaded.pages.len(), 1);
    }
}
