//! `list_processes` and `kill_process` through the tool layer, against in-memory fakes: the
//! list is a read-only sample, a kill is put to the user every time and runs only after a yes,
//! never on a production connection, below `read_write`, on the agent's own session or on a
//! connection limited to some databases.

use engine_agent::result::{QueryResult, ResultColumn};
use engine_agent::testing::{connection, Behavior, FakeCatalog, FakeProvider, FakeSession, ScriptedApprover};
use engine_agent::ports::RunRequest;
use engine_agent::{AgentAccess, ApprovalDecision, ConnectionKind, ToolLayer, ToolOutcome};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

fn table(rows: Vec<Vec<&str>>) -> QueryResult {
    QueryResult {
        columns: ["c"].iter().map(|name| ResultColumn { name: (*name).into(), data_type: "text".into() }).collect(),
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

struct Fixture {
    layer: ToolLayer,
    catalog: Arc<FakeCatalog>,
    approver: Arc<ScriptedApprover>,
    sessions: Vec<(&'static str, Arc<FakeSession>)>,
    /// Every statement the sessions ran, with whether it was read-only and confirmed.
    ran: Arc<Mutex<Vec<(String, bool, bool)>>>,
}

const KINDS: [(&str, ConnectionKind); 11] = [
    ("pg", ConnectionKind::PostgreSql),
    ("my", ConnectionKind::MySql),
    ("ch", ConnectionKind::ClickHouse),
    ("ms", ConnectionKind::Mssql),
    ("ora", ConnectionKind::Oracle),
    ("db2", ConnectionKind::Db2),
    ("fb", ConnectionKind::Firebird),
    ("tr", ConnectionKind::Trino),
    ("lite", ConnectionKind::Sqlite),
    ("mongo", ConnectionKind::MongoDb),
    ("redis", ConnectionKind::Redis),
];

fn fixture(decision: ApprovalDecision, access: AgentAccess) -> Fixture {
    let provider = FakeProvider::new();
    let mut infos = Vec::new();
    let mut sessions = Vec::new();
    let ran = Arc::new(Mutex::new(Vec::new()));
    for (id, kind) in KINDS {
        let session = FakeSession::new(kind).arc();
        let log = Arc::clone(&ran);
        session.set_behavior(Behavior::Script(Box::new(move |request: &RunRequest<'_>, _| {
            log.lock().unwrap().push((request.text.to_owned(), request.read_only, request.confirmed));
            // Which session this is: 7 on every engine; the list has one row of nine columns.
            if request.text.contains("pg_backend_pid()::text") && !request.text.contains("FROM") || request.text.starts_with("SELECT CAST(CONNECTION_ID()") || request.text.starts_with("SELECT CAST(@@SPID") || request.text.starts_with("SELECT queryID()") || request.text.starts_with("SELECT sid || ','") || request.text.starts_with("SELECT CAST(MON_GET_APPLICATION_HANDLE()") || request.text.starts_with("SELECT CAST(CURRENT_CONNECTION") {
                return Ok(table(vec![vec![if request.text.starts_with("SELECT sid") { "7,70" } else { "7" }]]));
            }
            if request.text.starts_with("SELECT 'sessions_active'") {
                return Ok(table(vec![vec!["sessions_active", "3"], vec!["commits_total", "1500"], vec!["cache_hit_percent", "99.5"]]));
            }
            if request.text.contains("MON_GET_DATABASE") {
                // `log_available` is NULL when the log is infinite: that row is left out.
                return Ok(table(vec![vec!["commits_total", "1500"], vec!["log_used_bytes", "4096"], vec!["log_available_bytes", "NULL"]]));
            }
            if request.text.starts_with("SHOW GLOBAL STATUS") {
                return Ok(table(vec![vec!["Threads_connected", "12"], vec!["Questions", "9000"]]));
            }
            if request.text == "INFO" || request.text == "CLIENT LIST" {
                // The whole text is one cell: it is not cut at the 2 KB a cell of a query result is.
                assert!(request.limits.max_cell_bytes > 100_000, "{}", request.limits.max_cell_bytes);
            }
            if request.text == "INFO" {
                return Ok(table(vec![vec!["connected_clients:4\r\nused_memory:1048576\r\ndb0:keys=3,expires=0"]]));
            }
            if request.text == "CLIENT ID" {
                return Ok(table(vec![vec!["7"]]));
            }
            if request.text == "CLIENT LIST" {
                return Ok(table(vec![vec![
                    "id=5 addr=10.0.0.1:5000 name= db=0 age=120 idle=3 flags=N cmd=get user=app\nid=7 addr=127.0.0.1:1 db=0 age=1 idle=0 flags=N cmd=client|list user=default",
                ]]));
            }
            if request.text.starts_with("SELECT pg_cancel_backend") || request.text.starts_with("SELECT pg_terminate_backend") {
                return Ok(table(vec![vec!["true"]]));
            }
            if request.read_only {
                return Ok(table(vec![
                    vec!["7", "me", "app", "10.0.0.1", "active", "0.5", "", "SELECT 1", "1"],
                    vec!["42", "batch", "app", "10.0.0.2", "active", "93.25", "Lock:relation", "UPDATE t SET a = 1", "0"],
                    vec!["43", "ops", "app", "10.0.0.3", "idle", "", "", "ALTER USER x PASSWORD 'p'", "0"],
                ]));
            }
            let mut done = table(vec![]);
            // A DELETE from the monitoring tables of Firebird says how many attachments or statements it ended; the id 99 is none.
            done.affected_rows = Some(if request.text.starts_with("DELETE FROM MON$") { u64::from(!request.text.contains("= 99 ")) } else { 0 });
            Ok(done)
        })));
        if kind == ConnectionKind::MongoDb {
            let log = Arc::clone(&ran);
            session.set_mongo(move |_database, command, _cancel| {
                log.lock().unwrap().push((command.to_string(), command.get("killOp").is_some(), false));
                if command.get("killOp").is_some() {
                    return Ok(json!({"ok": 1}));
                }
                if command.get("serverStatus").is_some() {
                    return Ok(json!({"ok": 1, "connections": {"current": {"$numberInt": "7"}}, "opcounters": {"insert": 10}}));
                }
                Ok(json!({"cursor": {"firstBatch": [
                    {"opid": {"$numberInt": "4321"}, "active": true, "microsecs_running": {"$numberLong": "12500000"}, "ns": "shop.orders",
                     "effectiveUsers": [{"user": "app", "db": "admin"}], "command": {"find": "orders"}},
                    {"opid": 9, "active": true, "command": {"aggregate": 1, "pipeline": [{"$currentOp": {}}]}}
                ]}, "ok": 1}))
            });
        }
        sessions.push((id, Arc::clone(&session)));
        provider.with_session(id, session);
        infos.push(connection(id, kind, Some(access)));
    }
    let catalog = FakeCatalog::new(infos);
    let approver = ScriptedApprover::new(decision, true);
    let layer = ToolLayer::new(catalog.clone(), provider, "test").with_approver(approver.clone()).with_server_tools();
    for (id, _) in KINDS {
        let opened = layer.call("open_session", json!({"connection_id": id}));
        assert!(!opened.is_error(), "{id}: {opened:?}");
    }
    Fixture { layer, catalog, approver, sessions, ran }
}

fn code(outcome: &ToolOutcome) -> &str {
    outcome.code().unwrap_or("ok")
}

fn message(outcome: &ToolOutcome) -> String {
    match outcome {
        ToolOutcome::Failure(error) => error.message.clone(),
        ToolOutcome::Success(value) => value.to_string(),
    }
}

fn value(outcome: ToolOutcome) -> Value {
    match outcome {
        ToolOutcome::Success(value) => value,
        ToolOutcome::Failure(error) => panic!("{error:?}"),
    }
}

#[test]
fn the_list_is_a_read_only_sample_with_the_own_session_marked_and_credentials_hidden() {
    let fx = fixture(ApprovalDecision::Approve, AgentAccess::ReadWrite);
    for id in ["pg", "my", "ch", "ms", "ora", "db2", "fb", "tr"] {
        fx.ran.lock().unwrap().clear();
        let listed = value(fx.layer.call("list_processes", json!({"connection_id": id})));
        assert_eq!(listed["count"], 3, "{id}: {listed}");
        assert_eq!(listed["truncated"], false);
        assert!(listed["sampled_at"].as_u64().unwrap() > 1_700_000_000, "{id}");
        let processes = listed["processes"].as_array().unwrap();
        assert_eq!(processes[0]["own"], true);
        assert_eq!(processes[1]["id"], "42");
        assert_eq!(processes[1]["seconds"], 93.25);
        assert_eq!(processes[1]["wait"], "Lock:relation");
        assert!(processes[2]["query"].as_str().unwrap().contains("not shown"), "{id}: a statement with a credential");
        let ran = fx.ran.lock().unwrap();
        assert_eq!(ran.len(), 1, "{id}");
        assert!(ran[0].1 && !ran[0].2, "{id}: read-only, not confirmed");
    }
    // The limit cuts the list and says so.
    let listed = value(fx.layer.call("list_processes", json!({"connection_id": "pg", "limit": 2})));
    assert_eq!((listed["count"].as_u64(), listed["truncated"].as_bool()), (Some(2), Some(true)));
    // A database filter reaches the statement; an engine that cannot filter says so.
    fx.ran.lock().unwrap().clear();
    value(fx.layer.call("list_processes", json!({"connection_id": "pg", "database": "app"})));
    assert!(fx.ran.lock().unwrap()[0].0.contains("datname = 'app'"));
    for id in ["ora", "fb", "tr"] {
        let refused = fx.layer.call("list_processes", json!({"connection_id": id, "database": "app"}));
        assert_eq!(code(&refused), "agent.invalid_arguments", "{id}: {}", message(&refused));
    }
}

#[test]
fn engines_without_sessions_say_why() {
    let fx = fixture(ApprovalDecision::Approve, AgentAccess::ReadWrite);
    let refused = fx.layer.call("list_processes", json!({"connection_id": "lite"}));
    assert_eq!(code(&refused), "agent.unsupported");
    assert!(message(&refused).contains("no server with other sessions"), "{}", message(&refused));
    let refused = fx.layer.call("kill_process", json!({"connection_id": "lite", "id": "1"}));
    assert_eq!(code(&refused), "agent.unsupported", "{}", message(&refused));
}

#[test]
fn mongodb_operations_and_redis_clients_are_listed_and_killable() {
    let fx = fixture(ApprovalDecision::Approve, AgentAccess::ReadWrite);
    let listed = value(fx.layer.call("list_processes", json!({"connection_id": "mongo"})));
    assert_eq!(listed["count"], 2, "{listed}");
    assert_eq!(listed["processes"][0]["id"], "4321");
    assert_eq!(listed["processes"][0]["seconds"], 12.5);
    assert_eq!(listed["processes"][1]["own"], true);
    let listed = value(fx.layer.call("list_processes", json!({"connection_id": "redis"})));
    assert_eq!(listed["count"], 2, "{listed}");
    assert_eq!(listed["processes"][0]["id"], "5");
    assert_eq!(listed["processes"][1]["own"], true);
    let refused = fx.layer.call("list_processes", json!({"connection_id": "redis", "database": "0"}));
    assert_eq!(code(&refused), "agent.invalid_arguments");
    // killOp for an operation (cancel only), CLIENT KILL ID for a client (terminate only); each asked.
    let killed = value(fx.layer.call("kill_process", json!({"connection_id": "mongo", "id": "4321"})));
    assert_eq!((killed["done"].as_bool(), killed["mode"].as_str()), (Some(true), Some("cancel")));
    assert!(fx.ran.lock().unwrap().iter().any(|(text, write, _)| text == r#"{"killOp":1,"op":4321}"# && *write));
    let killed = value(fx.layer.call("kill_process", json!({"connection_id": "redis", "id": "5"})));
    assert_eq!(killed["mode"], "terminate");
    assert!(fx.ran.lock().unwrap().iter().any(|(text, read_only, confirmed)| text == "CLIENT KILL ID 5" && !read_only && *confirmed));
    assert_eq!(fx.approver.asked.lock().unwrap().len(), 2);
    // Never the client the tools run on.
    let own = fx.layer.call("kill_process", json!({"connection_id": "redis", "id": "7"}));
    assert_eq!(code(&own), "agent.invalid_arguments", "{}", message(&own));
}

#[test]
fn a_kill_is_put_to_the_user_and_runs_only_after_a_yes() {
    let fx = fixture(ApprovalDecision::Approve, AgentAccess::ReadWrite);
    for (id, session, statement, mode) in [
        ("pg", "42", "pg_terminate_backend(pid)::text FROM pg_catalog.pg_stat_activity WHERE pid = 42", "terminate"),
        ("my", "42", "KILL QUERY 42", "cancel"),
        ("ch", "q-42", "KILL QUERY WHERE query_id = 'q-42' SYNC", "cancel"),
        ("ms", "42", "KILL 42", "terminate"),
        ("ora", "42,99", "ALTER SYSTEM CANCEL SQL '42,99'", "cancel"),
        ("db2", "42", "FORCE APPLICATION (42)", "terminate"),
        ("fb", "42", "DELETE FROM MON$STATEMENTS WHERE MON$ATTACHMENT_ID = 42 AND MON$STATE = 1 AND MON$ATTACHMENT_ID <> CURRENT_CONNECTION", "cancel"),
        ("tr", "20261217_071938_02028_psdmq", "CALL system.runtime.kill_query(query_id => '20261217_071938_02028_psdmq'", "cancel"),
    ] {
        fx.ran.lock().unwrap().clear();
        fx.approver.asked.lock().unwrap().clear();
        let mut arguments = json!({"connection_id": id, "id": session});
        // Where the server has only one mode it is the default; the others default to cancel.
        if id == "pg" {
            arguments["mode"] = json!("terminate");
        }
        let killed = value(fx.layer.call("kill_process", arguments));
        assert_eq!(killed["done"], true, "{id}: {killed}");
        assert_eq!(killed["mode"], mode, "{id}");
        let asked = fx.approver.asked.lock().unwrap().clone();
        assert_eq!(asked.len(), 1, "{id}: asked once");
        assert!(asked[0].0.contains(statement), "{id}: {asked:?}");
        assert!(asked[0].1.is_some(), "{id}: always a dangerous question, so never run unasked");
        let ran = fx.ran.lock().unwrap().clone();
        let last = ran.last().unwrap();
        assert!(last.0.contains(statement) && !last.1 && last.2, "{id}: the statement ran, not read-only, confirmed: {ran:?}");
    }
}

#[test]
fn a_decline_runs_nothing_and_the_own_session_is_never_the_target() {
    let fx = fixture(ApprovalDecision::Deny { reason: None }, AgentAccess::ReadWrite);
    fx.ran.lock().unwrap().clear();
    let outcome = fx.layer.call("kill_process", json!({"connection_id": "my", "id": "42"}));
    assert_eq!(code(&outcome), "agent.write_refused", "{}", message(&outcome));
    assert!(fx.ran.lock().unwrap().iter().all(|(text, _, _)| !text.starts_with("KILL")), "{:?}", fx.ran.lock().unwrap());
    // The session that runs the tools is 7 on the fakes.
    let approving = fixture(ApprovalDecision::Approve, AgentAccess::ReadWrite);
    for (id, own) in [("pg", "7"), ("my", "7"), ("ms", "7"), ("db2", "7"), ("fb", "7"), ("ora", "7,70")] {
        let outcome = approving.layer.call("kill_process", json!({"connection_id": id, "id": own}));
        assert_eq!(code(&outcome), "agent.invalid_arguments", "{id}: {}", message(&outcome));
        assert!(message(&outcome).contains("never ends it"), "{id}");
    }
    assert!(approving.approver.asked.lock().unwrap().is_empty(), "nobody was asked about the own session");
}

#[test]
fn a_kill_needs_read_write_and_no_production_type_and_no_database_limit() {
    let fx = fixture(ApprovalDecision::Approve, AgentAccess::Read);
    let outcome = fx.layer.call("kill_process", json!({"connection_id": "pg", "id": "42"}));
    assert_eq!(code(&outcome), "agent.access_denied", "{}", message(&outcome));
    // The list needs only `read`.
    assert!(!fx.layer.call("list_processes", json!({"connection_id": "pg"})).is_error());
    let fx = fixture(ApprovalDecision::Approve, AgentAccess::ReadWrite);
    fx.catalog.update("pg", |info| info.connection_type.production = true);
    let outcome = fx.layer.call("kill_process", json!({"connection_id": "pg", "id": "42"}));
    assert_eq!(code(&outcome), "agent.access_denied", "{}", message(&outcome));
    fx.catalog.update("my", |info| info.allowed_databases = Some(vec!["app".into()]));
    let outcome = fx.layer.call("kill_process", json!({"connection_id": "my", "id": "42"}));
    assert_eq!(code(&outcome), "agent.access_denied", "{}", message(&outcome));
    assert!(message(&outcome).contains("limited to some databases"));
    // A list on a limited connection names an allowed database.
    let outcome = fx.layer.call("list_processes", json!({"connection_id": "my"}));
    assert_eq!(code(&outcome), "agent.access_denied", "{}", message(&outcome));
    assert!(!fx.layer.call("list_processes", json!({"connection_id": "my", "database": "app"})).is_error());
    assert!(fx.approver.asked.lock().unwrap().is_empty());
}

#[test]
fn a_mode_the_server_does_not_have_and_an_id_that_is_not_one_are_refused_before_anybody_is_asked() {
    let fx = fixture(ApprovalDecision::Approve, AgentAccess::ReadWrite);
    for (id, session, mode) in [
        ("ms", "42", Some("cancel")),
        ("db2", "42", Some("cancel")),
        ("fb", "42 OR 1=1", None),
        ("fb", "-3", Some("terminate")),
        ("ch", "q-1", Some("terminate")),
        ("tr", "q-1", Some("terminate")),
        ("tr", "q' OR 1=1 --", None),
        ("pg", "42; DROP TABLE t", None),
        ("my", "-1", None),
        ("ora", "42", None),
        ("ch", "x' OR 1=1 --", None),
    ] {
        let mut arguments = json!({"connection_id": id, "id": session});
        if let Some(mode) = mode {
            arguments["mode"] = json!(mode);
        }
        let outcome = fx.layer.call("kill_process", arguments);
        assert_eq!(code(&outcome), "agent.invalid_arguments", "{id} {session}: {}", message(&outcome));
    }
    assert!(fx.approver.asked.lock().unwrap().is_empty());
    assert!(fx.sessions.iter().all(|(_, session)| session.run_count() <= 1));
}

#[test]
fn a_firebird_kill_that_found_no_attachment_says_so_and_a_terminate_is_a_delete_of_the_attachment() {
    let fx = fixture(ApprovalDecision::Approve, AgentAccess::ReadWrite);
    let ended = value(fx.layer.call("kill_process", json!({"connection_id": "fb", "id": "42", "mode": "terminate"})));
    assert_eq!((ended["done"].as_bool(), ended["mode"].as_str()), (Some(true), Some("terminate")), "{ended}");
    assert!(fx.ran.lock().unwrap().iter().any(|(text, flag, confirmed)| text == "DELETE FROM MON$ATTACHMENTS WHERE MON$ATTACHMENT_ID = 42 AND MON$ATTACHMENT_ID <> CURRENT_CONNECTION" && !*flag && *confirmed));
    // The server deleted no row: the attachment is gone already, or is not the account's to end.
    let none = value(fx.layer.call("kill_process", json!({"connection_id": "fb", "id": "99", "mode": "terminate"})));
    assert_eq!(none["done"], false, "{none}");
    assert!(none["note"].as_str().unwrap().contains("no attachment with this id"), "{none}");
    let none = value(fx.layer.call("kill_process", json!({"connection_id": "fb", "id": "99"})));
    assert_eq!((none["mode"].as_str(), none["done"].as_bool()), (Some("cancel"), Some(false)));
    let listed = value(fx.layer.call("list_processes", json!({"connection_id": "fb"})));
    assert!(listed["note"].as_str().unwrap().contains("SYSDBA"), "{listed}");
}

#[test]
fn the_tools_exist_only_on_a_layer_that_offers_them() {
    let provider = FakeProvider::new();
    let catalog = FakeCatalog::new(vec![connection("pg", ConnectionKind::PostgreSql, Some(AgentAccess::ReadWrite))]);
    let plain = ToolLayer::new(catalog, provider, "test");
    let names: Vec<&str> = plain.tools().iter().map(|tool| tool.name).collect();
    assert!(!names.contains(&"list_processes") && !names.contains(&"kill_process"), "{names:?}");
    for tool in ["list_processes", "kill_process"] {
        assert_eq!(code(&plain.call(tool, json!({"connection_id": "pg", "id": "1"}))), "agent.unknown_tool", "{tool}");
    }
    let with = fixture(ApprovalDecision::Approve, AgentAccess::ReadWrite);
    let names: Vec<&str> = with.layer.tools().iter().map(|tool| tool.name).collect();
    assert!(names.contains(&"list_processes") && names.contains(&"kill_process"));
}

#[test]
fn server_stats_is_one_snapshot_of_named_numbers_with_units() {
    let fx = fixture(ApprovalDecision::Approve, AgentAccess::Read);
    let pg = value(fx.layer.call("server_stats", json!({"connection_id": "pg"})));
    assert_eq!(pg["kind"], "postgresql");
    assert!(pg["sampled_at"].as_u64().unwrap() > 1_700_000_000);
    let stats = pg["stats"].as_array().unwrap();
    let get = |name: &str| stats.iter().find(|item| item["name"] == name).cloned().unwrap_or_else(|| panic!("{name} in {stats:?}"));
    assert_eq!((get("sessions_active")["value"].as_f64(), get("sessions_active")["unit"].as_str()), (Some(3.0), Some("count")));
    assert_eq!(get("commits_total")["unit"], "counter");
    assert_eq!(get("cache_hit_percent")["unit"], "percent");
    let my = value(fx.layer.call("server_stats", json!({"connection_id": "my"})));
    assert_eq!(my["stats"][0]["name"], "sessions_connected");
    assert_eq!(my["stats"][1]["name"], "queries_total");
    let redis = value(fx.layer.call("server_stats", json!({"connection_id": "redis"})));
    let names: Vec<&str> = redis["stats"].as_array().unwrap().iter().map(|item| item["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["clients_connected", "memory_bytes", "keys"]);
    let mongo = value(fx.layer.call("server_stats", json!({"connection_id": "mongo"})));
    assert_eq!(mongo["stats"][0]["name"], "connections_current");
    assert_eq!(mongo["stats"][1]["unit"], "counter");
    // Read-only runs; Db2, SQLite and the rest say why not.
    assert!(fx.ran.lock().unwrap().iter().all(|(text, flag, confirmed)| text.contains("serverStatus") || text.contains("replSetGetStatus") || (*flag && !*confirmed)));
    let refused = fx.layer.call("server_stats", json!({"connection_id": "lite"}));
    assert_eq!(code(&refused), "agent.unsupported");
    // Db2 has them now: its rows are `(name, value)` from the dashboard's monitor elements.
    let db2 = value(fx.layer.call("server_stats", json!({"connection_id": "db2"})));
    let names: Vec<&str> = db2["stats"].as_array().unwrap().iter().map(|item| item["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["commits_total", "log_used_bytes"]);
    assert_eq!(db2["stats"][1]["unit"], "bytes");
    // Firebird's rows come from the monitoring tables, named as the others'.
    let fb = value(fx.layer.call("server_stats", json!({"connection_id": "fb"})));
    assert_eq!(fb["kind"], "firebird");
    assert_eq!(fb["stats"][0]["name"], "sessions_active");
    assert_eq!(fb["stats"][1]["unit"], "counter");
    assert!(fb["note"].as_str().unwrap().contains("transactions_total"), "{fb}");
    assert!(db2["note"].as_str().unwrap().contains("MON_GET_DATABASE"));
    assert!(fx.ran.lock().unwrap().iter().any(|(text, flag, confirmed)| text.contains("MON_GET_DATABASE") && *flag && !*confirmed));
    assert!(fx.approver.asked.lock().unwrap().is_empty());
}

#[test]
fn oracle_marking_a_busy_session_for_kill_is_a_kill_that_was_accepted() {
    let session = FakeSession::new(ConnectionKind::Oracle).arc();
    session.set_behavior(Behavior::Script(Box::new(|request: &RunRequest<'_>, _| {
        if request.text.starts_with("SELECT sid || ','") {
            return Ok(table(vec![vec!["7,70"]]));
        }
        if request.text.starts_with("ALTER SYSTEM") {
            return Err(engine_agent::AgentError::driver("query.failed", "ORA-00031: session marked for kill", false));
        }
        Ok(table(vec![]))
    })));
    let provider = FakeProvider::new().with_session("ora", session);
    let catalog = FakeCatalog::new(vec![connection("ora", ConnectionKind::Oracle, Some(AgentAccess::ReadWrite))]);
    let layer = ToolLayer::new(catalog, provider, "test")
        .with_approver(ScriptedApprover::new(ApprovalDecision::Approve, true))
        .with_server_tools();
    assert!(!layer.call("open_session", json!({"connection_id": "ora"})).is_error());
    let killed = value(layer.call("kill_process", json!({"connection_id": "ora", "id": "50,43995", "mode": "terminate"})));
    assert_eq!(killed["done"], true);
    assert!(killed["note"].as_str().unwrap().contains("ORA-00031"), "{killed}");
    // Only a terminate is read that way: the same text from a cancel is an error.
    let cancelled = layer.call("kill_process", json!({"connection_id": "ora", "id": "50,43995", "mode": "cancel"}));
    assert_eq!(code(&cancelled), "query.failed", "{}", message(&cancelled));
}

fn named_table(names: &[&str], rows: Vec<Vec<&str>>) -> QueryResult {
    let mut result = table(rows);
    result.columns = names.iter().map(|name| ResultColumn { name: (*name).into(), data_type: "text".into() }).collect();
    result
}

type Script = dyn Fn(&str) -> Result<QueryResult, engine_agent::AgentError> + Send + Sync;

/// What a session ran: the text, and whether it ran read-only.
type Ran = Arc<Mutex<Vec<(String, bool)>>>;

/// One connection of `kind` whose session answers by `script`, and `server_stats` through the layer.
fn stats_of(kind: ConnectionKind, script: Box<Script>, mongo: Option<Value>) -> (Value, Ran) {
    let ran = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&ran);
    let session = FakeSession::new(kind).arc();
    session.set_behavior(Behavior::Script(Box::new(move |request: &RunRequest<'_>, _| {
        log.lock().unwrap().push((request.text.to_owned(), request.read_only));
        script(request.text)
    })));
    if let Some(status) = mongo {
        let log = Arc::clone(&ran);
        session.set_mongo(move |_database, command, _cancel| {
            log.lock().unwrap().push((command.to_string(), true));
            if command.get("serverStatus").is_some() { Ok(json!({"ok": 1})) } else { Ok(status.clone()) }
        });
    }
    let provider = FakeProvider::new().with_session("c", session);
    let catalog = FakeCatalog::new(vec![connection("c", kind, Some(AgentAccess::Read))]);
    let layer = ToolLayer::new(catalog, provider, "test").with_server_tools();
    assert!(!layer.call("open_session", json!({"connection_id": "c"})).is_error());
    (value(layer.call("server_stats", json!({"connection_id": "c"}))), ran)
}

fn stat(stats: &Value, name: &str) -> Option<f64> {
    stats["stats"].as_array().unwrap().iter().find(|item| item["name"] == name).and_then(|item| item["value"].as_f64())
}

#[test]
fn server_stats_adds_the_replication_numbers_of_a_replica_read_only() {
    let (my, ran) = stats_of(
        ConnectionKind::MySql,
        Box::new(|sql| {
            Ok(if sql.starts_with("SHOW GLOBAL STATUS") {
                table(vec![vec!["Threads_connected", "12"]])
            } else if sql.starts_with("SHOW REPLICA STATUS") {
                named_table(&["Replica_IO_Running", "Replica_SQL_Running", "Seconds_Behind_Source"], vec![vec!["Yes", "No", "12"]])
            } else if sql.starts_with("SHOW REPLICAS") {
                named_table(&["Server_Id"], vec![])
            } else {
                table(vec![])
            })
        }),
        None,
    );
    assert_eq!(
        (stat(&my, "replication_channels"), stat(&my, "replication_threads_stopped"), stat(&my, "replication_lag_seconds"), stat(&my, "replication_replicas_connected")),
        (Some(1.0), Some(1.0), Some(12.0), Some(0.0))
    );
    assert!(my["note"].is_null(), "{my}");
    assert!(ran.lock().unwrap().iter().all(|(_, read_only)| *read_only), "every statement runs read-only");
    // A server that does not know the new words is asked in the old ones; one that refuses is a note, and the numbers stay.
    let (old, _) = stats_of(
        ConnectionKind::MySql,
        Box::new(|sql| {
            if sql.starts_with("SHOW GLOBAL STATUS") {
                Ok(table(vec![vec!["Threads_connected", "12"]]))
            } else if sql.starts_with("SHOW SLAVE STATUS") {
                Ok(named_table(&["Slave_IO_Running", "Slave_SQL_Running", "Seconds_Behind_Master"], vec![vec!["Yes", "Yes", "0"]]))
            } else {
                Err(engine_agent::AgentError::driver("query.failed", "You have an error in your SQL syntax", false))
            }
        }),
        None,
    );
    assert_eq!((stat(&old, "replication_channels"), stat(&old, "replication_threads_stopped")), (Some(1.0), Some(0.0)));
    let (denied, _) = stats_of(
        ConnectionKind::MySql,
        Box::new(|sql| {
            if sql.starts_with("SHOW GLOBAL STATUS") {
                Ok(table(vec![vec!["Threads_connected", "12"]]))
            } else {
                Err(engine_agent::AgentError::driver("query.failed", "Access denied; you need REPLICATION CLIENT", false))
            }
        }),
        None,
    );
    assert_eq!(stat(&denied, "sessions_connected"), Some(12.0));
    assert!(denied["note"].as_str().unwrap().contains("replication: needs REPLICATION CLIENT"), "{denied}");
    // PostgreSQL: the statement answers named rows; MongoDB: replSetGetStatus; Redis: the INFO it read anyway.
    let (pg, _) = stats_of(
        ConnectionKind::PostgreSql,
        Box::new(|sql| {
            Ok(if sql.starts_with("SELECT 'sessions_active'") {
                table(vec![vec!["sessions_active", "3"]])
            } else if sql.starts_with("SELECT 'replication_is_standby'") {
                table(vec![vec!["replication_is_standby", "1"], vec!["replication_replay_delay_seconds", "2.5"], vec!["replication_slots_retained_bytes", "2048"]])
            } else {
                table(vec![])
            })
        }),
        None,
    );
    assert_eq!(
        (stat(&pg, "replication_is_standby"), stat(&pg, "replication_replay_delay_seconds"), stat(&pg, "replication_slots_retained_bytes")),
        (Some(1.0), Some(2.5), Some(2048.0))
    );
    let (mongo, ran) = stats_of(
        ConnectionKind::MongoDb,
        Box::new(|_| Ok(table(vec![]))),
        Some(json!({"ok": 1, "myState": 2, "members": [{"stateStr": "PRIMARY", "health": 1, "lastAppliedWallTime": {"$date": 10_000}}, {"stateStr": "SECONDARY", "health": 1, "lastAppliedWallTime": {"$date": 7_000}}]})),
    );
    assert_eq!((stat(&mongo, "replication_members"), stat(&mongo, "replication_is_replica"), stat(&mongo, "replication_lag_seconds")), (Some(2.0), Some(1.0), Some(3.0)));
    assert!(ran.lock().unwrap().iter().any(|(text, _)| text.contains("replSetGetStatus")));
    let (standalone, _) = stats_of(ConnectionKind::MongoDb, Box::new(|_| Ok(table(vec![]))), Some(json!({"ok": 0, "code": 76, "errmsg": "not running with --replSet"})));
    assert!(standalone["note"].as_str().unwrap().contains("not a replica set"), "{standalone}");
    let (redis, _) = stats_of(
        ConnectionKind::Redis,
        Box::new(|sql| Ok(if sql == "INFO" { table(vec![vec!["connected_clients:4\r\nrole:slave\r\nmaster_link_status:up\r\nconnected_slaves:0"]]) } else { table(vec![]) })),
        None,
    );
    assert_eq!((stat(&redis, "replication_is_replica"), stat(&redis, "replication_link_up")), (Some(1.0), Some(1.0)));
}
