//! `nats_read` and `nats_write` against a fake server: the access they need, what each asks of the driver, the question put to the user,
//! the dangerous changes, and what is (not) sent.

mod common;

use common::recorder::Recorder;
use engine_agent::testing::{connection, FakeCatalog, FakeProvider, FakeSession};
use engine_agent::{read_entries, AgentAccess, ApprovalDecision, AuditConfig, AuditLog, ConnectionKind, ConnectionTypeInfo, Language, ToolLayer, ToolOutcome};
use serde_json::{json, Value};
use std::sync::Arc;

const NATS: &str = "nats1";

struct Rig {
    layer: ToolLayer,
    nats: Arc<FakeSession>,
    approver: Arc<Recorder>,
}

fn rig(access: Option<AgentAccess>, approver: Recorder) -> Rig {
    rig_typed(access, approver, ConnectionTypeInfo::default())
}

fn rig_typed(access: Option<AgentAccess>, approver: Recorder, connection_type: ConnectionTypeInfo) -> Rig {
    let nats = FakeSession::new(ConnectionKind::Nats).arc();
    let provider = FakeProvider::new();
    provider.with_session(NATS, Arc::clone(&nats));
    provider.with_session("sql1", FakeSession::new(ConnectionKind::PostgreSql).arc());
    let mut info = connection(NATS, ConnectionKind::Nats, access);
    info.connection_type = connection_type;
    let catalog = FakeCatalog::new(vec![info, connection("sql1", ConnectionKind::PostgreSql, access)]);
    let approver = approver.arc();
    let layer = ToolLayer::new(catalog, provider, "test").with_approver(approver.clone());
    Rig { layer, nats, approver }
}

impl Rig {
    fn open(&self) {
        let opened = self.layer.call("open_session", json!({"connection_id": NATS}));
        assert!(!opened.is_error(), "{opened:?}");
    }

    fn call(&self, tool: &str, args: Value) -> ToolOutcome {
        self.layer.call(tool, args)
    }

    fn reads(&self) -> Vec<(String, Option<String>, Value)> {
        self.nats.nats_reads.lock().unwrap().clone()
    }

    fn changes(&self) -> Vec<(String, Option<String>, Value)> {
        self.nats.nats_changes.lock().unwrap().clone()
    }
}

fn code(outcome: &ToolOutcome) -> &str {
    outcome.code().unwrap_or("ok")
}

fn read(extra: Value) -> Value {
    let mut request = json!({"connection_id": NATS});
    request.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    request
}

#[test]
fn the_tools_need_read_and_read_write_access_and_refuse_a_connection_of_another_kind() {
    for (access, reads, writes) in [
        (None, false, false),
        (Some(AgentAccess::Off), false, false),
        (Some(AgentAccess::SchemaOnly), false, false),
        (Some(AgentAccess::Read), true, false),
        (Some(AgentAccess::ReadWrite), true, true),
    ] {
        let rig = rig(access, Recorder::new(ApprovalDecision::Approve));
        if access.is_some_and(|access| access >= AgentAccess::SchemaOnly) {
            rig.open();
        }
        let read_outcome = rig.call("nats_read", read(json!({"kind": "info"})));
        assert_eq!(!read_outcome.is_error(), reads, "read with {access:?}: {read_outcome:?}");
        let write_outcome = rig.call("nats_write", read(json!({"kind": "publish", "subject": "a.b", "data": "x"})));
        assert_eq!(!write_outcome.is_error(), writes, "write with {access:?}: {write_outcome:?}");
        if !writes {
            assert!(rig.changes().is_empty() && rig.approver.asked().is_empty(), "nobody is asked about a denied change");
        }
    }
    let rig = rig(Some(AgentAccess::ReadWrite), Recorder::new(ApprovalDecision::Approve));
    assert!(!rig.call("open_session", json!({"connection_id": "sql1"})).is_error());
    let outcome = rig.call("nats_read", json!({"connection_id": "sql1", "kind": "info"}));
    assert_eq!(code(&outcome), "agent.unsupported");
    assert!(outcome.to_text().contains("NATS"), "{}", outcome.to_text());
    // A NATS connection has no SQL.
    rig.open();
    assert!(rig.call("execute_query", json!({"connection_id": NATS, "sql": "SELECT 1"})).is_error());
}

#[test]
fn every_read_kind_asks_the_driver_for_what_it_names_and_the_rows_come_back() {
    let rig = rig(Some(AgentAccess::Read), Recorder::new(ApprovalDecision::Approve));
    rig.open();
    for (request, kind, object, payload) in [
        (json!({"kind": "info"}), "nats.info", None, json!({})),
        (json!({"kind": "streams"}), "nats.streams", None, json!({"scope": "streams"})),
        (json!({"kind": "buckets"}), "nats.streams", None, json!({"scope": "kv"})),
        (json!({"kind": "stores"}), "nats.streams", None, json!({"scope": "objects"})),
        (json!({"kind": "stream_info", "name": "orders"}), "nats.stream_info", Some("orders"), json!({})),
        (json!({"kind": "consumers", "name": "orders"}), "nats.consumers", Some("orders"), json!({})),
        (json!({"kind": "messages", "name": "orders"}), "nats.messages", Some("orders"), json!({"start": "last"})),
        (
            json!({"kind": "messages", "name": "orders", "subject": "orders.*", "start": "seq", "seq": 12}),
            "nats.messages",
            Some("orders"),
            json!({"start": "seq", "seq": 12, "subject": "orders.*"}),
        ),
        (json!({"kind": "keys", "name": "cfg", "subject": "app.*", "include_deleted": true}), "nats.kv_keys", Some("cfg"), json!({"filter": "app.*", "include_deleted": true})),
        (json!({"kind": "key", "name": "cfg", "key": "app.name"}), "nats.kv_keys", Some("cfg"), json!({"filter": "app.name", "include_deleted": true})),
        (json!({"kind": "key_history", "name": "cfg", "key": "app.name"}), "nats.kv_history", Some("cfg"), json!({"key": "app.name"})),
        (json!({"kind": "objects", "name": "files"}), "nats.objects", Some("files"), json!({})),
    ] {
        let outcome = rig.call("nats_read", read(request.clone()));
        let ToolOutcome::Success(value) = outcome else { panic!("{request}: {outcome:?}") };
        assert_eq!(value["row_count"], 1, "{request}");
        let last = rig.reads().pop().unwrap();
        assert_eq!((last.0.as_str(), last.1.as_deref(), last.2), (kind, object, payload), "{request}");
    }
    assert!(rig.approver.asked().is_empty(), "a read asks nobody");
    // What cannot be read is refused before anything is sent.
    let sent = rig.reads().len();
    for bad in [
        json!({"kind": "stream_info"}),
        json!({"kind": "stream_info", "name": "a.b"}),
        json!({"kind": "messages", "name": "orders", "start": "seq"}),
        json!({"kind": "key", "name": "cfg", "key": "app.*"}),
        json!({"kind": "nope"}),
        json!({"kind": "info", "limit": 0}),
    ] {
        assert_eq!(code(&rig.call("nats_read", read(bad.clone()))), "agent.invalid_arguments", "{bad}");
    }
    assert_eq!(rig.reads().len(), sent);
}

#[test]
fn a_plain_change_is_put_to_the_user_as_the_exact_change_and_sent_once_approved() {
    let rig = rig(Some(AgentAccess::ReadWrite), Recorder::new(ApprovalDecision::Approve));
    rig.open();
    let outcome = rig.call("nats_write", read(json!({"kind": "kv_put", "name": "cfg", "key": "app.theme", "data": "dark"})));
    let ToolOutcome::Success(value) = outcome else { panic!("{outcome:?}") };
    assert_eq!(value["affected"], 1);
    assert_eq!(rig.changes(), [("kv_put".to_owned(), Some("cfg".to_owned()), json!({"key": "app.theme", "data": "dark"}))]);
    let asked = rig.approver.asked();
    assert_eq!(asked.len(), 1);
    assert_eq!((asked[0].language, asked[0].collection.as_deref(), asked[0].dangerous.clone()), (Language::Other, Some("cfg"), None));
    assert!(asked[0].statement.contains("kv_put") && asked[0].statement.contains("app.theme"), "{}", asked[0].statement);
    // A publish: a message goes to one subject.
    let published = rig.call("nats_write", read(json!({"kind": "publish", "subject": "orders.new", "data": "{}", "headers": {"A": "1"}, "jetstream": true})));
    assert!(!published.is_error(), "{published:?}");
    assert_eq!(rig.changes()[1].2, json!({"subject": "orders.new", "data": "{}", "headers": {"A": "1"}, "jetstream": true}));
    let before = rig.changes().len();
    assert_eq!(code(&rig.call("nats_write", read(json!({"kind": "publish", "subject": "orders.*", "data": "x"})))), "agent.invalid_arguments");
    assert_eq!(rig.changes().len(), before, "a wildcard is refused before anyone is asked");
}

#[test]
fn a_change_that_deletes_needs_dangerous_and_a_front_end_that_runs_it_and_a_decline_sends_nothing() {
    let delete = read(json!({"kind": "stream_delete_message", "name": "orders", "seq": 7}));
    // Without `dangerous` it is refused, and nobody is asked.
    let rig = rig(Some(AgentAccess::ReadWrite), Recorder::new(ApprovalDecision::Approve));
    rig.open();
    let outcome = rig.call("nats_write", delete.clone());
    assert_eq!(code(&outcome), "agent.invalid_arguments");
    assert!(outcome.to_text().contains("dangerous"), "{}", outcome.to_text());
    assert!(rig.changes().is_empty() && rig.approver.asked().is_empty());
    // With it, a front end that does not run dangerous changes refuses; one that does asks.
    let mut with = delete.clone();
    with["dangerous"] = json!(true);
    let outcome = rig.call("nats_write", with.clone());
    assert!(outcome.is_error(), "{outcome:?}");
    assert!(rig.changes().is_empty());
    let mut recorder = Recorder::new(ApprovalDecision::Approve);
    recorder.allow_dangerous = true;
    let rig_ok = self::rig(Some(AgentAccess::ReadWrite), recorder);
    rig_ok.open();
    assert!(!rig_ok.call("nats_write", with.clone()).is_error());
    assert_eq!(rig_ok.changes()[0].0, "stream_delete_message");
    let asked = rig_ok.approver.asked();
    assert!(asked[0].dangerous.as_deref().is_some_and(|reason| reason.contains("orders")), "{asked:?}");
    // A decline is final: nothing is sent.
    let mut declining = Recorder::new(ApprovalDecision::Deny { reason: None });
    declining.allow_dangerous = true;
    let rig_no = self::rig(Some(AgentAccess::ReadWrite), declining);
    rig_no.open();
    assert!(rig_no.call("nats_write", with).is_error());
    assert!(rig_no.changes().is_empty());
    // Every deleting kind is dangerous.
    for kind in ["kv_delete", "kv_purge", "stream_purge", "stream_delete", "stream_update", "consumer_delete", "kv_delete_bucket", "object_delete", "object_delete_store"] {
        let request = read(json!({"kind": kind, "name": "n", "key": "k", "item": "i", "config": {}}));
        assert_eq!(code(&rig.call("nats_write", request)), "agent.invalid_arguments", "{kind}");
    }
}

#[test]
fn a_production_connection_is_refused_by_a_front_end_that_says_so() {
    let production = ConnectionTypeInfo { name: "Production".into(), production: true, ..ConnectionTypeInfo::default() };
    let mut recorder = Recorder::new(ApprovalDecision::Approve);
    recorder.refuse_production = true;
    let rig = rig_typed(Some(AgentAccess::ReadWrite), recorder, production);
    rig.open();
    let outcome = rig.call("nats_write", read(json!({"kind": "publish", "subject": "a.b", "data": "x"})));
    assert!(outcome.is_error(), "{outcome:?}");
    assert!(rig.changes().is_empty());
    assert!(rig.approver.asked()[0].production);
}

#[test]
fn the_audit_line_of_a_change_names_what_was_changed() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("audit.jsonl");
    let audit = Arc::new(AuditLog::open(&path, AuditConfig::default()).unwrap());
    let nats = FakeSession::new(ConnectionKind::Nats).arc();
    let provider = FakeProvider::new();
    provider.with_session(NATS, Arc::clone(&nats));
    let mut recorder = Recorder::new(ApprovalDecision::Approve);
    recorder.allow_dangerous = true;
    let catalog = FakeCatalog::new(vec![connection(NATS, ConnectionKind::Nats, Some(AgentAccess::ReadWrite))]);
    let layer = ToolLayer::new(catalog, provider, "test").with_audit(Arc::clone(&audit)).with_approver(recorder.arc());
    assert!(!layer.call("open_session", json!({"connection_id": NATS})).is_error());
    for change in [
        json!({"kind": "stream_delete", "name": "orders", "dangerous": true}),
        json!({"kind": "kv_delete_bucket", "name": "settings", "dangerous": true}),
    ] {
        assert!(!layer.call("nats_write", read(change)).is_error());
    }
    audit.flush();
    let entries = read_entries(&path, 100).unwrap().entries;
    for (kind, name) in [("stream_delete", "orders"), ("kv_delete_bucket", "settings")] {
        let wanted = format!("{kind} {name} ");
        assert!(entries.iter().any(|entry| entry.statement.as_deref().is_some_and(|statement| statement.starts_with(&wanted))), "{wanted}: {entries:?}");
    }
}
