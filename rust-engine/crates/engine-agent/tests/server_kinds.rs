//! SQL Server, Oracle and Db2 through the tool layer, against in-memory fakes: reads run read-only,
//! changes are approved, a production connection takes none, what reaches beyond the tables is
//! refused, and explain and transactions say what each engine needs.

use engine_agent::testing::{connection, FakeCatalog, FakeProvider, FakeSession, ScriptedApprover};
use engine_agent::{read_entries, AgentAccess, ApprovalDecision, AuditConfig, AuditLog, ConnectionKind, ToolLayer, ToolOutcome, TxControl};
use serde_json::{json, Value};
use std::sync::Arc;

const KINDS: [(&str, ConnectionKind); 3] = [
    ("ms", ConnectionKind::Mssql),
    ("ora", ConnectionKind::Oracle),
    ("db2", ConnectionKind::Db2),
];

struct Fixture {
    layer: ToolLayer,
    catalog: Arc<FakeCatalog>,
    approver: Arc<ScriptedApprover>,
    shared: Vec<Arc<FakeSession>>,
    own: Vec<Arc<FakeSession>>,
}

fn fixture(access: AgentAccess) -> Fixture {
    let provider = FakeProvider::new();
    let (mut shared, mut own, mut infos) = (Vec::new(), Vec::new(), Vec::new());
    for (id, kind) in KINDS {
        let main = FakeSession::new(kind).arc();
        let extra = FakeSession::new(kind).arc();
        provider.with_session(id, Arc::clone(&main));
        provider.with_extra_session(id, Arc::clone(&extra));
        shared.push(main);
        own.push(extra);
        infos.push(connection(id, kind, Some(access)));
    }
    let catalog = FakeCatalog::new(infos);
    let approver = ScriptedApprover::new(ApprovalDecision::Approve, false);
    let layer = ToolLayer::new(catalog.clone(), provider, "test")
        .with_approver(approver.clone())
        .with_transactions();
    for (id, _) in KINDS {
        let opened = layer.call("open_session", json!({"connection_id": id}));
        assert!(!opened.is_error(), "{id}: {opened:?}");
    }
    Fixture { layer, catalog, approver, shared, own }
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

fn query(id: &str, sql: &str) -> Value {
    json!({"connection_id": id, "statement": sql})
}

#[test]
fn the_three_kinds_are_listed_by_their_driver_ids() {
    let fx = fixture(AgentAccess::ReadWrite);
    let listed = fx.layer.call("list_connections", json!({}));
    let ToolOutcome::Success(value) = listed else { panic!("{listed:?}") };
    let kinds: Vec<&str> = value["connections"]
        .as_array()
        .unwrap()
        .iter()
        .map(|connection| connection["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["db2", "mssql", "oracle"]);
    for (_, kind) in KINDS {
        assert_eq!(ConnectionKind::from_driver_id(kind.driver_id()), Some(kind));
    }
}

#[test]
fn a_read_runs_read_only_and_a_change_is_approved_first() {
    let fx = fixture(AgentAccess::ReadWrite);
    for (index, (id, _)) in KINDS.iter().enumerate() {
        let read = fx.layer.call("execute_query", query(id, "SELECT a FROM t WHERE b = 1"));
        assert!(!read.is_error(), "{id}: {read:?}");
        assert_eq!(*fx.shared[index].read_only_runs.lock().unwrap(), [true], "{id}");
        let write = fx.layer.call("execute_query", query(id, "UPDATE t SET a = 1 WHERE b = 2"));
        assert!(!write.is_error(), "{id}: {write:?}");
        assert_eq!(fx.shared[index].read_only_runs.lock().unwrap().last(), Some(&false), "{id}");
    }
    let asked = fx.approver.asked.lock().unwrap();
    assert_eq!(asked.len(), 3, "one question for each change, none for the reads");
    assert!(asked.iter().all(|(statement, danger)| statement.starts_with("UPDATE") && danger.is_none()));
}

#[test]
fn a_read_only_connection_type_takes_no_change() {
    let fx = fixture(AgentAccess::ReadWrite);
    for (id, _) in KINDS {
        fx.catalog.update(id, |info| info.connection_type.read_only = true);
        let outcome = fx.layer.call("execute_query", query(id, "INSERT INTO t VALUES (1)"));
        assert_eq!(code(&outcome), "agent.write_refused", "{id}: {}", message(&outcome));
        let read = fx.layer.call("execute_query", query(id, "SELECT 1"));
        assert!(!read.is_error(), "{id}: {read:?}");
    }
    assert!(fx.approver.asked.lock().unwrap().is_empty());
    for (index, _) in KINDS.iter().enumerate() {
        assert_eq!(fx.shared[index].read_only_runs.lock().unwrap().as_slice(), [true]);
    }
}

#[test]
fn access_read_takes_reads_only() {
    let fx = fixture(AgentAccess::Read);
    for (id, _) in KINDS {
        assert!(!fx.layer.call("execute_query", query(id, "SELECT 1")).is_error(), "{id}");
        let outcome = fx.layer.call("execute_query", query(id, "DELETE FROM t WHERE a = 1"));
        assert_eq!(code(&outcome), "agent.write_refused", "{id}");
    }
}

#[test]
fn what_reaches_beyond_the_tables_and_server_administration_are_refused() {
    let fx = fixture(AgentAccess::ReadWrite);
    for (id, sql, wanted) in [
        ("ms", "SELECT * FROM OPENROWSET(BULK 'x', SINGLE_CLOB) AS r", "agent.blocked_function"),
        ("ora", "SELECT UTL_HTTP.REQUEST('http://x') FROM dual", "agent.blocked_function"),
        ("ora", "SELECT * FROM t@remote", "agent.blocked_function"),
        ("db2", "SELECT NEXT VALUE FOR s FROM sysibm.sysdummy1", "agent.blocked_function"),
        ("ms", "USE other", "agent.unsupported"),
        ("ora", "ALTER SESSION SET current_schema = x", "agent.unsupported"),
        ("ms", "EXEC xp_cmdshell 'dir'", "agent.dangerous_refused"),
        ("ora", "ALTER SYSTEM SET x = 1", "agent.dangerous_refused"),
        ("db2", "CALL SYSPROC.ADMIN_CMD('x')", "agent.blocked_function"),
        ("db2", "CALL SYSPROC.ADMIN_REMOVE_MSGS('x')", "agent.dangerous_refused"),
    ] {
        let outcome = fx.layer.call("execute_query", query(id, sql));
        assert!(outcome.is_error(), "{id}: {sql}");
        assert_eq!(code(&outcome), wanted, "{id}: {sql}: {}", message(&outcome));
    }
    for session in &fx.shared {
        assert_eq!(session.run_count(), 0, "nothing of that reached a server");
    }
}

/// Firebird has its own fixture: the kinds above are counted by their tests.
#[test]
fn firebird_reads_read_only_asks_for_a_change_and_refuses_what_reaches_beyond_the_tables() {
    let provider = FakeProvider::new();
    let (main, extra) = (FakeSession::new(ConnectionKind::Firebird).arc(), FakeSession::new(ConnectionKind::Firebird).arc());
    provider.with_session("fb", Arc::clone(&main));
    provider.with_extra_session("fb", Arc::clone(&extra));
    let catalog = FakeCatalog::new(vec![connection("fb", ConnectionKind::Firebird, Some(AgentAccess::ReadWrite))]);
    let approver = ScriptedApprover::new(ApprovalDecision::Approve, false);
    let layer = ToolLayer::new(catalog, provider, "test").with_approver(approver.clone()).with_transactions();
    assert!(!layer.call("open_session", json!({"connection_id": "fb"})).is_error());
    assert_eq!(ConnectionKind::from_driver_id("firebird"), Some(ConnectionKind::Firebird));
    // A read runs read-only (through the driver's read-only transaction), a change is approved first.
    let read = layer.call("execute_query", query("fb", "SELECT FIRST 5 a FROM t ORDER BY a"));
    assert!(!read.is_error(), "{read:?}");
    assert_eq!(*main.read_only_runs.lock().unwrap(), [true]);
    let write = layer.call("execute_query", query("fb", "UPDATE t SET a = 1 WHERE b = 2"));
    assert!(!write.is_error(), "{write:?}");
    assert_eq!(main.read_only_runs.lock().unwrap().last(), Some(&false));
    assert_eq!(approver.asked.lock().unwrap().len(), 1);
    // What advances a generator, sets a context variable, runs text built at run time, reaches a native library or a file, or
    // administers accounts never reaches the server.
    for (sql, wanted) in [
        ("SELECT GEN_ID(g, 1) FROM RDB$DATABASE", "agent.blocked_function"),
        ("SELECT NEXT VALUE FOR g FROM RDB$DATABASE", "agent.blocked_function"),
        ("SELECT RDB$SET_CONTEXT('USER_SESSION', 'x', 1) FROM RDB$DATABASE", "agent.blocked_function"),
        ("EXECUTE BLOCK AS BEGIN EXECUTE STATEMENT 'drop table t' END", "agent.dangerous_refused"),
        // The `;` of a block's body does not make it two statements: the block is judged whole.
        ("EXECUTE BLOCK AS BEGIN EXECUTE STATEMENT 'drop table t'; END", "agent.dangerous_refused"),
        ("EXECUTE PROCEDURE p", "agent.unsupported"),
        ("SET TRANSACTION READ WRITE", "agent.unsupported"),
        ("CREATE USER bob PASSWORD 'x'", "agent.dangerous_refused"),
        ("GRANT SELECT ON t TO bob", "agent.dangerous_refused"),
        ("CREATE FUNCTION f RETURNS INTEGER EXTERNAL NAME 'lib!f' ENGINE UDR", "agent.dangerous_refused"),
        ("CREATE TABLE t EXTERNAL FILE '/etc/passwd' (a CHAR(10))", "agent.dangerous_refused"),
    ] {
        let outcome = layer.call("execute_query", query("fb", sql));
        assert!(outcome.is_error(), "{sql}");
        assert_eq!(code(&outcome), wanted, "{sql}: {}", message(&outcome));
    }
    assert_eq!(main.run_count(), 2, "only the read and the approved change reached a server");
    // No plan statement an agent may run, and a transaction says SET TRANSACTION.
    let explain = layer.call("explain_query", json!({"connection_id": "fb", "statement": "SELECT 1 FROM RDB$DATABASE"}));
    assert_eq!(code(&explain), "agent.unsupported");
    assert!(message(&explain).contains("explain_query is not available"));
    let transaction = layer.call("begin_transaction", json!({"connection_id": "fb"}));
    assert!(!transaction.is_error(), "{transaction:?}");
    assert_eq!(extra.control_calls(), [TxControl::Begin]);
    assert_eq!(TxControl::Begin.sql_for(ConnectionKind::Firebird), "SET TRANSACTION");
}

/// Trino has no read-only run (the driver does not offer one), so a read is judged by the classifier and the denylist alone, says
/// it is not enforced, and the table functions that hand a text to a data source never reach the server.
#[test]
fn trino_reads_unenforced_asks_for_a_change_and_refuses_what_hands_text_to_a_source() {
    let provider = FakeProvider::new();
    let mut session = FakeSession::new(ConnectionKind::Trino);
    session.read_only_capable = false;
    let main = session.arc();
    provider.with_session("tr", Arc::clone(&main));
    provider.with_extra_session("tr", FakeSession::new(ConnectionKind::Trino).arc());
    let catalog = FakeCatalog::new(vec![connection("tr", ConnectionKind::Trino, Some(AgentAccess::ReadWrite))]);
    let approver = ScriptedApprover::new(ApprovalDecision::Approve, false);
    let layer = ToolLayer::new(catalog, provider, "test").with_approver(approver.clone()).with_transactions();
    assert!(!layer.call("open_session", json!({"connection_id": "tr"})).is_error());
    assert_eq!(ConnectionKind::from_driver_id("trino"), Some(ConnectionKind::Trino));
    let ToolOutcome::Success(read) = layer.call("execute_query", query("tr", "SELECT a FROM tpch.tiny.nation LIMIT 5")) else {
        panic!("the read failed")
    };
    assert_eq!(read["read_only_enforced"], false);
    assert!(approver.asked.lock().unwrap().is_empty());
    // A change is approved first; a CALL is a change, and one that stops queries or runs text on a source is dangerous.
    assert!(!layer.call("execute_query", query("tr", "INSERT INTO memory.default.t VALUES (1)")).is_error());
    assert_eq!(approver.asked.lock().unwrap().len(), 1);
    for (sql, wanted) in [
        ("SELECT * FROM TABLE(mysql.system.query(query => 'DELETE FROM t'))", "agent.blocked_function"),
        ("CALL system.runtime.kill_query(query_id => 'x', message => 'y')", "agent.dangerous_refused"),
        ("CALL mysql.system.execute(query => 'DROP TABLE t')", "agent.dangerous_refused"),
        ("CALL iceberg.system.rollback_to_snapshot('s', 't', 1)", "agent.dangerous_refused"),
        ("SELECT * FROM TABLE(sqlserver.system.procedure(query => 'EXECUTE dbo.purge'))", "agent.blocked_function"),
        ("SELECT * FROM TABLE(hive.system.unload(input => TABLE(t), location => 's3://b/p', format => 'ORC'))", "agent.blocked_function"),
        ("GRANT SELECT ON t TO USER bob", "agent.dangerous_refused"),
        ("CREATE CATALOG c USING postgresql WITH (\"connection-url\" = 'x')", "agent.dangerous_refused"),
        ("EXECUTE IMMEDIATE 'DROP TABLE t'", "agent.unsupported"),
        ("USE tpch.tiny", "agent.unsupported"),
        ("SET SESSION query_max_run_time = '1m'", "agent.unsupported"),
    ] {
        let outcome = layer.call("execute_query", query("tr", sql));
        assert!(outcome.is_error(), "{sql}");
        assert_eq!(code(&outcome), wanted, "{sql}: {}", message(&outcome));
    }
    // `explain_query` puts EXPLAIN in front: `ANALYZE DELETE` runs the delete, so it is the dangerous change it is.
    let explain = layer.call("explain_query", query("tr", "ANALYZE DELETE FROM memory.default.t"));
    assert_eq!(code(&explain), "agent.dangerous_refused", "{}", message(&explain));
    assert_eq!(main.run_count(), 2, "only the read and the approved change reached a server");
    let transaction = layer.call("begin_transaction", json!({"connection_id": "tr"}));
    assert_eq!(code(&transaction), "agent.unsupported", "{}", message(&transaction));
}

#[test]
fn explain_is_refused_on_sql_server_and_db2_and_a_change_on_oracle() {
    let fx = fixture(AgentAccess::ReadWrite);
    for id in ["ms", "db2"] {
        let outcome = fx.layer.call("explain_query", json!({"connection_id": id, "statement": "SELECT 1"}));
        assert_eq!(code(&outcome), "agent.unsupported", "{id}");
        assert!(message(&outcome).contains("explain_query is not available"), "{id}");
    }
    // Oracle: the plan goes to PLAN_TABLE (approved like a change), then it is read back.
    let outcome = fx.layer.call("explain_query", json!({"connection_id": "ora", "statement": "SELECT * FROM t"}));
    assert!(!outcome.is_error(), "{outcome:?}");
    let runs = fx.shared[1].runs.lock().unwrap().clone();
    assert_eq!(runs.len(), 2, "{runs:?}");
    assert!(runs[0].0.starts_with("EXPLAIN PLAN SET STATEMENT_ID"), "{runs:?}");
    assert!(runs[1].0.contains("FROM plan_table"), "{runs:?}");
    assert_eq!(fx.shared[1].read_only_runs.lock().unwrap().as_slice(), [false, true]);
    assert_eq!(fx.approver.asked.lock().unwrap().len(), 1);
    // With access `read` nothing is written, so nothing is explained.
    fx.catalog.update("ora", |info| info.agent_access = Some(AgentAccess::Read));
    let outcome = fx.layer.call("explain_query", json!({"connection_id": "ora", "statement": "SELECT * FROM t"}));
    assert_eq!(code(&outcome), "agent.write_refused", "{}", message(&outcome));
}

#[test]
fn a_transaction_is_begun_the_way_each_driver_reads_it() {
    let fx = fixture(AgentAccess::ReadWrite);
    for (index, (id, _)) in KINDS.iter().enumerate() {
        fx.layer.call("open_session", json!({"connection_id": id}));
        let begun = fx.layer.call("begin_transaction", json!({"connection_id": id}));
        let ToolOutcome::Success(value) = begun else { panic!("{id}: {begun:?}") };
        let transaction = value["transaction_id"].as_str().unwrap().to_owned();
        let write = fx.layer.call(
            "execute_query",
            json!({"connection_id": id, "statement": "DELETE FROM t WHERE a = 1", "transaction_id": transaction}),
        );
        assert!(!write.is_error(), "{id}: {write:?}");
        assert_eq!(fx.own[index].run_count(), 1, "{id}: the change ran on the transaction's own session");
        let rolled = fx.layer.call("rollback_transaction", json!({"transaction_id": transaction}));
        assert!(!rolled.is_error(), "{id}: {rolled:?}");
        assert_eq!(fx.own[index].control_calls(), [TxControl::Begin, TxControl::Rollback], "{id}");
    }
    assert_eq!(TxControl::Begin.sql_for(ConnectionKind::Mssql), "BEGIN TRANSACTION");
    assert_eq!(TxControl::Begin.sql_for(ConnectionKind::Oracle), "SET TRANSACTION READ WRITE");
    assert_eq!(TxControl::Begin.sql_for(ConnectionKind::Db2), "BEGIN TRANSACTION");
    assert_eq!(TxControl::Begin.sql_for(ConnectionKind::PostgreSql), "BEGIN");
    assert_eq!(TxControl::Commit.sql_for(ConnectionKind::Oracle), "COMMIT");
}

#[test]
fn oracle_ddl_is_refused_inside_a_transaction_because_the_server_commits_it() {
    let fx = fixture(AgentAccess::ReadWrite);
    fx.layer.call("open_session", json!({"connection_id": "ora"}));
    let begun = fx.layer.call("begin_transaction", json!({"connection_id": "ora"}));
    let ToolOutcome::Success(value) = begun else { panic!("{begun:?}") };
    let transaction = value["transaction_id"].as_str().unwrap();
    let outcome = fx.layer.call(
        "execute_query",
        json!({"connection_id": "ora", "statement": "CREATE TABLE t2 (a number)", "transaction_id": transaction}),
    );
    assert_eq!(code(&outcome), "agent.unsupported", "{}", message(&outcome));
    assert!(message(&outcome).contains("COMMIT the transaction by itself"));
    // SQL Server and Db2 run DDL inside a transaction.
    for id in ["ms", "db2"] {
        fx.layer.call("open_session", json!({"connection_id": id}));
        let begun = fx.layer.call("begin_transaction", json!({"connection_id": id}));
        let ToolOutcome::Success(value) = begun else { panic!("{begun:?}") };
        let transaction = value["transaction_id"].as_str().unwrap();
        let outcome = fx.layer.call(
            "execute_query",
            json!({"connection_id": id, "statement": "CREATE TABLE t2 (a int)", "transaction_id": transaction}),
        );
        assert!(!outcome.is_error(), "{id}: {outcome:?}");
    }
}

#[test]
fn a_lock_timeout_is_not_available() {
    let fx = fixture(AgentAccess::ReadWrite);
    for (id, _) in KINDS {
        let outcome = fx.layer.call(
            "execute_query",
            json!({"connection_id": id, "statement": "UPDATE t SET a = 1 WHERE b = 1", "lock_timeout_secs": 5}),
        );
        assert_eq!(code(&outcome), "agent.unsupported", "{id}");
    }
}

/// Cassandra and ScyllaDB advertise a read-only run, but only the driver's own classifier enforces it: the agent judges the text
/// first. A read runs read-only, a change is approved, a DELETE is dangerous (the agent cannot tell a row from a partition), a
/// batch is one change, `USE` is refused, and there is no process list, statistics, transaction or dependency list.
#[test]
fn cassandra_reads_enforced_asks_for_a_change_and_has_no_session_tools() {
    let provider = FakeProvider::new();
    let main = FakeSession::new(ConnectionKind::Cassandra).arc();
    provider.with_session("cas", Arc::clone(&main));
    provider.with_extra_session("cas", FakeSession::new(ConnectionKind::Cassandra).arc());
    let catalog = FakeCatalog::new(vec![connection("cas", ConnectionKind::Cassandra, Some(AgentAccess::ReadWrite))]);
    let approver = ScriptedApprover::new(ApprovalDecision::Approve, false);
    let layer = ToolLayer::new(catalog, provider, "test").with_approver(approver.clone()).with_transactions();
    assert!(!layer.call("open_session", json!({"connection_id": "cas"})).is_error());
    assert_eq!(ConnectionKind::from_driver_id("cassandra"), Some(ConnectionKind::Cassandra));
    let ToolOutcome::Success(read) = layer.call("execute_query", query("cas", "SELECT * FROM shop.orders WHERE id = 1")) else {
        panic!("the read failed")
    };
    assert_eq!(read["read_only_enforced"], true);
    assert!(approver.asked.lock().unwrap().is_empty());
    // `LIST ROLES` is a read too, run as it is (the driver's read-only run takes no `LIST`), and the result says it was not enforced.
    let ToolOutcome::Success(list) = layer.call("execute_query", query("cas", "LIST ROLES")) else { panic!("the list failed") };
    assert_eq!(list["read_only_enforced"], false);
    assert!(approver.asked.lock().unwrap().is_empty());
    assert_eq!(main.read_only_runs.lock().unwrap().as_slice(), [true, false]);
    // A change is approved first, and so is a batch (one statement).
    assert!(!layer.call("execute_query", query("cas", "INSERT INTO shop.orders (id) VALUES (1)")).is_error());
    assert!(!layer.call("execute_query", query("cas", "BEGIN BATCH INSERT INTO shop.orders (id) VALUES (2); UPDATE shop.orders SET v = 1 WHERE id = 2; APPLY BATCH")).is_error());
    assert_eq!(approver.asked.lock().unwrap().len(), 2);
    for (sql, wanted) in [
        ("DELETE FROM shop.orders WHERE id = 1", "agent.dangerous_refused"),
        ("TRUNCATE shop.orders", "agent.dangerous_refused"),
        ("DROP KEYSPACE shop", "agent.dangerous_refused"),
        ("GRANT SELECT ON KEYSPACE shop TO bob", "agent.dangerous_refused"),
        ("CREATE ROLE bob WITH PASSWORD = 'x'", "agent.dangerous_refused"),
        ("USE shop", "agent.unsupported"),
    ] {
        let outcome = layer.call("execute_query", query("cas", sql));
        assert!(outcome.is_error(), "{sql}");
        assert_eq!(code(&outcome), wanted, "{sql}: {}", message(&outcome));
    }
    for tool in ["list_processes", "server_stats", "begin_transaction"] {
        let outcome = layer.call(tool, json!({"connection_id": "cas"}));
        assert!(outcome.is_error(), "{tool}");
    }
}

/// Elasticsearch and OpenSearch: a SQL statement is judged like SQL, a console request by its path. A read runs read-only, a document
/// change is approved, what removes or administers is dangerous, a script is refused, and there is no session tool.
#[test]
fn elasticsearch_judges_a_console_request_by_its_path_and_has_no_script_or_session_tools() {
    let provider = FakeProvider::new();
    let main = FakeSession::new(ConnectionKind::Elasticsearch).arc();
    provider.with_session("es", Arc::clone(&main));
    let catalog = FakeCatalog::new(vec![connection("es", ConnectionKind::Elasticsearch, Some(AgentAccess::ReadWrite))]);
    let approver = ScriptedApprover::new(ApprovalDecision::Approve, false);
    let layer = ToolLayer::new(catalog, provider, "test").with_approver(approver.clone());
    assert!(!layer.call("open_session", json!({"connection_id": "es"})).is_error());
    assert_eq!(ConnectionKind::from_driver_id("elasticsearch"), Some(ConnectionKind::Elasticsearch));
    for text in ["SELECT * FROM shop", "GET shop/_search {\"query\":{\"match_all\":{}}}", "GET _cat/indices?format=json", "POST shop/_count"] {
        let ToolOutcome::Success(read) = layer.call("execute_query", query("es", text)) else { panic!("{text} failed") };
        assert_eq!(read["read_only_enforced"], true, "{text}");
    }
    assert!(approver.asked.lock().unwrap().is_empty());
    for text in ["POST shop/_doc {\"a\":1}", "PUT shop/_doc/1 {\"a\":1}", "POST shop/_update_by_query {\"query\":{\"term\":{\"a\":1}}}", "PUT shop {}"] {
        assert!(!layer.call("execute_query", query("es", text)).is_error(), "{text}");
    }
    assert_eq!(approver.asked.lock().unwrap().len(), 4);
    // The driver asks for `confirmed` on every request that is not a read: the approval is that confirmation.
    let runs = main.runs.lock().unwrap().clone();
    for text in ["POST shop/_doc {\"a\":1}", "PUT shop/_doc/1 {\"a\":1}", "POST shop/_update_by_query {\"query\":{\"term\":{\"a\":1}}}", "PUT shop {}"] {
        assert!(runs.contains(&(text.to_owned(), true)), "{text} reached the driver unconfirmed: {runs:?}");
    }
    for text in ["SELECT * FROM shop", "GET shop/_search {\"query\":{\"match_all\":{}}}"] {
        assert!(runs.iter().any(|(run, confirmed)| run == text && !confirmed), "{text}");
    }
    for text in [
        "DELETE shop",
        "POST shop/orders/_delete_by_query {\"query\":{\"term\":{\"a\":1}}}",
        "POST shop/_update_by_query {\"query\":{\"match_all\":{}}}",
        "POST _aliases {\"actions\":[{\"\\u0072emove_index\":{\"index\":\"shop\"}}]}",
        "POST _bulk\n{\"index\":{}}\n\n{\"delete\":{\"_index\":\"shop\",\"_id\":\"1\"}}\n{\"index\":{}}\n{\"a\":1}",
        "POST shop/_delete_by_query {\"query\":{\"match_all\":{}}}",
        "POST shop/_update_by_query",
        "PUT _cluster/settings {\"persistent\":{}}",
        "PUT _security/user/bob {}",
        "POST _bulk\n{\"delete\":{\"_index\":\"shop\",\"_id\":\"1\"}}",
        "POST .kibana/_doc {}",
    ] {
        let outcome = layer.call("execute_query", query("es", text));
        assert_eq!(code(&outcome), "agent.dangerous_refused", "{text}: {}", message(&outcome));
    }
    let batch = layer.call("execute_batch", json!({"connection_id": "es", "script": "SELECT 1; SELECT 2"}));
    assert_eq!(code(&batch), "agent.unsupported", "{}", message(&batch));
    for tool in ["list_processes", "server_stats", "begin_transaction"] {
        assert!(layer.call(tool, json!({"connection_id": "es"})).is_error(), "{tool}");
    }
    let explain = layer.call("explain_query", query("es", "SELECT * FROM shop"));
    assert_eq!(code(&explain), "agent.unsupported", "{}", message(&explain));
}

/// The audit log keeps what the history keeps of a console request: no password, hash, key or token of its body.
#[test]
fn the_audit_log_hides_the_secrets_of_a_console_body_as_the_history_does() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("audit.jsonl");
    let audit = Arc::new(AuditLog::open(&path, AuditConfig::default()).unwrap());
    let provider = FakeProvider::new();
    provider.with_session("es", FakeSession::new(ConnectionKind::Elasticsearch).arc());
    let catalog = FakeCatalog::new(vec![connection("es", ConnectionKind::Elasticsearch, Some(AgentAccess::ReadWrite))]);
    let approver = ScriptedApprover::new(ApprovalDecision::Approve, true);
    let layer = ToolLayer::new(catalog, provider, "test").with_audit(Arc::clone(&audit)).with_approver(approver);
    assert!(!layer.call("open_session", json!({"connection_id": "es"})).is_error());
    let texts = [
        "PUT _security/user/bob {\"password_hash\":\"$2a$hunter2\"}",
        "PUT _plugins/_security/api/internalusers/bob {\"hash\":\"$2y$hunter2\"}",
        "PUT _security/user/bob {\"pass\\u0077ord\":\"hunter2\"}",
        "PUT _security/user/bob {\"password\":\n\"hunter2\"}",
        "PUT _security/user/bob {\"password\":\"hun\\\"ter2\"}",
        "POST _security/oauth2/token {\"refresh_token\":\"hunter2\"}",
    ];
    for text in texts {
        let outcome = layer.call("execute_query", json!({"connection_id": "es", "statement": text, "dangerous": true}));
        assert!(!outcome.is_error(), "{text}: {outcome:?}");
    }
    audit.flush();
    let entries = read_entries(&path, 100).unwrap().entries;
    let written: Vec<&str> = entries.iter().filter(|entry| entry.tool == "execute_query").filter_map(|entry| entry.statement.as_deref()).collect();
    assert!(written.len() >= texts.len(), "{written:?}");
    assert!(written.iter().all(|statement| !statement.contains("ter2")), "{written:?}");
}
