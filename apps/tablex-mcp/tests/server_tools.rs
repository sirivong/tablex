//! `list_processes` and `kill_process` through the MCP server with the real approver: the list is a
//! read, a kill is put to the user every time (a client that cannot be asked, or a no, runs
//! nothing), and a production connection never gets one. Fake PostgreSQL sessions record every
//! statement that reaches them.

mod support;

use std::collections::HashMap;
use std::sync::Arc;

use engine_agent::ports::RunRequest;
use engine_agent::result::{QueryResult, ResultColumn};
use engine_agent::testing::{connection, Behavior, FakeCatalog, FakeSession};
use engine_agent::{AgentAccess, ConnectionKind, Session, ToolLayer};
use serde_json::json;
use support::*;
use tablex_mcp::approver::ElicitingApprover;

fn table(rows: Vec<Vec<&str>>) -> QueryResult {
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

struct Rig {
    harness: Harness<Asker>,
    session: Arc<FakeSession>,
}

async fn make_rig(production: bool, asker: Asker) -> Rig {
    let session = FakeSession::new(ConnectionKind::PostgreSql).arc();
    session.set_behavior(Behavior::Script(Box::new(|request: &RunRequest<'_>, _| {
        if request.text == "SELECT pg_backend_pid()::text" {
            return Ok(table(vec![vec!["7"]]));
        }
        if request.read_only {
            return Ok(table(vec![
                vec!["7", "me", "app", "10.0.0.1", "active", "0.5", "", "SELECT 1", "1"],
                vec!["42", "batch", "app", "10.0.0.2", "active", "93.25", "Lock:relation", "UPDATE t SET a = 1", "0"],
            ]));
        }
        Ok(table(vec![vec!["true"]]))
    })));
    let mut info = connection("pg", ConnectionKind::PostgreSql, Some(AgentAccess::ReadWrite));
    info.connection_type.production = production;
    let catalog = FakeCatalog::new(vec![info]);
    let sessions: HashMap<String, Arc<dyn Session>> = HashMap::from([("pg".to_owned(), Arc::clone(&session) as Arc<dyn Session>)]);
    let fixture = Fixture::with_layer_in(|audit, settings| {
        ToolLayer::new(catalog, Arc::new(MapProvider(sessions)), "mcp")
            .with_approver(Arc::new(ElicitingApprover::new(Some(settings))))
            .with_server_tools()
            .with_audit(audit)
    });
    fixture.set_mcp_writes(true);
    let harness = Harness::start_with(fixture, asker).await;
    let opened = harness.call("open_session", json!({"connection_id": "pg"})).await;
    assert_eq!(code(&opened), "ok", "{}", text(&opened));
    Rig { harness, session }
}

impl Rig {
    fn ran(&self) -> Vec<String> {
        self.session.runs.lock().unwrap().iter().map(|(text, _)| text.clone()).collect()
    }

    async fn finish(self) {
        let Harness { client, server, .. } = self.harness;
        client.cancel().await.unwrap();
        server.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn the_list_is_a_read_and_asks_nobody() {
    let rig = make_rig(false, Asker::answering(true, Ok(accepted(true)))).await;
    let listed = rig.harness.call("list_processes", json!({"connection_id": "pg"})).await;
    assert_eq!(code(&listed), "ok", "{}", text(&listed));
    let body = structured(&listed);
    assert_eq!(body["count"], 2);
    assert_eq!(body["processes"][1]["id"], "42");
    assert_eq!(body["processes"][0]["own"], true);
    assert!(rig.harness.client.service().seen.asked().is_empty());
    rig.finish().await;
}

#[tokio::test]
async fn a_kill_is_asked_every_time_and_runs_only_on_a_yes() {
    let rig = make_rig(false, Asker::answering(true, Ok(accepted(true)))).await;
    let killed = rig
        .harness
        .call("kill_process", json!({"connection_id": "pg", "id": "42", "mode": "terminate"}))
        .await;
    assert_eq!(code(&killed), "ok", "{}", text(&killed));
    assert_eq!(structured(&killed)["done"], true);
    let asked = rig.harness.client.service().seen.asked();
    assert_eq!(asked.len(), 1, "one question");
    assert!(asked[0].0.contains("pg_terminate_backend(pid)"), "{}", asked[0].0);
    assert!(rig.ran().iter().any(|statement| statement.contains("pg_terminate_backend(pid)")));
    rig.finish().await;

    // A no runs nothing (not even the check of the own session's id leads to a kill).
    let declined = make_rig(false, Asker::answering(true, Ok(accepted(false)))).await;
    let outcome = declined
        .harness
        .call("kill_process", json!({"connection_id": "pg", "id": "42", "mode": "terminate"}))
        .await;
    assert_eq!(code(&outcome), "agent.write_refused", "{}", text(&outcome));
    assert!(!declined.ran().iter().any(|statement| statement.contains("pg_terminate_backend")), "{:?}", declined.ran());
    declined.finish().await;

    // A client that cannot be asked, and the app not running: not asked, not run.
    let mute = make_rig(false, Asker::answering(false, Ok(accepted(true)))).await;
    let outcome = mute
        .harness
        .call("kill_process", json!({"connection_id": "pg", "id": "42", "mode": "terminate"}))
        .await;
    assert!(outcome.is_error.unwrap_or(false), "{}", text(&outcome));
    assert!(!mute.ran().iter().any(|statement| statement.contains("pg_terminate_backend")), "{:?}", mute.ran());
    mute.finish().await;
}

#[tokio::test]
async fn a_production_connection_never_gets_a_kill() {
    let rig = make_rig(true, Asker::answering(true, Ok(accepted(true)))).await;
    let outcome = rig
        .harness
        .call("kill_process", json!({"connection_id": "pg", "id": "42"}))
        .await;
    assert_eq!(code(&outcome), "agent.access_denied", "{}", text(&outcome));
    assert!(rig.harness.client.service().seen.asked().is_empty());
    assert!(rig.ran().is_empty());
    // The list is only a read.
    let listed = rig.harness.call("list_processes", json!({"connection_id": "pg"})).await;
    assert_eq!(code(&listed), "ok", "{}", text(&listed));
    rig.finish().await;
}
