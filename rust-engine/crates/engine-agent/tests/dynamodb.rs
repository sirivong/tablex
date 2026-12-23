//! What the tools do on a DynamoDB connection, against a fake session: the guards of the statements, and what is not
//! offered with its reason. `live_dynamodb` runs the same through the real driver.

use engine_agent::table::{ColumnDescription, TableDescription};
use engine_agent::testing::{connection, FakeCatalog, FakeProvider, FakeSession, ScriptedApprover};
use engine_agent::{AgentAccess, ApprovalDecision, ApprovalLevel, ConnectionKind, ToolLayer, ToolOutcome};
use serde_json::{json, Value};
use std::sync::Arc;

const REGION: &str = "eu-west-1";

struct Rig {
    layer: ToolLayer,
    catalog: Arc<FakeCatalog>,
    session: Arc<FakeSession>,
    approver: Arc<ScriptedApprover>,
}

fn rig(access: AgentAccess) -> Rig {
    let mut session = FakeSession::new(ConnectionKind::Dynamodb);
    session.databases = vec![REGION.into()];
    let session = session.arc();
    let mut info = connection("d", ConnectionKind::Dynamodb, Some(access));
    info.approval = ApprovalLevel::Dangerous;
    let catalog = FakeCatalog::new(vec![info]);
    let approver = ScriptedApprover::new(ApprovalDecision::Approve, true);
    let layer = ToolLayer::new(catalog.clone(), FakeProvider::new().with_session("d", session.clone()), "test")
        .with_server_tools()
        .with_transactions()
        .with_approver(approver.clone());
    assert!(!layer.call("open_session", json!({"connection_id": "d"})).is_error());
    Rig { layer, catalog, session, approver }
}

impl Rig {
    fn call(&self, tool: &str, mut arguments: Value) -> ToolOutcome {
        arguments["connection_id"] = json!("d");
        self.layer.call(tool, arguments)
    }

    fn run(&self, statement: &str, extra: Value) -> ToolOutcome {
        let mut arguments = json!({"statement": statement});
        if let Some(extra) = extra.as_object() {
            arguments.as_object_mut().expect("an object").extend(extra.clone());
        }
        self.call("execute_query", arguments)
    }
}

fn refused(outcome: ToolOutcome, what: &str) -> (String, String) {
    match outcome {
        ToolOutcome::Failure(error) => (error.code, error.message),
        ToolOutcome::Success(value) => panic!("{what}: not refused: {value}"),
    }
}

#[test]
fn a_write_needs_read_write_and_a_dangerous_one_the_flag_and_the_question() {
    let read = rig(AgentAccess::Read);
    for statement in ["INSERT INTO t VALUE {'pk':'a'}", "UPDATE t SET a=1 WHERE pk='a'", "delete from t where pk='a'", "/* SELECT */ DROP TABLE t"] {
        let (code, _) = refused(read.run(statement, json!({"dangerous": true})), statement);
        assert_eq!(code, "agent.write_refused", "{statement}");
    }
    assert_eq!(read.session.run_count(), 0);

    let write = rig(AgentAccess::ReadWrite);
    for statement in ["DELETE FROM t WHERE pk='a'", "DROP TABLE t"] {
        assert_eq!(refused(write.run(statement, json!({})), statement).0, "agent.dangerous_refused", "{statement}");
    }
    assert_eq!(write.session.run_count(), 0);
    // A plain write runs unasked at the level `dangerous`; a dangerous one is asked and sent confirmed.
    assert!(!write.run("INSERT INTO t VALUE {'pk':'a'}", json!({})).is_error());
    assert!(!write.run("DELETE FROM t WHERE pk='a'", json!({"dangerous": true})).is_error());
    assert!(!write.run("DROP TABLE t", json!({"dangerous": true})).is_error());
    assert_eq!(
        *write.session.runs.lock().unwrap(),
        [
            ("INSERT INTO t VALUE {'pk':'a'}".to_owned(), false),
            ("DELETE FROM t WHERE pk='a'".to_owned(), true),
            ("DROP TABLE t".to_owned(), true),
        ]
    );
    let asked = write.approver.asked.lock().unwrap().clone();
    assert_eq!(asked.iter().filter(|(_, danger)| danger.is_some()).count(), 2, "{asked:?}");
}

#[test]
fn what_the_driver_refuses_is_refused_in_its_words_before_anyone_is_asked() {
    let rig = rig(AgentAccess::ReadWrite);
    for (statement, code, word) in [
        ("EXISTS (SELECT * FROM t WHERE pk='a')", "agent.unsupported", "PartiQL"),
        ("BEGIN", "agent.unsupported", "PartiQL"),
        ("CREATE TABLE t", "agent.unsupported", "PartiQL"),
        ("SELECT /* open", "agent.invalid_arguments", "comment"),
        ("SELECT 1; DELETE FROM t WHERE pk='a'", "agent.multi_statement", ""),
        ("-- nothing", "agent.invalid_arguments", "empty"),
    ] {
        let (found, message) = refused(rig.run(statement, json!({"dangerous": true})), statement);
        assert_eq!(found, code, "{statement}: {message}");
        assert!(message.contains(word), "{statement}: {message}");
    }
    assert_eq!(rig.session.run_count(), 0);
    assert!(rig.approver.asked.lock().unwrap().is_empty());
}

#[test]
fn a_script_runs_statement_by_statement_and_never_in_a_transaction() {
    let rig = rig(AgentAccess::ReadWrite);
    for arguments in [json!({"script": "INSERT INTO t VALUE {'pk':'a'}", "use_transaction": true})] {
        let (code, message) = refused(rig.call("execute_batch", arguments), "use_transaction");
        assert!(code == "agent.unsupported" && message.contains("execute_batch without use_transaction"), "{code} {message}");
    }
    let (code, message) = refused(rig.call("begin_transaction", json!({})), "begin");
    assert!(code == "agent.unsupported" && message.contains("no interactive transaction"), "{code} {message}");
    for script in ["INSERT INTO t VALUE {'pk':'a'}; DROP TABLE t", "SELECT * FROM t; delete from t where pk='a'"] {
        assert_eq!(refused(rig.call("execute_batch", json!({"script": script})), script).0, "agent.dangerous_refused", "{script}");
    }
    let (_, message) = refused(rig.call("execute_batch", json!({"script": "SELECT * FROM t; EXISTS (SELECT * FROM t)"})), "exists");
    assert!(message.starts_with("statement 2 of the script"), "{message}");
    assert_eq!(rig.session.run_count(), 0);
    let done = rig.call("execute_batch", json!({"script": "INSERT INTO t VALUE {'pk':';'}; SELECT * FROM t"}));
    assert!(!done.is_error(), "{done:?}");
    assert_eq!(rig.session.run_count(), 2);
}

#[test]
fn what_dynamodb_does_not_have_says_what_to_use() {
    let rig = rig(AgentAccess::ReadWrite);
    for (tool, arguments, word) in [
        ("explain_query", json!({"statement": "SELECT * FROM t"}), "`read`"),
        ("list_routines", json!({"kind": "function"}), "describe_table"),
        ("get_routine_source", json!({"kind": "trigger", "name": "x"}), "describe_table"),
        ("object_dependencies", json!({"name": "t"}), "describe_table"),
        ("list_processes", json!({}), "CloudTrail"),
        ("kill_process", json!({"process_id": "1", "mode": "cancel"}), ""),
        ("server_stats", json!({}), "CloudWatch"),
        ("get_ddl", json!({"name": "t", "kind": "function"}), "`table`"),
        ("get_ddl", json!({"name": "t", "kind": "view"}), "`table`"),
        ("execute_redis_command", json!({"command": "PING"}), ""),
        ("mongo_count", json!({"database": REGION, "collection": "t"}), "execute_query"),
        ("nats_read", json!({"kind": "info"}), ""),
    ] {
        let (code, message) = refused(rig.call(tool, arguments), tool);
        assert!(message.contains(word), "{tool}: {code} {message}");
        assert!(!code.starts_with("agent.internal"), "{tool}: {code} {message}");
    }
    assert_eq!(rig.session.run_count(), 0);
}

/// The driver reads the region of its connection whatever `database` says: a call may not put another name on it.
#[test]
fn the_region_is_the_only_database() {
    let rig = rig(AgentAccess::ReadWrite);
    for (tool, arguments) in [
        ("execute_query", json!({"statement": "SELECT * FROM t", "database": "dev"})),
        ("execute_query", json!({"statement": "INSERT INTO t VALUE {'pk':'a'}", "database": "dev"})),
        ("execute_batch", json!({"script": "INSERT INTO t VALUE {'pk':'a'}", "database": "dev"})),
        ("list_tables", json!({"database": "dev"})),
        ("describe_table", json!({"table": "t", "database": "dev"})),
        ("search_schema", json!({"keyword": "x", "database": "dev"})),
    ] {
        let (code, message) = refused(rig.call(tool, arguments), tool);
        assert!(code == "agent.invalid_arguments" && message.contains(REGION), "{tool}: {code} {message}");
    }
    assert_eq!(rig.session.run_count(), 0);
    assert!(!rig.run("SELECT * FROM t", json!({"database": REGION})).is_error());
}

#[test]
fn a_region_marked_as_production_takes_no_write() {
    let rig = rig(AgentAccess::ReadWrite);
    rig.catalog.update("d", |info| {
        info.production_databases = vec![REGION.into()];
        info.approval = ApprovalLevel::Every;
    });
    let _ = rig.run("INSERT INTO t VALUE {'pk':'a'}", json!({}));
    let _ = rig.call("execute_batch", json!({"script": "UPDATE t SET a=1 WHERE pk='a'"}));
    let asked = rig.approver.levels.lock().unwrap().clone();
    assert!(!asked.is_empty() && asked.iter().all(|change| change.production), "{asked:?}");
}

/// Attributes that are no key are read from the items: an agent that may only see the schema does not get them.
#[test]
fn sampled_attributes_need_access_read() {
    for (access, sampled) in [(AgentAccess::SchemaOnly, false), (AgentAccess::Read, true)] {
        let rig = rig(access);
        let column = |name: &str| ColumnDescription { name: name.into(), data_type: "string".into(), nullable: true, primary_key: name == "pk", default: None, comment: None };
        rig.session.tables.lock().unwrap().push(TableDescription {
            name: "t".into(),
            database: Some(REGION.into()),
            schema: None,
            columns: vec![column("pk"), column("secretfield")],
            primary_key: vec!["pk".into()],
            unique_columns: Vec::new(),
            indexes: Vec::new(),
            foreign_keys: Vec::new(),
            ddl: None,
            ddl_truncated: false,
        });
        for (tool, arguments) in [
            ("describe_table", json!({"table": "t"})),
            ("get_schema_context", json!({})),
            ("generate_code", json!({"table": "t", "language": "rust"})),
        ] {
            let outcome = rig.call(tool, arguments);
            let ToolOutcome::Success(value) = outcome else { panic!("{tool} at {access}: {outcome:?}") };
            assert_eq!(value.to_string().contains("secretfield"), sampled, "{tool} at {access}: {value}");
        }
        let found = rig.call("search_schema", json!({"keyword": "secretfield"}));
        let ToolOutcome::Success(found) = found else { panic!("search at {access}: {found:?}") };
        assert_eq!(found["total_matches"], usize::from(sampled), "{found}");
    }
}

/// The check the app repeats before it runs a query an agent showed.
#[test]
fn only_a_read_is_run_from_execute_and_show() {
    let runs = |query: &str| ToolLayer::check_runs_as_read(ConnectionKind::Dynamodb, AgentAccess::ReadWrite, query);
    assert!(runs("SELECT * FROM t").is_ok() && runs("DESCRIBE t").is_ok());
    for query in ["DELETE FROM t WHERE pk='a'", "INSERT INTO t VALUE {'pk':'a'}", "EXISTS (SELECT * FROM t)", "SELECT 1; DROP TABLE t", "DROP TABLE t"] {
        assert!(runs(query).is_err(), "{query}");
    }
}

#[test]
fn next_token_goes_with_a_dynamodb_read_only() {
    let rig = rig(AgentAccess::ReadWrite);
    let (code, _) = refused(rig.run("INSERT INTO t VALUE {'pk':'a'}", json!({"next_token": "t"})), "write");
    assert_eq!(code, "agent.invalid_arguments");
    assert_eq!(rig.session.run_count(), 0);
    assert!(!rig.run("SELECT * FROM t", json!({"next_token": "t"})).is_error());

    let session = FakeSession::new(ConnectionKind::PostgreSql).arc();
    let catalog = FakeCatalog::new(vec![connection("p", ConnectionKind::PostgreSql, Some(AgentAccess::Read))]);
    let layer = ToolLayer::new(catalog, FakeProvider::new().with_session("p", session.clone()), "test");
    assert!(!layer.call("open_session", json!({"connection_id": "p"})).is_error());
    let (code, message) = refused(layer.call("execute_query", json!({"connection_id": "p", "statement": "SELECT 1", "next_token": "t"})), "postgres");
    assert!(code == "agent.invalid_arguments" && message.contains("DynamoDB"), "{code} {message}");
    assert_eq!(session.run_count(), 0);
}
