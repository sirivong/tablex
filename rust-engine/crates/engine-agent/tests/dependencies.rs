//! `object_dependencies` through the tool layer against in-memory fakes: the catalog rows become
//! graded items, the table's foreign keys and triggers come from its description, a catalog the
//! server lacks is a note and not a failure, a column is checked, MongoDB views are read from
//! `listCollections`, and every kind of connection answers or says why not.

use engine_agent::ports::RunRequest;
use engine_agent::result::{QueryResult, ResultColumn};
use engine_agent::table::{ColumnDescription, TableDescription};
use engine_agent::testing::{connection, Behavior, FakeCatalog, FakeProvider, FakeSession};
use engine_agent::{AgentAccess, AgentError, ConnectionKind, ToolLayer, ToolOutcome};
use engine_driver_api::sql::{TableColumn, TableForeignKey, TableProperties, TableTrigger};
use serde_json::{json, Value};
use std::sync::Arc;

fn table_of(rows: Vec<Vec<&str>>) -> QueryResult {
    QueryResult {
        columns: vec![ResultColumn { name: "c".into(), data_type: "text".into() }],
        row_count: rows.len(),
        rows: rows.into_iter().map(|row| row.into_iter().map(str::to_owned).collect()).collect(),
        truncated: false,
        truncation: None,
        cells_truncated: 0,
        affected_rows: None,
        row_limit: 100,
        read_only_enforced: true,
        elapsed_ms: 1,
        paging: Default::default(),
    }
}

fn description(name: &str) -> TableDescription {
    TableDescription {
        name: name.into(),
        database: Some("main".into()),
        schema: None,
        columns: vec![ColumnDescription { name: "id".into(), data_type: "integer".into(), nullable: false, primary_key: true, default: None, comment: None }],
        primary_key: vec!["id".into()],
        unique_columns: Vec::new(),
        indexes: Vec::new(),
        foreign_keys: Vec::new(),
        ddl: None,
        ddl_truncated: false,
    }
}

fn properties() -> TableProperties {
    TableProperties {
        columns: vec![
            TableColumn { name: "id".into(), data_type: "integer".into(), nullable: false, primary_key: true, ..TableColumn::default() },
            TableColumn { name: "customer_id".into(), data_type: "integer".into(), nullable: true, ..TableColumn::default() },
        ],
        foreign_keys: Some(vec![TableForeignKey {
            name: "orders_customer_fk".into(),
            table: "orders".into(),
            columns: vec!["customer_id".into()],
            referenced_table: "customers".into(),
            referenced_columns: vec!["id".into()],
            on_update: None,
            on_delete: None,
            definition: None,
        }]),
        references: Some(vec![TableForeignKey {
            name: "items_order_fk".into(),
            table: "items".into(),
            columns: vec!["order_id".into()],
            referenced_table: "orders".into(),
            referenced_columns: vec!["id".into()],
            on_update: None,
            on_delete: None,
            definition: None,
        }]),
        triggers: Some(vec![TableTrigger { name: "orders_audit".into(), timing: Some("AFTER".into()), events: vec!["INSERT".into()], enabled: Some(true), definition: None }]),
        ..TableProperties::default()
    }
}

struct Rig {
    layer: ToolLayer,
    session: Arc<FakeSession>,
}

fn rig(kind: ConnectionKind, access: AgentAccess) -> Rig {
    let session = FakeSession::new(kind).arc();
    session.tables.lock().unwrap().push(description("orders"));
    session.properties.lock().unwrap().insert("orders".into(), properties());
    session.set_behavior(Behavior::Script(Box::new(|request: &RunRequest<'_>, _| {
        // The catalog of views (PostgreSQL's) and the text search of routines.
        if request.text.contains("pg_proc") {
            return Ok(table_of(vec![
                vec!["used_by", "routine", "public", "refresh()", "text", "BEGIN UPDATE orders SET id = id; END"],
                vec!["used_by", "routine", "public", "other()", "text", "SELECT 1 FROM orders_archive"],
            ]));
        }
        if request.text.contains("pg_depend") {
            return Ok(table_of(vec![vec!["used_by", "view", "public", "v_orders", "catalog", "SELECT id FROM public.orders"]]));
        }
        if request.text.contains("VIEW_TABLE_USAGE") {
            return Err(AgentError::driver("query.failed", "Table 'information_schema.VIEW_TABLE_USAGE' doesn't exist", false));
        }
        Ok(table_of(vec![]))
    })));
    let provider = FakeProvider::new().with_session("c", Arc::clone(&session));
    let catalog = FakeCatalog::new(vec![connection("c", kind, Some(access))]);
    let layer = ToolLayer::new(catalog, provider, "test").with_server_tools();
    // Refused at access `off`: the tests of it look at what the call itself says.
    let _ = layer.call("open_session", json!({"connection_id": "c"}));
    Rig { layer, session }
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

type Row = (String, String, String, String);

fn summary(result: &Value) -> Vec<Row> {
    result["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| (item["direction"].as_str().unwrap().into(), item["kind"].as_str().unwrap().into(), item["name"].as_str().unwrap().into(), item["grade"].as_str().unwrap().into()))
        .collect()
}

fn item(direction: &str, kind: &str, name: &str, grade: &str) -> Row {
    (direction.into(), kind.into(), name.into(), grade.into())
}

#[test]
fn the_catalog_the_foreign_keys_and_the_triggers_become_graded_items_surest_first() {
    let rig = rig(ConnectionKind::PostgreSql, AgentAccess::Read);
    let found = ok(rig.layer.call("object_dependencies", json!({"connection_id": "c", "name": "orders", "database": "main"})));
    assert_eq!(
        summary(&found),
        [
            item("uses", "foreign_key", "customers", "certain"),
            item("used_by", "foreign_key", "items", "certain"),
            item("used_by", "view", "v_orders", "certain"),
            item("used_by", "trigger", "orders_audit", "certain"),
            item("used_by", "routine", "refresh()", "possible"),
        ],
        "{found}"
    );
    assert_eq!((found["object_kind"].as_str(), found["truncated"].as_bool(), found["count"].as_u64()), (Some("table"), Some(false), Some(5)));
    // orders_archive is another name: the routine that holds only that is not an item.
    assert!(!found.to_string().contains("other()"));
    // Every statement it ran was read-only.
    assert!(rig.session.read_only_runs.lock().unwrap().iter().all(|read_only| *read_only));
}

#[test]
fn min_grade_keeps_the_items_at_least_that_sure() {
    let rig = rig(ConnectionKind::PostgreSql, AgentAccess::Read);
    let certain = ok(rig.layer.call("object_dependencies", json!({"connection_id": "c", "name": "orders", "database": "main", "min_grade": "certain"})));
    assert!(summary(&certain).iter().all(|item| item.3 == "certain"));
    assert_eq!(certain["count"], 4);
}

#[test]
fn a_catalog_view_the_server_lacks_is_a_note_and_the_rest_is_still_answered() {
    let rig = rig(ConnectionKind::MySql, AgentAccess::Read);
    let found = ok(rig.layer.call("object_dependencies", json!({"connection_id": "c", "name": "orders", "database": "main"})));
    let notes = found["notes"].as_array().unwrap();
    assert_eq!(notes.len(), 1, "{found}");
    assert!(notes[0].as_str().unwrap().contains("dependency catalog") && notes[0].as_str().unwrap().contains("VIEW_TABLE_USAGE"), "{notes:?}");
    assert_eq!(summary(&found).len(), 3, "the foreign keys and the trigger still answer: {found}");
}

#[test]
fn a_table_the_driver_cannot_describe_in_full_is_a_note_and_a_missing_one_is_an_error() {
    let rig = rig(ConnectionKind::PostgreSql, AgentAccess::Read);
    rig.session.properties.lock().unwrap().clear();
    let found = ok(rig.layer.call("object_dependencies", json!({"connection_id": "c", "name": "orders", "database": "main"})));
    assert!(found["notes"][0].as_str().unwrap().contains("foreign keys and triggers were not read"), "{found}");
    assert_eq!(code(&rig.layer.call("object_dependencies", json!({"connection_id": "c", "name": "ghost", "database": "main"}))), "describe.not_found");
}

#[test]
fn a_column_must_exist_and_narrows_the_foreign_keys() {
    let rig = rig(ConnectionKind::PostgreSql, AgentAccess::Read);
    let found = ok(rig.layer.call("object_dependencies", json!({"connection_id": "c", "name": "orders", "database": "main", "column": "customer_id"})));
    assert_eq!(found["column"], "customer_id");
    assert!(summary(&found).contains(&item("uses", "foreign_key", "customers", "certain")), "{found}");
    assert!(!summary(&found).iter().any(|item| item.2 == "items"), "the key into orders.id does not involve customer_id");
    assert_eq!(code(&rig.layer.call("object_dependencies", json!({"connection_id": "c", "name": "orders", "database": "main", "column": "nope"}))), "agent.invalid_arguments");
}

#[test]
fn it_needs_read_access_and_a_name_that_can_be_put_in_a_literal() {
    let rig = rig(ConnectionKind::PostgreSql, AgentAccess::SchemaOnly);
    assert_eq!(code(&rig.layer.call("object_dependencies", json!({"connection_id": "c", "name": "orders", "database": "main"}))), "agent.access_denied");
    let rig = self::rig(ConnectionKind::PostgreSql, AgentAccess::Read);
    rig.session.tables.lock().unwrap().push(description("o'k"));
    assert_eq!(code(&rig.layer.call("object_dependencies", json!({"connection_id": "c", "name": "o'k", "database": "main"}))), "agent.invalid_arguments");
    assert_eq!(code(&rig.layer.call("object_dependencies", json!({"connection_id": "c", "name": " ", "database": "main"}))), "agent.invalid_arguments");
}

#[test]
fn a_mongodb_view_is_found_by_its_source_and_its_lookups_and_a_column_is_refused() {
    let rig = rig(ConnectionKind::MongoDb, AgentAccess::Read);
    rig.session.set_mongo(|_, command, _| {
        assert!(command.get("listCollections").is_some(), "{command}");
        Ok(json!({"ok": 1, "cursor": {"id": {"$numberLong": "0"}, "ns": "x.$cmd.listCollections", "firstBatch": [
            {"name": "orders", "type": "collection", "options": {}},
            {"name": "customers", "type": "collection", "options": {}},
            {"name": "open_orders", "type": "view", "options": {"viewOn": "orders", "pipeline": [{"$lookup": {"from": "customers", "localField": "c", "foreignField": "_id", "as": "c"}}]}}
        ]}}))
    });
    let found = ok(rig.layer.call("object_dependencies", json!({"connection_id": "c", "name": "orders", "database": "main"})));
    assert_eq!(summary(&found), [item("used_by", "view", "open_orders", "certain")]);
    assert_eq!(found["object_kind"], "collection");
    let view = ok(rig.layer.call("object_dependencies", json!({"connection_id": "c", "name": "open_orders", "database": "main"})));
    assert_eq!(summary(&view), [item("uses", "collection", "customers", "certain"), item("uses", "collection", "orders", "certain")]);
    assert_eq!(code(&rig.layer.call("object_dependencies", json!({"connection_id": "c", "name": "orders", "database": "main", "column": "a"}))), "agent.invalid_arguments");
    assert_eq!(code(&rig.layer.call("object_dependencies", json!({"connection_id": "c", "name": "ghost", "database": "main"}))), "describe.not_found");
}

#[test]
fn every_kind_of_connection_answers_or_says_why_not() {
    for kind in ConnectionKind::ALL {
        let rig = rig(kind, AgentAccess::Read);
        let outcome = rig.layer.call("object_dependencies", json!({"connection_id": "c", "name": "orders", "database": "main"}));
        match kind {
            ConnectionKind::Redis => {
                assert_eq!(code(&outcome), "agent.unsupported", "{kind:?}");
                let ToolOutcome::Failure(error) = outcome else { unreachable!() };
                assert!(error.message.contains("not applicable to Redis"), "{}", error.message);
            }
            // The fake has no `listCollections` script.
            ConnectionKind::MongoDb => assert_ne!(code(&outcome), "ok", "{kind:?}"),
            // NATS has no tables: the tools of a SQL connection say they are not for it. DynamoDB has nothing that refers
            // to a table.
            ConnectionKind::Nats | ConnectionKind::Dynamodb => assert_eq!(code(&outcome), "agent.unsupported", "{kind:?}"),
            _ => assert_eq!(code(&outcome), "ok", "{kind:?}: {outcome:?}"),
        }
    }
}
