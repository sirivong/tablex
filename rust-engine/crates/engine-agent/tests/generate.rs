//! `generate_code` through the tool layer against in-memory fakes: a table's columns written as a
//! type of each language, the naming, what is refused (MongoDB, Redis, a table without columns) and
//! the access it needs. Every kind of connection answers or says why not.

use engine_agent::codegen::{Language, Naming};
use engine_agent::schema::spec;
use engine_agent::table::{ColumnDescription, TableDescription};
use engine_agent::testing::{connection, FakeCatalog, FakeProvider, FakeSession};
use engine_agent::{AgentAccess, ConnectionKind, ToolLayer, ToolName, ToolOutcome};
use serde_json::{json, Value};
use std::sync::Arc;

fn column(name: &str, data_type: &str, nullable: bool, primary_key: bool, comment: Option<&str>) -> ColumnDescription {
    ColumnDescription { name: name.into(), data_type: data_type.into(), nullable, primary_key, default: None, comment: comment.map(str::to_owned) }
}

fn rig(kind: ConnectionKind, access: AgentAccess) -> (ToolLayer, Arc<FakeSession>) {
    let session = FakeSession::new(kind).arc();
    session.tables.lock().unwrap().push(TableDescription {
        name: "order_items".into(),
        database: Some("main".into()),
        schema: None,
        columns: vec![
            column("id", "bigint", false, true, Some("Primary key")),
            column("customer_name", "character varying(255)", false, false, None),
            column("total", "numeric(10,2)", true, false, None),
            column("type", "text", true, false, None),
        ],
        primary_key: vec!["id".into()],
        unique_columns: Vec::new(),
        indexes: Vec::new(),
        foreign_keys: Vec::new(),
        ddl: None,
        ddl_truncated: false,
    });
    session.tables.lock().unwrap().push(TableDescription {
        name: "empty".into(),
        database: Some("main".into()),
        schema: None,
        columns: Vec::new(),
        primary_key: Vec::new(),
        unique_columns: Vec::new(),
        indexes: Vec::new(),
        foreign_keys: Vec::new(),
        ddl: None,
        ddl_truncated: false,
    });
    session.table_comments.lock().unwrap().insert("order_items".into(), "Lines of an order".into());
    let provider = FakeProvider::new().with_session("c", Arc::clone(&session));
    let catalog = FakeCatalog::new(vec![connection("c", kind, Some(access))]);
    let layer = ToolLayer::new(catalog, provider, "test").with_server_tools();
    // Refused at access `off`: the tests of it look at what the call itself says.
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
fn a_table_is_written_as_a_type_of_each_language_with_the_comments_and_the_nullability() {
    let (layer, _) = rig(ConnectionKind::PostgreSql, AgentAccess::SchemaOnly);
    let rust = ok(layer.call("generate_code", json!({"connection_id": "c", "table": "order_items", "language": "rust"})));
    assert_eq!((rust["type_name"].as_str(), rust["file_name"].as_str(), rust["columns"].as_u64(), rust["truncated"].as_bool()), (Some("OrderItems"), Some("OrderItems.rs"), Some(4), Some(false)));
    let code = rust["code"].as_str().unwrap();
    for wanted in ["pub struct OrderItems", "/// Lines of an order", "pub id: i64", "pub customer_name: String", "pub total: Option<", "#[serde(rename = \"type\")]"] {
        assert!(code.contains(wanted), "{wanted} in {code}");
    }
    for (language, wanted, file) in [
        ("go", "type OrderItems struct", "OrderItems.go"),
        ("typescript", "export interface OrderItems", "OrderItems.ts"),
        ("python_dataclass", "@dataclass", "OrderItems.py"),
        ("python_pydantic", "BaseModel", "OrderItems.py"),
        ("java", "record OrderItems", "OrderItems.java"),
        ("csharp", "record OrderItems", "OrderItems.cs"),
        ("kotlin", "data class OrderItems", "OrderItems.kt"),
    ] {
        let found = ok(layer.call("generate_code", json!({"connection_id": "c", "table": "order_items", "language": language})));
        assert!(found["code"].as_str().unwrap().contains(wanted), "{language}: {}", found["code"]);
        assert_eq!(found["file_name"], file, "{language}");
    }
    let camel = ok(layer.call("generate_code", json!({"connection_id": "c", "table": "order_items", "language": "rust", "naming": "camel"})));
    assert!(camel["code"].as_str().unwrap().contains("pub customerName: String"), "{}", camel["code"]);
}

#[test]
fn what_cannot_be_written_is_refused_with_the_reason() {
    let (layer, _) = rig(ConnectionKind::PostgreSql, AgentAccess::SchemaOnly);
    assert_eq!(code(&layer.call("generate_code", json!({"connection_id": "c", "table": "ghost", "language": "rust"}))), "describe.not_found");
    assert_eq!(code(&layer.call("generate_code", json!({"connection_id": "c", "table": "empty", "language": "rust"}))), "agent.unsupported");
    assert_eq!(code(&layer.call("generate_code", json!({"connection_id": "c", "table": " ", "language": "rust"}))), "agent.invalid_arguments");
    assert_eq!(code(&layer.call("generate_code", json!({"connection_id": "c", "table": "order_items", "language": "cobol"}))), "agent.invalid_arguments");
    let (off, _) = rig(ConnectionKind::PostgreSql, AgentAccess::Off);
    assert_eq!(code(&off.call("generate_code", json!({"connection_id": "c", "table": "order_items", "language": "rust"}))), "agent.access_denied");
}

#[test]
fn every_kind_of_connection_answers_or_says_why_not() {
    for kind in ConnectionKind::ALL {
        let (layer, _) = rig(kind, AgentAccess::SchemaOnly);
        let outcome = layer.call("generate_code", json!({"connection_id": "c", "table": "order_items", "language": "go", "database": "main"}));
        match kind {
            ConnectionKind::Redis | ConnectionKind::MongoDb => {
                assert_eq!(code(&outcome), "agent.unsupported", "{kind:?}");
                let ToolOutcome::Failure(error) = outcome else { unreachable!() };
                assert!(error.message.contains("not applicable"), "{kind:?}: {}", error.message);
            }
            // NATS has no tables: the tools of a SQL connection say they are not for it.
            ConnectionKind::Nats => assert_eq!(code(&outcome), "agent.unsupported", "{kind:?}"),
            _ => {
                let found = ok(outcome);
                assert!(found["code"].as_str().unwrap().contains("OrderItems"), "{kind:?}");
            }
        }
    }
}

#[test]
fn the_column_types_of_each_engine_are_read_by_its_own_names() {
    for (kind, data_type, wanted) in [
        (ConnectionKind::PostgreSql, "int8", "i64"),
        (ConnectionKind::MySql, "tinyint(1)", "bool"),
        (ConnectionKind::Sqlite, "INTEGER", "i64"),
        (ConnectionKind::ClickHouse, "UInt32", "u32"),
        (ConnectionKind::Mssql, "nvarchar(40)", "String"),
        (ConnectionKind::Oracle, "VARCHAR2(40)", "String"),
    ] {
        let (layer, session) = rig(kind, AgentAccess::SchemaOnly);
        session.tables.lock().unwrap()[0].columns = vec![column("only", data_type, false, false, None)];
        let found = ok(layer.call("generate_code", json!({"connection_id": "c", "table": "order_items", "language": "rust", "database": "main"})));
        assert!(found["code"].as_str().unwrap().contains(&format!("pub only: {wanted},")), "{kind:?} {data_type}: {}", found["code"]);
    }
}

#[test]
fn the_languages_and_namings_of_the_schema_are_the_ones_the_codegen_knows() {
    let schema = spec(ToolName::GenerateCode).input_schema;
    let listed = |name: &str| -> Vec<String> { schema["properties"][name]["enum"].as_array().unwrap().iter().map(|value| value.as_str().unwrap().to_owned()).collect() };
    let ids: Vec<String> = Language::ALL.iter().map(|language| language.id().to_owned()).collect();
    assert_eq!(listed("language"), ids);
    for language in Language::ALL {
        assert_eq!(serde_json::to_value(language).unwrap(), json!(language.id()));
    }
    let namings: Vec<String> = Naming::ALL.iter().map(|naming| serde_json::to_value(naming).unwrap().as_str().unwrap().to_owned()).collect();
    assert_eq!(listed("naming"), namings);
}
