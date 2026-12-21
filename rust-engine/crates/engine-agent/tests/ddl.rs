//! `get_ddl` through the tool layer against in-memory fakes: a table's text, a routine's source, an
//! index (printed by the driver, or composed), a MongoDB collection as JSON, what Redis says, and
//! the access it needs. Every kind of connection either answers or says why not.

use engine_agent::table::{ColumnDescription, IndexDescription, TableDescription};
use engine_agent::testing::{connection, FakeCatalog, FakeProvider, FakeSession};
use engine_agent::{AgentAccess, ConnectionKind, ToolLayer, ToolOutcome};
use engine_driver_api::sql::{SchemaObjectKind, SchemaObjectRef};
use serde_json::{json, Value};
use std::sync::Arc;

fn table(name: &str, ddl: Option<&str>, indexes: Vec<IndexDescription>) -> TableDescription {
    TableDescription {
        name: name.into(),
        database: Some("main".into()),
        schema: None,
        columns: vec![ColumnDescription { name: "id".into(), data_type: "integer".into(), nullable: false, primary_key: true, default: None, comment: None }],
        primary_key: vec!["id".into()],
        unique_columns: Vec::new(),
        indexes,
        foreign_keys: Vec::new(),
        ddl: ddl.map(str::to_owned),
        ddl_truncated: false,
    }
}

fn index(name: &str, columns: &[&str], unique: bool, definition: Option<&str>) -> IndexDescription {
    IndexDescription { name: name.into(), columns: columns.iter().map(|c| (*c).to_owned()).collect(), unique, definition: definition.map(str::to_owned) }
}

fn rig(kind: ConnectionKind, access: AgentAccess) -> (ToolLayer, Arc<FakeSession>) {
    let session = FakeSession::new(kind).arc();
    {
        let mut tables = session.tables.lock().unwrap();
        tables.push(table("orders", Some("CREATE TABLE orders (id integer PRIMARY KEY, note text DEFAULT 'password=hunter2xyz')"), vec![
            index("orders_note_idx", &["note"], false, Some("CREATE INDEX orders_note_idx ON orders USING btree (note)")),
            index("orders_a_b", &["a", "b"], true, None),
        ]));
        tables.push(table("bare", None, Vec::new()));
        let mut routines = session.routines.lock().unwrap();
        routines.push((
            SchemaObjectRef { database: Some("main".into()), schema: None, kind: SchemaObjectKind::Function, name: "total".into(), arguments: None, table: None, identity: None },
            "CREATE FUNCTION total() RETURNS int AS $$ SELECT 1 $$".into(),
        ));
        routines.push((
            SchemaObjectRef { database: Some("main".into()), schema: None, kind: SchemaObjectKind::Sequence, name: "orders_seq".into(), arguments: None, table: None, identity: None },
            "CREATE SEQUENCE orders_seq".into(),
        ));
    }
    let provider = FakeProvider::new().with_session("c", Arc::clone(&session));
    let catalog = FakeCatalog::new(vec![connection("c", kind, Some(access))]);
    let layer = ToolLayer::new(catalog, provider, "test").with_server_tools();
    // Access `off` refuses the open: the tests of it look at what the call itself says.
    let _ = layer.call("open_session", json!({"connection_id": "c"}));
    (layer, session)
}

fn ok(outcome: ToolOutcome) -> Value {
    match outcome {
        ToolOutcome::Success(value) => value,
        ToolOutcome::Failure(error) => panic!("{error:?}"),
    }
}

fn code(outcome: &ToolOutcome) -> &str {
    outcome.code().unwrap_or("ok")
}

#[test]
fn a_table_a_routine_a_sequence_and_an_index_come_back_as_the_driver_prints_them() {
    let (layer, _) = rig(ConnectionKind::PostgreSql, AgentAccess::SchemaOnly);
    let table = ok(layer.call("get_ddl", json!({"connection_id": "c", "name": "orders"})));
    assert_eq!((table["kind"].as_str(), table["format"].as_str(), table["truncated"].as_bool()), (Some("table"), Some("sql"), Some(false)));
    assert!(table["ddl"].as_str().unwrap().starts_with("CREATE TABLE orders"));
    // A secret in a default never leaves.
    assert!(!table["ddl"].as_str().unwrap().contains("hunter2xyz"), "{table}");
    let function = ok(layer.call("get_ddl", json!({"connection_id": "c", "name": "total", "kind": "function"})));
    assert!(function["ddl"].as_str().unwrap().contains("CREATE FUNCTION total"));
    let sequence = ok(layer.call("get_ddl", json!({"connection_id": "c", "name": "orders_seq", "kind": "sequence"})));
    assert_eq!(sequence["ddl"], "CREATE SEQUENCE orders_seq");
    let printed = ok(layer.call("get_ddl", json!({"connection_id": "c", "name": "orders_note_idx", "kind": "index", "table": "orders"})));
    assert_eq!(printed["ddl"], "CREATE INDEX orders_note_idx ON orders USING btree (note)");
    assert!(printed.get("note").is_none());
    // A view is read through the same description.
    let view = ok(layer.call("get_ddl", json!({"connection_id": "c", "name": "orders", "kind": "view"})));
    assert_eq!(view["kind"], "view");
}

#[test]
fn an_index_the_driver_does_not_print_is_composed_for_the_engine_and_says_so() {
    for (kind, wanted) in [
        // MySQL names a table by its database.
        (ConnectionKind::MySql, "CREATE UNIQUE INDEX `orders_a_b` ON `main`.`orders` (`a`, `b`)"),
        (ConnectionKind::Mssql, "CREATE UNIQUE INDEX [orders_a_b] ON [orders] ([a], [b])"),
        (ConnectionKind::Sqlite, "CREATE UNIQUE INDEX \"orders_a_b\" ON \"orders\" (\"a\", \"b\")"),
    ] {
        let (layer, _) = rig(kind, AgentAccess::SchemaOnly);
        let composed = ok(layer.call("get_ddl", json!({"connection_id": "c", "name": "orders_a_b", "kind": "index", "table": "orders"})));
        assert_eq!(composed["ddl"], wanted, "{kind:?}");
        assert!(composed["note"].as_str().unwrap().contains("composed"), "{composed}");
    }
    let (layer, _) = rig(ConnectionKind::PostgreSql, AgentAccess::SchemaOnly);
    assert_eq!(code(&layer.call("get_ddl", json!({"connection_id": "c", "name": "orders_a_b", "kind": "index"}))), "agent.invalid_arguments");
    assert_eq!(code(&layer.call("get_ddl", json!({"connection_id": "c", "name": "nope", "kind": "index", "table": "orders"}))), "describe.not_found");
}

#[test]
fn a_missing_object_and_a_table_without_ddl_say_what_is_wrong() {
    let (layer, _) = rig(ConnectionKind::PostgreSql, AgentAccess::SchemaOnly);
    assert_eq!(code(&layer.call("get_ddl", json!({"connection_id": "c", "name": "ghost"}))), "describe.not_found");
    assert_eq!(code(&layer.call("get_ddl", json!({"connection_id": "c", "name": "bare"}))), "agent.unsupported");
    assert_eq!(code(&layer.call("get_ddl", json!({"connection_id": "c", "name": "ghost", "kind": "function"}))), "describe.not_found");
    assert_eq!(code(&layer.call("get_ddl", json!({"connection_id": "c", "name": "x", "kind": "collection"}))), "agent.invalid_arguments");
    assert_eq!(code(&layer.call("get_ddl", json!({"connection_id": "c", "name": ""}))), "agent.invalid_arguments");
}

#[test]
fn it_needs_schema_access_and_is_only_there_with_the_server_tools() {
    let (layer, _) = rig(ConnectionKind::PostgreSql, AgentAccess::Off);
    assert_eq!(code(&layer.call("get_ddl", json!({"connection_id": "c", "name": "orders"}))), "agent.access_denied");
    let (layer, _) = rig(ConnectionKind::PostgreSql, AgentAccess::SchemaOnly);
    assert_eq!(code(&layer.call("get_ddl", json!({"connection_id": "c", "name": "orders"}))), "ok");
    // Without `with_server_tools` the tool does not exist.
    let session = FakeSession::new(ConnectionKind::PostgreSql).arc();
    let plain = ToolLayer::new(FakeCatalog::new(vec![connection("c", ConnectionKind::PostgreSql, Some(AgentAccess::Read))]), FakeProvider::new().with_session("c", session), "test");
    assert_eq!(code(&plain.call("get_ddl", json!({"connection_id": "c", "name": "orders"}))), "agent.unknown_tool");
}

#[test]
fn a_mongodb_collection_is_its_options_validator_and_indexes_as_json_and_a_view_has_no_indexes() {
    let (layer, session) = rig(ConnectionKind::MongoDb, AgentAccess::SchemaOnly);
    session.set_mongo(|_, command, _| {
        let reply = |batch: Value| json!({"ok": 1, "cursor": {"id": {"$numberLong": "0"}, "ns": "x.y", "firstBatch": batch}});
        if command.get("listCollections").is_some() {
            return Ok(match command["filter"]["name"].as_str() {
                Some("orders") => reply(json!([{
                    "name": "orders", "type": "collection",
                    "options": {"capped": true, "size": {"$numberInt": "4096"}, "validator": {"$jsonSchema": {"required": ["total"]}}},
                    "idIndex": {"v": 2, "key": {"_id": 1}, "name": "_id_"}
                }])),
                Some("recent") => reply(json!([{"name": "recent", "type": "view", "options": {"viewOn": "orders", "pipeline": [{"$match": {"open": true}}]}}])),
                _ => reply(json!([])),
            });
        }
        if command.get("listIndexes").is_some() {
            return Ok(reply(json!([
                {"v": 2, "key": {"_id": 1}, "name": "_id_"},
                {"v": 2, "key": {"customer": 1}, "name": "customer_1", "unique": true}
            ])));
        }
        Err(engine_agent::AgentError::Unsupported("unexpected".into()))
    });
    let collection = ok(layer.call("get_ddl", json!({"connection_id": "c", "name": "orders", "database": "main"})));
    assert_eq!((collection["kind"].as_str(), collection["format"].as_str()), (Some("collection"), Some("json")));
    let parsed: Value = serde_json::from_str(collection["ddl"].as_str().unwrap()).unwrap();
    assert_eq!(parsed["options"]["capped"], true);
    assert_eq!(parsed["validator"]["$jsonSchema"]["required"][0], "total");
    assert_eq!(parsed["indexes"].as_array().unwrap().len(), 2);
    assert!(parsed["indexes"][1]["unique"] == true && parsed["indexes"][0].get("v").is_none());
    let view = ok(layer.call("get_ddl", json!({"connection_id": "c", "name": "recent", "database": "main"})));
    let parsed: Value = serde_json::from_str(view["ddl"].as_str().unwrap()).unwrap();
    assert_eq!((parsed["type"].as_str(), parsed["options"]["viewOn"].as_str()), (Some("view"), Some("orders")));
    assert_eq!(parsed["indexes"], json!([]));
    assert!(session.mongo_calls().iter().all(|(_, command)| command.get("listIndexes").is_none() || command["listIndexes"] != "recent"));
    assert_eq!(code(&layer.call("get_ddl", json!({"connection_id": "c", "name": "ghost", "database": "main"}))), "describe.not_found");
    assert_eq!(code(&layer.call("get_ddl", json!({"connection_id": "c", "name": "orders", "kind": "table", "database": "main"}))), "agent.invalid_arguments");
}

#[test]
fn every_kind_of_connection_answers_or_says_why_not() {
    for kind in ConnectionKind::ALL {
        let (layer, _) = rig(kind, AgentAccess::SchemaOnly);
        let outcome = layer.call("get_ddl", json!({"connection_id": "c", "name": "orders", "database": "main"}));
        match kind {
            // Redis: not applicable, with the reason.
            ConnectionKind::Redis => {
                assert_eq!(code(&outcome), "agent.unsupported", "{kind:?}");
                let ToolOutcome::Failure(error) = outcome else { unreachable!() };
                assert!(error.message.contains("Redis has no") || error.message.contains("not applicable"), "{}", error.message);
            }
            // MongoDB: the fake has no collection by that name and no script: the error is the fake's.
            ConnectionKind::MongoDb => assert_ne!(code(&outcome), "ok", "{kind:?}"),
            // NATS has no tables: the tools of a SQL connection say they are not for it.
            ConnectionKind::Nats => assert_eq!(code(&outcome), "agent.unsupported", "{kind:?}"),
            _ => assert_eq!(code(&outcome), "ok", "{kind:?}: {outcome:?}"),
        }
    }
}
