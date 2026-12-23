//! `timeout_secs` of `execute_query`, `execute_batch` and `explain_query`: its bounds, the user's
//! own query timeout as the most a call may ask for, what runs under it, and what the error says.

use bson::{doc, Bson};
use engine_agent::testing::{connection, Behavior, FakeCatalog, FakeProvider, FakeSession, ScriptedApprover};
use engine_agent::{
    AgentAccess, ApprovalDecision, AuditConfig, AuditLog, ConnectionKind, Limits, ToolLayer, ToolOutcome,
};
use engine_agent::ports::TxControl;
use engine_agent::result::{QueryResult, ResultColumn};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

const ID: &str = "c1";

struct Rig {
    layer: ToolLayer,
    catalog: Arc<FakeCatalog>,
    session: Arc<FakeSession>,
    audit: Arc<AuditLog>,
    audit_path: std::path::PathBuf,
    _dir: tempfile::TempDir,
}

/// A layer whose built-in statement timeout is `default`; `users` is the query timeout the user
/// set on the connection.
fn rig(kind: ConnectionKind, users: Option<u64>, default: Duration) -> Rig {
    let mut session = FakeSession::new(kind);
    session.databases = vec!["shop".into()];
    let session = session.arc();
    let provider = FakeProvider::new();
    provider.with_session(ID, session.clone());
    // The session a transaction or a pinned session gets is the same one.
    let mut info = connection(ID, kind, Some(AgentAccess::ReadWrite));
    info.statement_timeout_secs = users;
    let dir = tempfile::tempdir().unwrap();
    let audit_path = dir.path().join("audit.jsonl");
    let audit = Arc::new(AuditLog::open(&audit_path, AuditConfig::default()).unwrap());
    let catalog = FakeCatalog::new(vec![info]);
    let layer = ToolLayer::new(catalog.clone(), provider, "test")
        .with_audit(Arc::clone(&audit))
        .with_limits(Limits { statement_timeout: default, ..Limits::default() })
        .with_approver(ScriptedApprover::new(ApprovalDecision::Approve, true))
        .with_transactions()
        .with_pinned_sessions();
    let opened = layer.call("open_session", json!({"connection_id": ID}));
    assert!(matches!(opened, ToolOutcome::Success(_)), "{opened:?}");
    Rig { layer, catalog, session, audit, audit_path, _dir: dir }
}

impl Rig {
    fn call(&self, tool: &str, mut args: Value) -> ToolOutcome {
        args["connection_id"] = json!(ID);
        self.layer.call(tool, args)
    }

    fn query(&self, extra: Value) -> ToolOutcome {
        let mut args = json!({"statement": "SELECT 1"});
        args.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        self.call("execute_query", args)
    }

    /// Every statement now takes `time`, unless it is cancelled first.
    fn takes(&self, time: Duration) {
        self.session.set_behavior(Behavior::Script(Box::new(move |request, cancel| {
            let started = Instant::now();
            while started.elapsed() < time {
                if cancel.is_cancelled() {
                    return Err(engine_agent::AgentError::Cancelled);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(QueryResult {
                columns: vec![ResultColumn { name: "n".into(), data_type: "integer".into() }],
                rows: vec![vec!["1".into()]],
                row_count: 1,
                truncated: false,
                truncation: None,
                cells_truncated: 0,
                affected_rows: None,
                row_limit: request.row_limit,
                read_only_enforced: request.read_only,
                elapsed_ms: 0,
                paging: Default::default(),
            })
        })));
    }
}

fn code(outcome: &ToolOutcome) -> &str {
    outcome.code().unwrap_or("ok")
}

fn text(outcome: &ToolOutcome) -> String {
    outcome.to_text()
}

const DEFAULT: Duration = Duration::from_secs(30);

#[test]
fn a_value_outside_1_to_600_is_refused_by_every_tool_that_takes_it() {
    let rig = rig(ConnectionKind::PostgreSql, None, DEFAULT);
    for secs in [0, -1, 601] {
        for (tool, args) in [
            ("execute_query", json!({"statement": "SELECT 1", "timeout_secs": secs})),
            ("execute_batch", json!({"script": "SELECT 1", "timeout_secs": secs})),
            ("explain_query", json!({"statement": "SELECT 1", "timeout_secs": secs})),
        ] {
            let outcome = rig.call(tool, args);
            assert_eq!(code(&outcome), "agent.invalid_arguments", "{tool} {secs}");
            assert!(text(&outcome).contains("from 1 to 600"), "{}", text(&outcome));
        }
    }
    assert_eq!(rig.session.run_count(), 0);
    for secs in [1, 600] {
        assert_eq!(code(&rig.query(json!({"timeout_secs": secs}))), "ok");
    }
}

#[test]
fn the_users_own_query_timeout_is_the_most_a_call_may_ask_for() {
    let rig = rig(ConnectionKind::PostgreSql, Some(20), DEFAULT);
    let outcome = rig.query(json!({"timeout_secs": 21}));
    assert_eq!(code(&outcome), "agent.invalid_arguments");
    let message = text(&outcome);
    assert!(message.contains("(20 s)") && message.contains("only ask for less"), "{message}");
    assert_eq!(rig.session.run_count(), 0);
    assert_eq!(code(&rig.query(json!({"timeout_secs": 20}))), "ok");
}

#[test]
fn a_call_without_a_user_timeout_may_run_longer_than_the_default() {
    let rig = rig(ConnectionKind::PostgreSql, None, Duration::from_millis(100));
    rig.takes(Duration::from_millis(400));
    let cut = rig.query(json!({}));
    assert_eq!(code(&cut), "agent.limit", "{}", text(&cut));
    assert!(text(&cut).contains("pass `timeout_secs` (up to 600)"), "{}", text(&cut));
    for (tool, args) in [
        ("execute_query", json!({"statement": "SELECT 1", "timeout_secs": 5})),
        ("explain_query", json!({"statement": "SELECT 1", "timeout_secs": 5})),
    ] {
        let outcome = rig.call(tool, args);
        assert_eq!(code(&outcome), "ok", "{tool}: {}", text(&outcome));
    }
    let batch = rig.call("execute_batch", json!({"script": "SELECT 1; SELECT 2", "timeout_secs": 5}));
    assert!(text(&batch).contains("\"ok\":true") || text(&batch).contains("\"ok\": true"), "{}", text(&batch));
}

#[test]
fn a_lower_value_cuts_the_statement_and_the_hint_stops_at_the_users_limit() {
    let rig = rig(ConnectionKind::PostgreSql, Some(5), DEFAULT);
    rig.takes(Duration::from_secs(30));
    let started = Instant::now();
    let outcome = rig.query(json!({"timeout_secs": 1}));
    assert!(started.elapsed() < Duration::from_secs(4));
    let message = text(&outcome);
    assert!(message.contains("1 s statement timeout; pass `timeout_secs` (up to 5)"), "{message}");
}

#[test]
fn no_hint_where_nothing_longer_can_be_asked() {
    let rig = rig(ConnectionKind::PostgreSql, Some(1), DEFAULT);
    rig.takes(Duration::from_secs(30));
    let message = text(&rig.query(json!({})));
    assert!(message.contains("1 s statement timeout") && !message.contains("timeout_secs"), "{message}");
}

#[test]
fn a_lock_timeout_has_to_be_below_the_calls_own_timeout() {
    let rig = rig(ConnectionKind::PostgreSql, None, DEFAULT);
    assert_eq!(code(&rig.query(json!({"lock_timeout_secs": 40}))), "agent.invalid_arguments");
    for args in [json!({"lock_timeout_secs": 40, "timeout_secs": 60}), json!({"lock_timeout_secs": 4, "timeout_secs": 5})] {
        let outcome = rig.query(args);
        assert_eq!(code(&outcome), "ok", "{}", text(&outcome));
    }
    let lowered = rig.query(json!({"lock_timeout_secs": 5, "timeout_secs": 5}));
    assert_eq!(code(&lowered), "agent.invalid_arguments");
    assert!(text(&lowered).contains("statement timeout (5 s)"), "{}", text(&lowered));
}

#[test]
fn it_holds_in_a_transaction_and_in_a_pinned_session() {
    let rig = rig(ConnectionKind::PostgreSql, None, Duration::from_millis(100));
    let ok = |outcome: ToolOutcome| match outcome {
        ToolOutcome::Success(value) => value,
        ToolOutcome::Failure(error) => panic!("{error:?}"),
    };
    let tx = ok(rig.layer.call("begin_transaction", json!({"connection_id": ID})))["transaction_id"].clone();
    let pinned = ok(rig.layer.call("open_session", json!({"connection_id": ID, "pinned": true})))["session_id"].clone();
    rig.takes(Duration::from_millis(300));
    ok(rig.query(json!({"transaction_id": tx, "timeout_secs": 5})));
    ok(rig.query(json!({"session_id": pinned, "timeout_secs": 5})));
    ok(rig.layer.call("rollback_transaction", json!({"transaction_id": tx})));
    // A script's own transaction begins and commits under it too.
    let script = ok(rig.call(
        "execute_batch",
        json!({"script": "INSERT INTO t VALUES (1)", "use_transaction": true, "timeout_secs": 5}),
    ));
    assert_eq!(script["transaction"], "committed", "{script}");
}

#[test]
fn a_mongodb_shell_command_gets_it_as_its_server_time_limit() {
    let rig = rig(ConnectionKind::MongoDb, None, DEFAULT);
    rig.session.set_mongo(|_, _, _| {
        Ok(Bson::Document(doc! {"cursor": {"firstBatch": [], "id": 0_i64, "ns": "shop.c"}, "ok": 1.0}).into_canonical_extjson())
    });
    let outcome = rig.call("execute_query", json!({"database": "shop", "statement": "db.c.find({})", "timeout_secs": 120}));
    assert_eq!(code(&outcome), "ok", "{}", text(&outcome));
    assert_eq!(*rig.session.mongo_max_times.lock().unwrap(), [Duration::from_secs(120)]);
}

/// Statements that hold `slow` run until they are cancelled; the others answer at once.
fn slow_statements(rig: &Rig) {
    rig.session.set_behavior(Behavior::Script(Box::new(|request, cancel| {
        while request.text.contains("slow") {
            if cancel.is_cancelled() {
                return Err(engine_agent::AgentError::Cancelled);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(QueryResult {
            columns: vec![ResultColumn { name: "n".into(), data_type: "integer".into() }],
            rows: vec![vec!["1".into()]],
            row_count: 1,
            truncated: false,
            truncation: None,
            cells_truncated: 0,
            affected_rows: Some(1),
            row_limit: request.row_limit,
            read_only_enforced: request.read_only,
            elapsed_ms: 0,
            paging: Default::default(),
        })
    })));
}

fn script(rig: &Rig, script: &str) -> Value {
    match rig.call("execute_batch", json!({"script": script, "continue_on_error": true, "timeout_secs": 1})) {
        ToolOutcome::Success(value) => value,
        ToolOutcome::Failure(error) => panic!("{error:?}"),
    }
}

/// `ok` of each statement that ran.
fn outcomes(result: &Value) -> Vec<bool> {
    result["statements"].as_array().unwrap().iter().map(|one| one["ok"].as_bool().unwrap()).collect()
}

#[test]
fn a_statement_that_times_out_does_not_take_the_ones_after_it_with_it() {
    let rig = rig(ConnectionKind::PostgreSql, None, DEFAULT);
    slow_statements(&rig);
    let read = script(&rig, "SELECT slow; SELECT 2");
    assert_eq!(outcomes(&read), [false, true], "{read}");
    assert!(read["statements"][0]["error"]["message"].as_str().unwrap().contains("1 s statement timeout"), "{read}");
    let write = script(&rig, "SELECT slow; INSERT INTO t VALUES (1)");
    assert_eq!((outcomes(&write), write["changes"].as_u64()), (vec![false, true], Some(1)), "{write}");
    let around = script(&rig, "INSERT INTO t VALUES (1); SELECT slow; INSERT INTO t VALUES (2)");
    assert_eq!((outcomes(&around), around["changes"].as_u64()), (vec![true, false, true], Some(2)), "{around}");
}

#[test]
fn a_cancel_of_the_call_still_ends_the_script_in_the_statement_it_runs() {
    let rig = rig(ConnectionKind::PostgreSql, None, DEFAULT);
    slow_statements(&rig);
    let cancel = engine_agent::CancelToken::new();
    let args = json!({"connection_id": ID, "script": "SELECT 1; SELECT slow; SELECT 3", "continue_on_error": true});
    let outcome = std::thread::scope(|scope| {
        scope.spawn(|| {
            while rig.session.run_count() < 2 {
                std::thread::sleep(Duration::from_millis(2));
            }
            cancel.cancel();
        });
        rig.layer.call_cancellable("execute_batch", args, &cancel)
    });
    assert_eq!(code(&outcome), "agent.cancelled", "{}", text(&outcome));
    assert_eq!(rig.session.run_count(), 2, "the third statement never ran");
}

#[test]
fn a_cancel_between_the_last_statement_and_the_commit_rolls_the_script_back() {
    let rig = rig(ConnectionKind::PostgreSql, None, DEFAULT);
    let cancel = engine_agent::CancelToken::new();
    let late = cancel.clone();
    // The cancel arrives as the last statement answers: it has run, the commit has not started.
    rig.session.set_behavior(Behavior::Script(Box::new(move |request, _| {
        if request.text.contains("last") {
            late.cancel();
        }
        Ok(QueryResult {
            columns: Vec::new(),
            rows: Vec::new(),
            row_count: 0,
            truncated: false,
            truncation: None,
            cells_truncated: 0,
            affected_rows: Some(1),
            row_limit: request.row_limit,
            read_only_enforced: false,
            elapsed_ms: 0,
            paging: Default::default(),
        })
    })));
    let args = json!({"connection_id": ID, "script": "INSERT INTO t VALUES ('first'); INSERT INTO t VALUES ('last')", "use_transaction": true});
    let outcome = rig.layer.call_cancellable("execute_batch", args, &cancel);
    assert_eq!(code(&outcome), "agent.cancelled", "{}", text(&outcome));
    assert_eq!(rig.session.control_calls(), [TxControl::Begin, TxControl::Rollback]);
}

#[test]
fn a_commit_refused_before_it_is_sent_is_not_in_the_audit_line() {
    let rig = rig(ConnectionKind::PostgreSql, None, DEFAULT);
    let catalog = rig.catalog.clone();
    // The access is lowered as the last statement answers: the commit is refused and never sent.
    rig.session.set_behavior(Behavior::Script(Box::new(move |request, _| {
        if request.text.contains("last") {
            catalog.update(ID, |info| info.agent_access = Some(AgentAccess::Read));
        }
        Ok(QueryResult {
            columns: Vec::new(),
            rows: Vec::new(),
            row_count: 0,
            truncated: false,
            truncation: None,
            cells_truncated: 0,
            affected_rows: Some(1),
            row_limit: request.row_limit,
            read_only_enforced: false,
            elapsed_ms: 0,
            paging: Default::default(),
        })
    })));
    let outcome = rig.call("execute_batch", json!({"script": "INSERT INTO t VALUES ('last')", "use_transaction": true}));
    assert_eq!(code(&outcome), "agent.access_denied", "{}", text(&outcome));
    assert_eq!(rig.session.control_calls(), [TxControl::Begin, TxControl::Rollback]);
    rig.audit.flush();
    let entries = engine_agent::read_entries(&rig.audit_path, 100).unwrap().entries;
    let entry = entries.iter().find(|entry| entry.tool == "execute_batch").unwrap();
    assert!(entry.statement.as_deref().unwrap().contains("INSERT INTO t"), "{entry:?}");
}
