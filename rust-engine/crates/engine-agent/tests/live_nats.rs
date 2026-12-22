//! An agent's reads and changes on NATS, through the tool layer and the real driver. Ignored by default and gated on the environment: a
//! server of your own with JetStream on that may create streams and buckets (never a real one). The stream and the bucket are named
//! `txagt<n>` and are deleted again, pass or fail.
//!
//! ```text
//! docker run -d --name tablex-live-nats-js -p 127.0.0.1:63000:4222 nats:2 -js
//! TABLEX_TEST_NATS_URI=nats://127.0.0.1:63000 \
//!   cargo nextest run -p engine-agent --test live_nats --run-ignored only --test-threads 1
//! ```

mod common;

use common::{load_driver, DriverProvider};
use engine_agent::testing::{connection, FakeCatalog, ScriptedApprover};
use engine_agent::{AgentAccess, ApprovalDecision, ConnectionKind, ToolLayer, ToolOutcome};
use serde_json::{json, Value};

const ID: &str = "live";

fn success(outcome: ToolOutcome, what: &str) -> Value {
    match outcome {
        ToolOutcome::Success(value) => value,
        ToolOutcome::Failure(error) => panic!("{what}: {} {}", error.code, error.message),
    }
}

fn cells(result: &Value, column: &str) -> Vec<String> {
    let at = result["columns"].as_array().unwrap().iter().position(|c| c["name"] == column).unwrap_or_else(|| panic!("no column {column} in {result}"));
    result["rows"].as_array().unwrap().iter().map(|row| row[at].as_str().unwrap().to_owned()).collect()
}

#[test]
#[ignore = "needs a NATS server with JetStream of your own (see the top of the file)"]
fn an_agent_reads_and_changes_streams_and_buckets_through_the_real_driver() {
    let uri = std::env::var("TABLEX_TEST_NATS_URI").expect("set TABLEX_TEST_NATS_URI (see the top of this file)");
    let provider = DriverProvider::new(load_driver("dbengine-nats", ""), &[(ID, &uri)]);
    let catalog = FakeCatalog::new(vec![connection(ID, ConnectionKind::Nats, Some(AgentAccess::ReadWrite))]);
    let approver = ScriptedApprover::new(ApprovalDecision::Approve, true);
    let layer = ToolLayer::new(catalog, provider, "live-test").with_approver(approver.clone());
    assert!(!layer.call("open_session", json!({"connection_id": ID})).is_error());
    let unique = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let (stream, bucket) = (format!("txagt{unique}"), format!("txagtkv{unique}"));
    let write = |args: Value| {
        let mut request = json!({"connection_id": ID});
        request.as_object_mut().unwrap().extend(args.as_object().unwrap().clone());
        layer.call("nats_write", request)
    };
    let read = |args: Value| {
        let mut request = json!({"connection_id": ID});
        request.as_object_mut().unwrap().extend(args.as_object().unwrap().clone());
        layer.call("nats_read", request)
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let info = success(read(json!({"kind": "info"})), "info");
        assert!(cells(&info, "name").contains(&"version".to_owned()));
        success(write(json!({"kind": "stream_create", "name": stream, "config": {"subjects": [format!("{stream}.>")], "storage": "memory"}})), "stream_create");
        for n in 1..=3 {
            success(write(json!({"kind": "publish", "subject": format!("{stream}.a"), "data": format!("m{n}"), "jetstream": true})), "publish");
        }
        let messages = success(read(json!({"kind": "messages", "name": stream})), "messages");
        assert_eq!(cells(&messages, "data"), ["m1", "m2", "m3"]);
        assert!(cells(&success(read(json!({"kind": "streams"})), "streams"), "name").contains(&stream));
        // The server's own subjects are not for a publish: the stream cannot be deleted through the JetStream API.
        let api = write(json!({"kind": "publish", "subject": format!("$JS.API.STREAM.DELETE.{stream}"), "data": "", "dangerous": true}));
        assert_eq!(api.code(), Some("agent.invalid_arguments"), "{api:?}");
        assert!(!read(json!({"kind": "stream_info", "name": stream})).is_error(), "the stream is still there");
        // Deleting a message needs `dangerous`; with it, it is put to the user and runs.
        let refused = write(json!({"kind": "stream_delete_message", "name": stream, "seq": 2}));
        assert_eq!(refused.code(), Some("agent.invalid_arguments"));
        let deleted = success(write(json!({"kind": "stream_delete_message", "name": stream, "seq": 2, "dangerous": true})), "delete");
        assert_eq!(deleted["affected"], 1);
        let left = success(read(json!({"kind": "messages", "name": stream, "start": "first"})), "messages");
        assert_eq!(cells(&left, "data"), ["m1", "m3"]);
        // A Key-Value bucket.
        success(write(json!({"kind": "kv_create_bucket", "name": bucket, "config": {"history": 3, "storage": "memory"}})), "kv_create_bucket");
        success(write(json!({"kind": "kv_put", "name": bucket, "key": "app.theme", "data": "dark"})), "kv_put");
        success(write(json!({"kind": "kv_put", "name": bucket, "key": "app.theme", "data": "light"})), "kv_put");
        let key = success(read(json!({"kind": "key", "name": bucket, "key": "app.theme"})), "key");
        assert_eq!(cells(&key, "value"), ["light"]);
        let history = success(read(json!({"kind": "key_history", "name": bucket, "key": "app.theme"})), "history");
        assert_eq!(cells(&history, "value"), ["dark", "light"]);
        assert!(!approver.asked.lock().unwrap().is_empty());
    }));
    // Clean-up, whatever happened.
    let _ = write(json!({"kind": "stream_delete", "name": stream, "dangerous": true}));
    let _ = write(json!({"kind": "kv_delete_bucket", "name": bucket, "dangerous": true}));
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}
