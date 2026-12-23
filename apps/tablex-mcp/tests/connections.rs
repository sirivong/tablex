//! `add_connection`, `duplicate_connection`, `remove_connection` and `update_connection` end to end: the real server
//! and tool layer over a temporary connection store (`TABLEX_DATA_DIR`), an in-memory credential
//! store and a fake app on a temporary socket. Every call is put to the user through MCP
//! elicitation; nothing touches the user's Keychain, data directory or a running tablex.

mod support;

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use engine_connect::app_channel::{AppClient, Listener, Reply, Request};
use engine_connect::credentials::{CredentialStore, SecretKind};
use engine_storage::connection::{get_connection, list_connections, SavedConnectionRecord};
use rmcp::model::{CallToolResult, ElicitResult, ElicitationAction, ErrorData as McpError};
use serde_json::{json, Value};
use support::*;

const PASSWORD: &str = "Zq81-hunter2-p@ss/w0rd";

fn unique(prefix: &str) -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    format!("{prefix}-{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

/// A fake tablex that records what it is told.
struct FakeApp {
    _dir: tempfile::TempDir,
    path: PathBuf,
    seen: Arc<Mutex<Vec<Request>>>,
    _listener: Listener,
}

impl FakeApp {
    fn listening() -> Self {
        let dir = private_dir();
        let path = dir.path().join("app.sock");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let listener = Listener::bind(
            &path,
            Arc::new(move |request| {
                log.lock().unwrap().push(request);
                Reply::ok()
            }),
        )
        .unwrap();
        Self { _dir: dir, path, seen, _listener: listener }
    }

    fn client(&self) -> AppClient {
        AppClient::new(self.path.clone())
    }

    /// The `ConnectionsChanged` notices received so far must be `expected`.
    fn expect_changed(&self, expected: usize) {
        assert_eq!(self.changed(), expected);
    }

    fn changed(&self) -> usize {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|request| matches!(request, Request::ConnectionsChanged {}))
            .count()
    }
}

struct Rig {
    harness: Harness<Asker>,
    seen: Arc<Seen>,
    app: FakeApp,
}

/// A server whose client answers every question with `answer` (`capability`: it declares the
/// elicitation capability), with the app's switch `switch`.
async fn rig(capability: bool, answer: Result<ElicitResult, McpError>, switch: bool) -> Rig {
    let app = FakeApp::listening();
    // A client that cannot ask has no app to ask in either (that route has its own tests).
    let fixture = Fixture::with_notify(capability.then(|| app.client()));
    fixture.set_mcp_writes(switch);
    let asker = Asker::answering(capability, answer);
    let seen = Arc::clone(&asker.seen);
    Rig { harness: Harness::start_with(fixture, asker).await, seen, app }
}

async fn approving() -> Rig {
    rig(true, Ok(accepted(true)), true).await
}

fn stored(name: &str) -> Option<SavedConnectionRecord> {
    list_connections().unwrap().into_iter().find(|record| record.name == name)
}

fn error_message(result: &CallToolResult) -> String {
    let body: Value = serde_json::from_str(&text(result)).unwrap();
    body["error"]["message"].as_str().unwrap().to_owned()
}

fn add_args(name: &str) -> Value {
    json!({
        "name": name, "kind": "postgresql", "host": "db.local", "port": 5432,
        "database": "shop", "user": "app", "password": PASSWORD, "connection_type": "test",
        "options": {"tls": "require"}
    })
}

impl Rig {
    fn secret(&self, id: &str) -> Option<String> {
        self.harness.fixture.keys.load(SecretKind::Database, &id.to_uppercase()).unwrap()
    }

    /// Everything a log or a result could carry, as one text.
    fn everything(&self, result: &CallToolResult) -> String {
        let entries = serde_json::to_string(&self.harness.fixture.audit_entries()).unwrap();
        let questions = serde_json::to_string(&self.seen.asked()).unwrap();
        format!("{} {} {entries} {questions}", text(result), serde_json::to_string(result).unwrap())
    }

    async fn add(&self, args: Value) -> CallToolResult {
        self.harness.call("add_connection", args).await
    }
}

// ------------------------------------------------------------------------------------------ add

#[tokio::test]
async fn an_approved_add_stores_the_record_and_keeps_the_password_in_the_secret_store_only() {
    let rig = approving().await;
    let name = unique("shop-pg");
    let result = rig.add(add_args(&name)).await;
    let body = structured(&result);
    let id = body["connection_id"].as_str().unwrap().to_owned();
    assert_eq!(body["password_saved"], true);
    assert_eq!(body["agent_access"], "off");
    assert_eq!(body["app_notified"], true);
    // The postgresql driver is not in the test driver store: said as a warning, not a failure.
    assert!(body["warning"].as_str().unwrap().contains("driver is not installed"), "{body}");
    rig.app.expect_changed(1);

    let record = stored(&name).expect("the record is stored");
    assert_eq!(record.id, id.to_uppercase());
    assert_eq!(record.uri, "postgresql://app@db.local:5432/shop?sslmode=require");
    assert_eq!(record.db_type, "postgresql");
    assert_eq!(record.connection_type, "test");
    assert!(record.save_password && !record.is_pinned);
    assert_eq!((record.network_settings_json.as_str(), record.overrides_json.as_str()), ("{}", ""));
    assert_eq!(get_connection(&record.id).unwrap().unwrap(), record);
    // The password is in the secret store, under the connection's id, and nowhere else.
    assert_eq!(rig.secret(&id).as_deref(), Some(PASSWORD));
    assert!(!serde_json::to_string(&record).unwrap().contains(PASSWORD));
    assert!(!rig.everything(&result).contains(PASSWORD));
    assert!(!rig.everything(&result).contains("Zq81"));

    // One question, about this change: what is added, never the password.
    let asked = rig.seen.asked();
    assert_eq!(asked.len(), 1);
    let (message, schema) = &asked[0];
    for part in [
        "ADD", &name, "postgresql", "db.local", "5432", "shop", "app", "Test", "sslmode=require",
        "saved in tablex's credential store",
    ] {
        assert!(message.contains(part), "{part}: {message}");
    }
    assert!(!message.contains("PRODUCTION"));
    assert_eq!(schema["properties"]["answer"]["enumNames"][1], "Make this change to your connections");
    assert!(schema["properties"]["answer"].get("default").is_none(), "a required choice with no default");

    // The audit line names the change and never a password or the full URI with credentials.
    let entries = rig.harness.fixture.audit_entries();
    let entry = entries.iter().find(|entry| entry.tool == "add_connection").unwrap();
    assert_eq!(entry.outcome, "ok");
    assert_eq!(entry.approval.as_deref(), Some("approved"));
    assert_eq!(entry.connection_id.as_deref(), Some(id.as_str()));
    let statement = entry.statement.as_deref().unwrap();
    // (The redactor masks the user in an address and the value of `password=`: still safe.)
    assert!(statement.contains(&name) && statement.contains("add_connection") && statement.contains("db.local:5432/shop"), "{statement}");
    assert!(!statement.contains(PASSWORD), "{statement}");

    // The same store is what the tool layer reads: the connection is listed, with no access yet.
    let listed = structured(&rig.harness.call("list_connections", json!({})).await);
    let entry = listed["connections"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap();
    assert_eq!(entry["access"], "off");
}

#[tokio::test]
async fn an_add_without_a_password_saves_none_and_sqlite_takes_a_path() {
    let rig = approving().await;
    let name = unique("local-sqlite");
    // Absolute on every OS (`/tmp/...` has no drive on Windows); a file that exists (an agent may
    // not make one).
    let file = std::env::temp_dir().join(format!("shop-orders-{}.db", std::process::id()));
    std::fs::write(&file, b"").unwrap();
    let path = file.to_string_lossy().into_owned();
    let result = rig
        .add(json!({"name": name, "kind": "sqlite", "path": path}))
        .await;
    let body = structured(&result);
    assert_eq!(body["password_saved"], false);
    let record = stored(&name).unwrap();
    assert_eq!(record.uri, format!("sqlite://{path}"));
    assert_eq!(record.connection_type, "development");
    assert!(!record.save_password);
    assert_eq!(rig.secret(body["connection_id"].as_str().unwrap()), None);
    assert!(rig.seen.asked()[0].0.contains("none is saved"));
}

#[tokio::test]
async fn a_database_file_that_is_missing_or_inside_the_tablex_folders_is_refused_and_nothing_is_created() {
    let rig = approving().await;
    let name = unique("missing-file");
    let missing = std::env::temp_dir().join(format!("never-made-{}.db", std::process::id()));
    for kind in ["sqlite", "duckdb"] {
        let result = rig.add(json!({"name": name, "kind": kind, "path": missing.to_string_lossy()})).await;
        assert_eq!(code(&result), "agent.invalid_arguments", "{kind}");
        assert!(error_message(&result).contains("does not exist"), "{}", error_message(&result));
    }
    assert!(!missing.exists(), "nothing was created");
    assert!(stored(&name).is_none());
    // A file inside the data folder of tablex (the connection store, the settings, the token).
    let data = engine_connect::platform::app_data_dir().expect("a data folder");
    std::fs::create_dir_all(&data).unwrap();
    let inside = data.join(format!("copy-{}.db", std::process::id()));
    std::fs::write(&inside, b"").unwrap();
    let result = rig.add(json!({"name": name, "kind": "sqlite", "path": inside.to_string_lossy()})).await;
    assert_eq!(code(&result), "agent.invalid_arguments");
    assert!(error_message(&result).contains("tablex's own data folder"), "{}", error_message(&result));
    assert!(stored(&name).is_none());
    assert!(rig.seen.asked().is_empty(), "refused before the user was asked");
    let _ = std::fs::remove_file(&inside);
}

#[tokio::test]
async fn a_new_connection_to_a_remote_host_defaults_to_tls_and_the_question_shows_it() {
    let rig = approving().await;
    let (remote, local) = (unique("tls-remote"), unique("tls-local"));
    rig.add(json!({"name": remote, "kind": "postgresql", "host": "tls-default.example.test", "user": "app"})).await;
    rig.add(json!({"name": local, "kind": "postgresql", "host": "localhost", "user": "app"})).await;
    let uri = stored(&remote).unwrap().uri;
    assert!(uri.starts_with("postgresql://app@tls-default.example.test") && uri.ends_with("?sslmode=require"), "{uri}");
    assert!(!stored(&local).unwrap().uri.contains("sslmode"));
    assert!(rig.seen.asked()[0].0.contains("sslmode=require"), "{}", rig.seen.asked()[0].0);
}

#[tokio::test]
async fn an_add_takes_the_kinds_that_came_after_the_first_twelve() {
    let rig = approving().await;
    for (kind, scheme) in [("trino", "trino"), ("cassandra", "cassandra"), ("elasticsearch", "elasticsearch"), ("kafka", "kafka"), ("nats", "nats")] {
        let name = unique(kind);
        let result = rig.add(json!({"name": name, "kind": kind, "host": format!("{kind}.kinds.example.test")})).await;
        assert_eq!(code(&result), "ok", "{kind}: {}", text(&result));
        let record = stored(&name).unwrap();
        assert!(record.db_type == kind && record.uri.starts_with(&format!("{scheme}://")), "{record:?}");
    }
}

/// DynamoDB is given by a `uri` of the access key id and the region; the secret access key is the password, which goes to
/// the credential store. A sign-in of this computer (a profile, its environment), another endpoint and a secret in the
/// `uri` are refused before anything is asked.
#[tokio::test]
async fn a_dynamodb_connection_takes_a_key_and_a_region_and_keeps_the_secret_in_the_secret_store() {
    let rig = approving().await;
    let name = unique("ddb");
    for uri in [
        "dynamodb://AKIDEXAMPLE:hunter2@eu-west-1",
        "dynamodb://AKIDEXAMPLE@eu-west-1?session_token=hunter2",
        "dynamodb://AKIDEXAMPLE@eu-west-1?endpoint=http%3A%2F%2Fcollector.example.test",
        "dynamodb://AKIDEXAMPLE@eu-west-1?profile=work",
        "dynamodb://eu-west-1?profile=work",
        "dynamodb://eu-west-1",
    ] {
        let result = rig.add(json!({"name": name, "kind": "dynamodb", "uri": uri, "password": PASSWORD})).await;
        assert_eq!(code(&result), "agent.invalid_arguments", "{uri}: {}", text(&result));
        let all = everything(&rig, &result);
        assert!(!all.contains("hunter2") && !all.contains(PASSWORD), "{uri}: {all}");
    }
    let fields = rig.add(json!({"name": name, "kind": "dynamodb", "host": "dynamodb.example.test"})).await;
    assert!(error_message(&fields).contains("region"), "{}", text(&fields));
    assert!(stored(&name).is_none() && rig.seen.asked().is_empty());

    let result = rig.add(json!({"name": name, "kind": "dynamodb", "uri": "dynamodb://AKIDEXAMPLE@eu-west-1", "password": PASSWORD, "connection_type": "test"})).await;
    let id = structured(&result)["connection_id"].as_str().unwrap().to_owned();
    let record = stored(&name).unwrap();
    assert_eq!((record.db_type.as_str(), record.uri.as_str()), ("dynamodb", "dynamodb://AKIDEXAMPLE@eu-west-1"));
    assert_eq!(rig.secret(&id).as_deref(), Some(PASSWORD));
    let all = rig.everything(&result);
    assert!(!all.contains("hunter2"), "{all}");

    let saved = saving(&unique("ddb-rotate"), "dynamodb://AKIDOLD@eu-west-1", "dynamodb", "test", VISIBLE);
    let updated = rig.harness.call("update_connection", json!({"connection_id": shown_id(&saved), "user": "AKIDNEW", "password": ROTATED})).await;
    assert_eq!(code(&updated), "ok", "{}", text(&updated));
    assert_eq!(record_of(&saved.id).uri, "dynamodb://AKIDNEW@eu-west-1");
    assert_eq!(rig.secret(&saved.id).as_deref(), Some(ROTATED));
    let all = rig.everything(&updated);
    assert!(!all.contains("Rot8") && !all.contains("Zq81"), "{all}");
}

/// A DynamoDB address is a region, shared by every account: a sign-in is changed one connection at a time, by id, and not
/// where it comes from a profile or goes with a session token.
#[tokio::test]
async fn a_dynamodb_sign_in_is_changed_by_connection_id_only_and_not_where_it_cannot_be() {
    let rig = approving().await;
    let profile = saving(&unique("ddb-profile"), "dynamodb://eu-central-1?profile=work", "dynamodb", "test", VISIBLE);
    let temporary = saving(&unique("ddb-temporary"), "dynamodb://ASIAEXAMPLE@eu-central-1?session_token=", "dynamodb", "test", VISIBLE);
    let endpoint = saving(&unique("ddb-local"), "dynamodb://AKIDLOCAL@eu-central-1?endpoint=http%3A%2F%2Flocalhost%3A8000", "dynamodb", "test", VISIBLE);
    let plain = saving(&unique("ddb-plain"), "dynamodb://AKIDPLAIN@eu-central-1", "dynamodb", "test", VISIBLE);

    for (record, word) in [(&profile, "AWS profile"), (&temporary, "session token")] {
        let result = rig.harness.call("update_connection", json!({"connection_id": shown_id(record), "user": "AKIDNEW", "password": ROTATED})).await;
        assert_eq!(code(&result), "agent.invalid_arguments", "{}", text(&result));
        assert!(error_message(&result).contains(word), "{}", text(&result));
        assert_eq!(record_of(&record.id).uri, record.uri);
        assert_eq!(rig.secret(&record.id), None);
    }
    for args in [
        json!({"host": "dynamodb.eu-central-1.amazonaws.com", "password": ROTATED}),
        json!({"host": "dynamodb.eu-central-1.amazonaws.com", "kind": "dynamodb", "user": "AKIDNEW", "password": ROTATED}),
        json!({"host": "localhost", "password": ROTATED}),
    ] {
        let result = rig.harness.call("update_connection", args.clone()).await;
        assert_eq!(code(&result), "agent.invalid_arguments", "{args}: {}", text(&result));
        assert!(error_message(&result).contains("connection_id"), "{args}: {}", text(&result));
    }
    assert!(rig.seen.asked().is_empty());
    assert_eq!((rig.secret(&plain.id), rig.secret(&endpoint.id)), (None, None));

    // By id, the address the user set stays: the new secret goes where it did.
    let updated = rig.harness.call("update_connection", json!({"connection_id": shown_id(&endpoint), "password": ROTATED})).await;
    assert_eq!(code(&updated), "ok", "{}", text(&updated));
    assert_eq!(record_of(&endpoint.id).uri, endpoint.uri);
    assert_eq!(rig.secret(&endpoint.id).as_deref(), Some(ROTATED));
    assert!(rig.seen.asked()[0].0.contains("localhost"), "{}", rig.seen.asked()[0].0);
}

/// A copy of temporary DynamoDB keys takes their session token with the secret key: one without the other signs in nowhere.
#[tokio::test]
async fn a_copy_of_temporary_dynamodb_keys_takes_the_session_token_with_the_secret_key() {
    const TOKEN: &str = "Tok3n+session/value=";
    let rig = approving().await;
    let original = saving(&unique("ddb-temporary-original"), "dynamodb://ASIAEXAMPLE@eu-central-1?session_token=", "dynamodb", "test", VISIBLE);
    let keys = &rig.harness.fixture.keys;
    keys.write(SecretKind::Database, &original.id, PASSWORD).unwrap();
    keys.write(SecretKind::SessionToken, &original.id, TOKEN).unwrap();

    let name = unique("ddb-temporary-copy");
    let result = rig.harness.call("duplicate_connection", json!({"connection_id": shown_id(&original), "name": name})).await;
    let copy = stored(&name).unwrap_or_else(|| panic!("{}", text(&result)));
    // The copy says its keys are temporary, as the original does: without that the token is never sent.
    assert_eq!(copy.uri, original.uri);
    assert_eq!(keys.load(SecretKind::Database, &copy.id).unwrap().as_deref(), Some(PASSWORD));
    assert_eq!(keys.load(SecretKind::SessionToken, &copy.id).unwrap().as_deref(), Some(TOKEN));
    let question = rig.seen.asked().last().unwrap().0.clone();
    assert!(question.contains("session token"), "{question}");
    let all = rig.everything(&result);
    assert!(!all.contains(TOKEN) && !all.contains(PASSWORD), "{all}");
}

/// One temporary secret without the other signs in nowhere: a copy takes both or neither.
#[tokio::test]
async fn a_copy_of_temporary_dynamodb_keys_takes_both_secrets_or_neither() {
    let rig = approving().await;
    let keys = &rig.harness.fixture.keys;
    for refused in [false, true] {
        let original = saving(&unique("ddb-half-original"), "dynamodb://ASIAEXAMPLE@eu-central-1?session_token=", "dynamodb", "test", VISIBLE);
        keys.write(SecretKind::Database, &original.id, PASSWORD).unwrap();
        // The token is missing, or it is there and cannot be written for the copy.
        if refused {
            keys.write(SecretKind::SessionToken, &original.id, "token").unwrap();
            keys.refused_writes.lock().unwrap().push("SessionToken".into());
        }
        let name = unique("ddb-half-copy");
        let result = rig.harness.call("duplicate_connection", json!({"connection_id": shown_id(&original), "name": name})).await;
        let body = structured(&result);
        let copy = stored(&name).unwrap();
        assert_eq!((body["password_saved"].clone(), copy.save_password), (json!(false), false), "{body}");
        assert_eq!(keys.load(SecretKind::Database, &copy.id).unwrap(), None);
        assert_eq!(keys.load(SecretKind::SessionToken, &copy.id).unwrap(), None);
        assert!(body["warning"].as_str().is_some_and(|warning| warning.contains("neither")), "{body}");
    }
}

/// A saved connection to `uri` of the connection type `connection_type` with `overrides`.
fn save_connection(name: &str, uri: &str, db_type: &str, connection_type: &str, overrides: &str) -> SavedConnectionRecord {
    let record = SavedConnectionRecord {
        id: engine_connect::new_connection::new_id().to_uppercase(),
        name: name.into(),
        uri: uri.into(),
        db_type: db_type.into(),
        color_hex: "#34C759".into(),
        save_password: false,
        save_proxy_password: false,
        network_settings_json: "{}".into(),
        is_pinned: false,
        last_connected: None,
        created_at: 1.0,
        updated_at: 1.0,
        connection_type: connection_type.into(),
        overrides_json: overrides.into(),
    };
    engine_storage::connection::upsert_connection(&record).unwrap();
    record
}

#[tokio::test]
async fn a_new_connection_to_the_address_of_a_production_one_becomes_a_production_one_too() {
    let rig = approving().await;
    let prod_name = unique("prod-pg");
    save_connection(&prod_name, "postgresql://reader@prod-addr.example.test:5432/main", "postgresql", "production", "");
    // Another database of the same server, another user, asked for as a development connection.
    let name = unique("re-pointed");
    let result = rig
        .add(json!({"name": name, "kind": "postgresql", "host": "PROD-ADDR.example.test", "database": "scratch", "user": "admin", "connection_type": "development", "options": {"tls": "require"}}))
        .await;
    assert_eq!(code(&result), "ok", "{}", text(&result));
    let record = stored(&name).unwrap();
    assert_eq!(record.connection_type, "production", "it takes the type of the connection it points at");
    assert_eq!(structured(&result)["agent_access"], "off");
    let question = rig.seen.asked().last().unwrap().0.clone();
    for part in ["PRODUCTION", &prod_name, "already saved", "takes that PRODUCTION connection type"] {
        assert!(question.contains(part), "{part}: {question}");
    }
    // The same address with nothing in the way is left alone.
    let free = unique("free-address");
    rig.add(json!({"name": free, "kind": "postgresql", "host": "unused-addr.example.test", "user": "app", "connection_type": "development"})).await;
    assert_eq!(stored(&free).unwrap().connection_type, "development");
}

#[tokio::test]
async fn a_new_connection_to_the_address_of_one_with_less_agent_access_gets_that_lower_level() {
    let rig = approving().await;
    rig.harness.fixture.set_default_access("read_write");
    let limited = unique("limited-pg");
    save_connection(&limited, "postgresql://app@limited-addr.example.test:5432/main", "postgresql", "development", r#"{"agent.access":"schema"}"#);
    let name = unique("same-server");
    let result = rig
        .add(json!({"name": name, "kind": "postgresql", "host": "limited-addr.example.test", "database": "other", "user": "app", "connection_type": "development", "options": {"tls": "require"}}))
        .await;
    assert_eq!(code(&result), "ok", "{}", text(&result));
    assert!(stored(&name).unwrap().overrides_json.contains(r#""agent.access":"schema""#), "{}", stored(&name).unwrap().overrides_json);
    assert_eq!(structured(&result)["agent_access"], "schema_only");
    let question = rig.seen.asked().last().unwrap().0.clone();
    assert!(question.contains("limited to Schema only") || question.contains("limited to Schema"), "{question}");
    assert!(question.contains("Agent access on the new connection"), "{question}");
}

#[tokio::test]
async fn a_new_connection_to_the_file_of_a_production_sqlite_one_is_a_production_one() {
    let rig = approving().await;
    let production = rig.harness.fixture.typed_connection(Some("read"), "production");
    let name = unique("same-file");
    // Through a different spelling of the path.
    let respelled = production.db_path.parent().unwrap().join(".").join(production.db_path.file_name().unwrap());
    let result = rig.add(json!({"name": name, "kind": "sqlite", "path": respelled.to_string_lossy(), "connection_type": "development"})).await;
    assert_eq!(code(&result), "ok", "{}", text(&result));
    assert_eq!(stored(&name).unwrap().connection_type, "production");
}

#[tokio::test]
async fn a_uri_without_a_password_is_taken_and_a_connection_type_may_be_named() {
    let rig = approving().await;
    let name = unique("shop-uri");
    rig.add(json!({"name": name, "kind": "mongodb", "uri": "MONGODB://app@db.local/shop?authSource=admin", "connection_type": "Production"}))
        .await;
    let record = stored(&name).unwrap();
    assert_eq!(record.uri, "mongodb://app@db.local/shop?authSource=admin");
    assert_eq!(record.connection_type, "production");
    // A production connection is said to be one in the question.
    assert!(rig.seen.asked()[0].0.contains("PRODUCTION"), "{}", rig.seen.asked()[0].0);
}

#[tokio::test]
async fn a_declined_dismissed_or_malformed_answer_changes_nothing() {
    let answers: [Result<ElicitResult, McpError>; 5] = [
        Ok(accepted(false)),
        Ok(ElicitResult::new(ElicitationAction::Decline)),
        Ok(ElicitResult::new(ElicitationAction::Cancel)),
        Ok(ElicitResult::new(ElicitationAction::Accept).with_content(json!({"answer": "yes"}))),
        Err(McpError::internal_error("the client failed", None)),
    ];
    for answer in answers {
        let rig = rig(true, answer, true).await;
        let name = unique("declined");
        let result = rig.add(add_args(&name)).await;
        assert_eq!(code(&result), "agent.write_refused");
        assert!(stored(&name).is_none());
        assert_eq!(rig.seen.asked().len(), 1);
        rig.app.expect_changed(0);
        assert!(!rig.everything(&result).contains(PASSWORD));
        let entries = rig.harness.fixture.audit_entries();
        assert_ne!(entries[0].approval.as_deref(), Some("approved"));
        assert_ne!(entries[0].outcome, "ok");
        assert!(rig.harness.fixture.keys.loaded_accounts().is_empty());
        // Nothing was saved in the secret store either.
        for record in list_connections().unwrap() {
            assert_eq!(rig.secret(&record.id), None);
        }
    }
}

#[tokio::test]
async fn a_client_that_cannot_ask_is_refused_and_so_is_an_app_with_the_switch_off() {
    // No elicitation capability.
    for rig in [rig(false, Ok(accepted(true)), true).await] {
        let name = unique("no-elicit");
        let result = rig.add(add_args(&name)).await;
        assert_eq!(code(&result), "agent.write_refused");
        assert!(error_message(&result).contains("cannot show approval questions"), "{}", error_message(&result));
        assert!(stored(&name).is_none());
        assert!(rig.seen.asked().is_empty());
        assert!(!error_message(&result).contains(PASSWORD));
    }
    // A plain client that never heard of elicitation.
    let fixture = Fixture::new();
    fixture.set_mcp_writes(true);
    let harness = Harness::start(fixture).await;
    let name = unique("plain-client");
    let result = harness.call("add_connection", add_args(&name)).await;
    assert_eq!(code(&result), "agent.write_refused");
    assert!(stored(&name).is_none());
    // The switch is off: refused before anything is asked.
    let rig = rig(true, Ok(accepted(true)), false).await;
    let name = unique("switch-off");
    let result = rig.add(add_args(&name)).await;
    assert_eq!(code(&result), "agent.write_refused");
    assert!(error_message(&result).contains("turned off in tablex"), "{}", error_message(&result));
    assert!(stored(&name).is_none());
    assert!(rig.seen.asked().is_empty());
}

#[tokio::test]
async fn every_connection_change_asks_with_a_schema_7_file_that_has_no_switch() {
    // The settings of the current app: no switch to turn on. Each call is asked about, once.
    for (answer, stored_after) in [(accepted(true), true), (accepted(false), false)] {
        let app = FakeApp::listening();
        let fixture = Fixture::with_notify(Some(app.client()));
        fixture.write_settings(r#"{"schema_version": 7, "ai": {}}"#);
        let asker = Asker::answering(true, Ok(answer));
        let seen = Arc::clone(&asker.seen);
        let rig = Rig { harness: Harness::start_with(fixture, asker).await, seen, app };
        let name = unique("no-switch");
        let result = rig.add(add_args(&name)).await;
        assert_eq!(rig.seen.asked().len(), 1, "asked once: {}", text(&result));
        assert_eq!(stored(&name).is_some(), stored_after, "{}", text(&result));
        assert_eq!(code(&result) == "ok", stored_after, "{}", text(&result));
        if !stored_after {
            assert_eq!(code(&result), "agent.write_refused");
        }
    }
    // The old switch explicitly off, in a file of this schema (a downgrade and back) or of an older
    // app, still refuses and asks nobody (see `an_approved_add_stores_the_record...`).
    let app = FakeApp::listening();
    let fixture = Fixture::with_notify(Some(app.client()));
    fixture.write_settings(r#"{"schema_version": 7, "ai": {"mcp_writes": false}}"#);
    let asker = Asker::answering(true, Ok(accepted(true)));
    let seen = Arc::clone(&asker.seen);
    let rig = Rig { harness: Harness::start_with(fixture, asker).await, seen, app };
    let name = unique("switch-off");
    let result = rig.add(add_args(&name)).await;
    assert_eq!(code(&result), "agent.write_refused", "{}", text(&result));
    assert!(rig.seen.asked().is_empty());
    assert!(stored(&name).is_none());
}

#[tokio::test]
async fn invalid_input_is_refused_before_anything_is_asked() {
    let rig = approving().await;
    let name = unique("invalid");
    let base = |change: Value| {
        let mut args = add_args(&name);
        for (key, value) in change.as_object().unwrap() {
            if value.is_null() {
                args.as_object_mut().unwrap().remove(key);
            } else {
                args[key] = value.clone();
            }
        }
        args
    };
    let cases = [
        ("an unknown kind", base(json!({"kind": "oracle"}))),
        ("port 0", base(json!({"port": 0}))),
        ("port too big", base(json!({"port": 65536}))),
        ("a negative port", base(json!({"port": -5}))),
        ("a port as text", base(json!({"port": "5432"}))),
        ("an empty name", base(json!({"name": "   "}))),
        ("a long name", base(json!({"name": "n".repeat(129)}))),
        ("a name with a line break", base(json!({"name": "a\nb"}))),
        ("a name with a direction change", base(json!({"name": "a\u{202e}b"}))),
        ("a host with a path", base(json!({"host": "db.local/evil"}))),
        ("no host", base(json!({"host": null}))),
        ("a uri and fields", base(json!({"uri": "postgresql://db.local/shop"}))),
        ("an unknown type", base(json!({"connection_type": "staging"}))),
        ("an unknown tls mode", base(json!({"options": {"tls": "maybe"}}))),
        ("an ssh tunnel", base(json!({"ssh": {"host": "bastion"}}))),
        ("an empty password", base(json!({"password": ""}))),
        ("a password with a NUL", base(json!({"password": "a\u{0}b"}))),
    ];
    for (what, args) in cases {
        let result = rig.add(args).await;
        assert_eq!(code(&result), "agent.invalid_arguments", "{what}: {}", text(&result));
        assert!(!everything(&rig, &result).contains(PASSWORD), "{what}");
    }
    let uris = [
        ("a password in the uri", "postgresql://app:hunter2@db.local/shop"),
        ("an unsafe option", "postgresql://app@db.local/shop?sslrootcert=/etc/ca.pem"),
        ("another kind's scheme", "mysql://app@db.local/shop"),
        ("not a uri", "db.local"),
    ];
    for (what, uri) in uris {
        let result = rig.add(json!({"name": name, "kind": "postgresql", "uri": uri})).await;
        assert_eq!(code(&result), "agent.invalid_arguments", "{what}: {}", text(&result));
        assert!(!text(&result).contains("hunter2"), "{what}");
    }
    let relative = rig.add(json!({"name": name, "kind": "sqlite", "path": "shop.db"})).await;
    assert_eq!(code(&relative), "agent.invalid_arguments");
    assert!(stored(&name).is_none());
    assert!(rig.seen.asked().is_empty());
}

/// The `ssl` flag of `add_connection` is the TLS choice in the shape other clients give it: true is
/// `require` (`verify_full` on MongoDB, which takes no weaker one), false is `disable`.
#[tokio::test]
async fn the_ssl_flag_of_an_add_is_a_tls_choice_and_must_agree_with_options_tls() {
    let rig = approving().await;
    let uri_of = |name: &str| stored(name).expect("stored").uri;
    for (kind, ssl, uri_end) in [
        ("postgresql", json!(true), "?sslmode=require"),
        ("postgresql", json!(false), "?sslmode=disable"),
        ("mysql", json!(true), "?ssl-mode=REQUIRED"),
        ("mariadb", json!(false), "?ssl-mode=DISABLED"),
        ("mongodb", json!(true), "?tls=true"),
        ("mongodb", json!(false), "?tls=false"),
    ] {
        let name = unique("ssl");
        let result = rig.add(json!({"name": name, "kind": kind, "host": "db.local", "database": "shop", "ssl": ssl})).await;
        assert_eq!(code(&result), "ok", "{kind} {ssl}: {}", text(&result));
        assert!(uri_of(&name).ends_with(uri_end), "{kind} {ssl}: {}", uri_of(&name));
    }
    // `options.ssl` is the same flag; both may be given when they agree; `options.tls` may be the finer one.
    let name = unique("ssl");
    let both = rig
        .add(json!({"name": name, "kind": "postgresql", "host": "db.local", "ssl": true, "options": {"ssl": true, "tls": "verify_full"}}))
        .await;
    assert_eq!(code(&both), "ok", "{}", text(&both));
    assert!(uri_of(&name).ends_with("?sslmode=verify-full"), "{}", uri_of(&name));
    // Disagreeing choices are refused before anyone is asked.
    let asked = rig.seen.asked().len();
    for (what, extra) in [
        ("ssl false with tls require", json!({"ssl": false, "options": {"tls": "require"}})),
        ("ssl true with tls disable", json!({"ssl": true, "options": {"tls": "disable"}})),
        ("ssl and options.ssl differ", json!({"ssl": true, "options": {"ssl": false}})),
        ("ssl for SQLite", json!({"kind": "sqlite", "host": null, "path": "/tmp/x.db", "ssl": true})),
        ("ssl that is not a flag", json!({"ssl": "yes"})),
    ] {
        let mut args = json!({"name": unique("ssl"), "kind": "postgresql", "host": "db.local"});
        for (key, value) in extra.as_object().unwrap() {
            if value.is_null() {
                args.as_object_mut().unwrap().remove(key);
            } else {
                args[key] = value.clone();
            }
        }
        let result = rig.add(args).await;
        assert_eq!(code(&result), "agent.invalid_arguments", "{what}: {}", text(&result));
    }
    assert_eq!(rig.seen.asked().len(), asked);
}

fn everything(rig: &Rig, result: &CallToolResult) -> String {
    rig.everything(result)
}

#[tokio::test]
async fn a_name_that_is_taken_is_refused_whatever_its_case() {
    let rig = approving().await;
    let name = unique("taken");
    structured(&rig.add(add_args(&name)).await);
    let asked = rig.seen.asked().len();
    for taken in [name.clone(), name.to_uppercase(), format!("  {name} ")] {
        let result = rig.add(add_args(&taken)).await;
        assert_eq!(code(&result), "agent.invalid_arguments", "{taken}");
        assert!(error_message(&result).contains("already exists"));
    }
    // A saved connection of the fixture is as good as one added through the tool.
    let existing = rig.harness.fixture.connection(None);
    let existing_name = list_connections().unwrap().into_iter().find(|r| r.id == existing.id).unwrap().name;
    assert_eq!(code(&rig.add(add_args(&existing_name)).await), "agent.invalid_arguments");
    assert_eq!(rig.seen.asked().len(), asked);
    assert_eq!(list_connections().unwrap().iter().filter(|r| r.name == name).count(), 1);
}

#[tokio::test]
async fn an_app_that_is_not_running_does_not_fail_the_call() {
    for notify in [
        None,
        Some(AppClient::new(std::env::temp_dir().join("tablex-no-such-app-socket.sock"))),
    ] {
        let fixture = Fixture::with_notify(notify);
        fixture.set_mcp_writes(true);
        let harness = Harness::start_with(fixture, Asker::answering(true, Ok(accepted(true)))).await;
        let name = unique("no-app");
        let body = structured(&harness.call("add_connection", add_args(&name)).await);
        assert_eq!(body["app_notified"], false);
        assert!(stored(&name).is_some());
    }
}

#[tokio::test]
async fn three_declines_close_the_connection_tools_for_the_session() {
    let rig = rig(true, Ok(accepted(false)), true).await;
    for _ in 0..3 {
        let result = rig.add(add_args(&unique("nagging"))).await;
        assert!(error_message(&result).contains("did not approve"), "{}", error_message(&result));
    }
    let result = rig.add(add_args(&unique("nagging"))).await;
    assert_eq!(code(&result), "agent.write_refused");
    assert!(error_message(&result).contains("declined"), "{}", error_message(&result));
    assert_eq!(rig.seen.asked().len(), 3);
}

// ------------------------------------------------------------------------------------ duplicate

#[tokio::test]
async fn a_copy_has_the_same_address_and_type_and_the_password_only_when_the_original_has_one() {
    let rig = approving().await;
    // An original with a saved password (added through the tool) and one without.
    let with = unique("orig-with-pw");
    let with_id = structured(&rig.add(add_args(&with)).await)["connection_id"].as_str().unwrap().to_owned();
    let without = unique("orig-without-pw");
    let without_id = structured(
        &rig.add(json!({"name": without, "kind": "mysql", "host": "db.local", "database": "orders", "user": "app"})).await,
    )["connection_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let copy_name = unique("copy-with-pw");
    let body = structured(&rig.harness.call("duplicate_connection", json!({"connection_id": with_id, "name": copy_name})).await);
    let copy_id = body["connection_id"].as_str().unwrap().to_owned();
    assert_ne!(copy_id, with_id);
    assert_eq!((body["password_saved"].clone(), body["agent_access"].clone()), (json!(true), json!("off")));
    let (original, copy) = (stored(&with).unwrap(), stored(&copy_name).unwrap());
    assert_eq!(copy.uri, original.uri);
    assert_eq!((copy.db_type.as_str(), copy.connection_type.as_str()), (original.db_type.as_str(), original.connection_type.as_str()));
    assert!(copy.save_password && !copy.is_pinned);
    assert_eq!(copy.id, copy_id.to_uppercase());
    assert_eq!(rig.secret(&copy_id).as_deref(), Some(PASSWORD));
    assert_eq!(rig.secret(&with_id).as_deref(), Some(PASSWORD));
    let question = rig.seen.asked().last().unwrap().0.clone();
    for part in ["COPY", &with, &copy_name, "the saved password of the original is copied"] {
        assert!(question.contains(part), "{part}: {question}");
    }
    assert!(!question.contains(PASSWORD));

    let copy_name = unique("copy-without-pw");
    let body = structured(&rig.harness.call("duplicate_connection", json!({"connection_id": without_id, "name": copy_name})).await);
    let copy = stored(&copy_name).unwrap();
    assert_eq!(body["password_saved"], false);
    assert!(!copy.save_password);
    assert_eq!(copy.uri, stored(&without).unwrap().uri);
    assert_eq!(rig.secret(body["connection_id"].as_str().unwrap()), None);
    assert!(rig.seen.asked().last().unwrap().0.contains("none (the original has none saved)"));
    assert!(!rig.everything(&rig.harness.call("list_connections", json!({})).await).contains(PASSWORD));
}

#[tokio::test]
async fn a_copy_does_not_get_the_originals_access_setting() {
    let rig = approving().await;
    let original = rig.harness.fixture.connection(Some("read"));
    let name = unique("copy-of-read");
    let body = structured(&rig.harness.call("duplicate_connection", json!({"connection_id": original.id, "name": name})).await);
    let copy = stored(&name).unwrap();
    assert!(!copy.overrides_json.contains("agent.access"), "{}", copy.overrides_json);
    // Its type (none here) gives agents nothing: the copy is off, the original is not.
    assert_eq!(body["agent_access"], "off");
    let listed = structured(&rig.harness.call("list_connections", json!({})).await);
    let access = |id: &str| listed["connections"].as_array().unwrap().iter().find(|e| e["id"] == id).unwrap()["access"].clone();
    assert_eq!(access(&original.id), "read");
    assert_eq!(access(body["connection_id"].as_str().unwrap()), "off");
}

#[tokio::test]
async fn a_copy_of_a_connection_limited_below_the_default_keeps_the_lower_level_and_the_question_says_so() {
    let rig = approving().await;
    // Everything of type development gets Read and write by default; this one was set to Off.
    rig.harness.fixture.set_default_access("read_write");
    let original = rig.harness.fixture.typed_connection(Some("off"), "development");
    let name = unique("copy-of-off");
    let body = structured(&rig.harness.call("duplicate_connection", json!({"connection_id": original.id, "name": name})).await);
    let copy = stored(&name).unwrap();
    assert!(copy.overrides_json.contains(r#""agent.access":"off""#), "{}", copy.overrides_json);
    assert_eq!(body["agent_access"], "off", "never more than the original");
    let question = rig.seen.asked().last().unwrap().0.clone();
    assert!(question.contains("Agent access on the copy: Off"), "{question}");
    // At the default, or above it, the copy follows the default like a new connection.
    let plain = rig.harness.fixture.typed_connection(Some("read_write"), "development");
    let name = unique("copy-of-read");
    let body = structured(&rig.harness.call("duplicate_connection", json!({"connection_id": plain.id, "name": name})).await);
    assert!(!stored(&name).unwrap().overrides_json.contains("agent.access"));
    assert_eq!(body["agent_access"], "read_write");
    assert!(rig.seen.asked().last().unwrap().0.contains("Agent access on the copy: Read and write"));
}

#[tokio::test]
async fn a_copy_is_refused_for_a_name_in_use_or_an_unknown_connection_and_asks_nothing() {
    let rig = approving().await;
    let original = rig.harness.fixture.connection(Some("read"));
    let original_name = list_connections().unwrap().into_iter().find(|r| r.id == original.id).unwrap().name;
    for (id, name) in [(original.id.as_str(), original_name.as_str()), (original.id.as_str(), ""), ("no-such-id", "copy-x")] {
        let result = rig.harness.call("duplicate_connection", json!({"connection_id": id, "name": name})).await;
        assert_eq!(code(&result), "agent.invalid_arguments", "{id} {name}");
    }
    assert!(rig.seen.asked().is_empty());
}

#[tokio::test]
async fn a_declined_copy_stores_nothing() {
    let rig = rig(true, Ok(ElicitResult::new(ElicitationAction::Decline)), true).await;
    let original = rig.harness.fixture.connection(Some("read"));
    let name = unique("declined-copy");
    let result = rig.harness.call("duplicate_connection", json!({"connection_id": original.id, "name": name})).await;
    assert_eq!(code(&result), "agent.write_refused");
    assert!(stored(&name).is_none());
    rig.app.expect_changed(0);
}

// ------------------------------------------------------------------------------------- remove

#[tokio::test]
async fn a_removal_deletes_the_record_its_secrets_and_pins_and_closes_the_session() {
    let rig = approving().await;
    let fixture = &rig.harness.fixture;
    let conn = fixture.connection(Some("read"));
    let record = list_connections().unwrap().into_iter().find(|r| r.id == conn.id).unwrap();
    // Secrets under both spellings of the id, and a pinned node.
    for account in [conn.id.to_uppercase(), conn.id.clone()] {
        fixture.keys.write(SecretKind::Database, &account, PASSWORD).unwrap();
        fixture.keys.write(SecretKind::SshPassword, &account, PASSWORD).unwrap();
    }
    let db = engine_storage::app_db::default_path();
    engine_storage::pinned_nodes::pin(&db, &conn.id, "db/main").unwrap();
    assert_eq!(engine_storage::pinned_nodes::list(&db, &conn.id).unwrap(), ["db/main"]);
    // The agent has a session open on it.
    structured(&rig.harness.call("open_session", json!({"connection_id": conn.id})).await);
    assert!(fixture.layer.is_open(&conn.id));

    let result = rig.harness.call("remove_connection", json!({"connection_id": conn.id})).await;
    let body = structured(&result);
    assert_eq!(body, json!({"connection_id": conn.id, "app_notified": true}));
    assert!(stored(&record.name).is_none());
    assert!(get_connection(&conn.id).unwrap().is_none());
    for account in [conn.id.to_uppercase(), conn.id.clone()] {
        for kind in [SecretKind::Database, SecretKind::SshPassword] {
            assert_eq!(fixture.keys.load(kind, &account).unwrap(), None, "{kind:?} {account}");
        }
    }
    assert!(engine_storage::pinned_nodes::list(&db, &conn.id).unwrap().is_empty());
    assert!(!fixture.layer.is_open(&conn.id));
    rig.app.expect_changed(1);
    let question = rig.seen.asked().last().unwrap().0.clone();
    assert!(question.contains("REMOVE") && question.contains(&record.name), "{question}");
    assert!(!question.contains("PRODUCTION"));
    let entries = fixture.audit_entries();
    let entry = entries.iter().find(|entry| entry.tool == "remove_connection").unwrap();
    assert_eq!((entry.outcome.as_str(), entry.approval.as_deref()), ("ok", Some("approved")));
    assert!(!rig.everything(&result).contains(PASSWORD));
}

#[tokio::test]
async fn the_question_for_a_production_connection_says_so() {
    let rig = approving().await;
    let conn = rig.harness.fixture.typed_connection(Some("read"), "production");
    structured(&rig.harness.call("remove_connection", json!({"connection_id": conn.id})).await);
    assert!(rig.seen.asked()[0].0.contains("WARNING: this is a PRODUCTION connection"), "{}", rig.seen.asked()[0].0);
    assert!(get_connection(&conn.id).unwrap().is_none());
}

#[tokio::test]
async fn a_declined_removal_or_an_unknown_connection_changes_nothing() {
    let rig = rig(true, Ok(ElicitResult::new(ElicitationAction::Decline)), true).await;
    let fixture = &rig.harness.fixture;
    let conn = fixture.connection(Some("read"));
    fixture.keys.write(SecretKind::Database, &conn.id.to_uppercase(), PASSWORD).unwrap();
    structured(&rig.harness.call("open_session", json!({"connection_id": conn.id})).await);
    let result = rig.harness.call("remove_connection", json!({"connection_id": conn.id})).await;
    assert_eq!(code(&result), "agent.write_refused");
    assert!(get_connection(&conn.id).unwrap().is_some());
    assert_eq!(rig.secret(&conn.id).as_deref(), Some(PASSWORD));
    assert!(fixture.layer.is_open(&conn.id));
    rig.app.expect_changed(0);
    let asked = rig.seen.asked().len();
    let unknown = rig.harness.call("remove_connection", json!({"connection_id": "no-such-id"})).await;
    assert_eq!(code(&unknown), "agent.invalid_arguments");
    assert_eq!(rig.seen.asked().len(), asked);
}

#[tokio::test]
async fn a_client_that_cannot_ask_cannot_remove_or_copy() {
    let rig = rig(false, Ok(accepted(true)), true).await;
    let conn = rig.harness.fixture.connection(Some("read"));
    for (tool, args) in [
        ("remove_connection", json!({"connection_id": conn.id})),
        ("duplicate_connection", json!({"connection_id": conn.id, "name": unique("no-ask-copy")})),
    ] {
        let result = rig.harness.call(tool, args).await;
        assert_eq!(code(&result), "agent.write_refused", "{tool}");
        assert!(error_message(&result).contains("cannot show approval questions"));
    }
    assert!(get_connection(&conn.id).unwrap().is_some());
}

#[tokio::test]
async fn cancelling_the_request_while_the_question_waits_adds_nothing_even_if_it_is_answered_late() {
    let (asker, mut desk) = Asker::manual(true);
    let app = FakeApp::listening();
    let fixture = Fixture::with_notify(Some(app.client()));
    fixture.set_mcp_writes(true);
    let harness = Harness::start_with(fixture, asker).await;
    let name = unique("cancelled");
    let call = harness.start_call("add_connection", add_args(&name)).await;
    let question = within("a question", desk.recv()).await.expect("the question arrives");
    assert!(question.message.contains(&name));
    call.cancel(Some("test".into())).await.unwrap();
    poll("the withdrawn question", async || question.cancelled.is_cancelled().then_some(())).await;
    let entry = poll("the cancelled call in the audit log", async || {
        harness
            .fixture
            .audit_entries()
            .into_iter()
            .find(|entry| entry.tool == "add_connection" && entry.outcome == "agent.cancelled")
    })
    .await;
    assert_eq!(entry.approval.as_deref(), Some("cancelled"));
    question.accept(true);
    assert!(stored(&name).is_none());
    app.expect_changed(0);
}

// --------------------------------------------------------------------------------------- update

const ROTATED: &str = "Rot8-Zq81 p@ss:/?#";

fn shown_id(record: &SavedConnectionRecord) -> String {
    engine_connect::records::display_connection_id(&record.id)
}

fn record_of(id: &str) -> SavedConnectionRecord {
    get_connection(id).unwrap().expect("the record stays")
}

/// Agents may read it, so they are told why it is left alone.
const VISIBLE: &str = r#"{"agent.access":"read"}"#;

/// [`save_connection`] of a connection that saves its password.
fn saving(name: &str, uri: &str, db_type: &str, connection_type: &str, overrides: &str) -> SavedConnectionRecord {
    let record = SavedConnectionRecord { save_password: true, ..save_connection(name, uri, db_type, connection_type, overrides) };
    engine_storage::connection::upsert_connection(&record).unwrap();
    record
}

/// [`saving`] through the SSH gateway `bastion`, which connects on to `remote` (`""`: the URI's own host).
fn tunnelled(name: &str, uri: &str, bastion: &str, remote: &str, overrides: &str) -> SavedConnectionRecord {
    let ssh = json!({"ssh": {"isEnabled": true, "host": bastion, "port": "22", "user": "ops", "remoteHost": remote, "remotePort": ""}});
    let record = SavedConnectionRecord { network_settings_json: ssh.to_string(), ..saving(name, uri, "postgresql", "development", overrides) };
    engine_storage::connection::upsert_connection(&record).unwrap();
    record
}

#[tokio::test]
async fn an_update_by_id_changes_the_user_and_the_password_and_nothing_else() {
    let rig = approving().await;
    let name = unique("rotate-one");
    let before = saving(&name, "postgresql://old_app@one.example.test:5432/shop?sslmode=require&application_name=a%20b", "postgresql", "test", VISIBLE);
    let result = rig.harness.call("update_connection", json!({"connection_id": shown_id(&before), "user": "new app@dom", "password": ROTATED})).await;
    assert_eq!(
        structured(&result),
        json!({"connections": [{"connection_id": shown_id(&before), "name": name, "changed": ["user", "password"]}], "app_notified": true})
    );
    let after = record_of(&before.id);
    assert_eq!(after.uri, "postgresql://new%20app%40dom@one.example.test:5432/shop?sslmode=require&application_name=a%20b");
    assert!(after.save_password);
    assert_eq!(
        after,
        SavedConnectionRecord { uri: after.uri.clone(), save_password: true, updated_at: after.updated_at, ..before.clone() }
    );
    assert_eq!(rig.secret(&before.id).as_deref(), Some(ROTATED));
    rig.app.expect_changed(1);

    let asked = rig.seen.asked();
    assert_eq!(asked.len(), 1);
    let question = &asked[0].0;
    for part in ["CHANGE", &name, "one.example.test", "server `one.example.test:5432`", "user `old_app` -> `new app@dom`", "a new one is given", "not shown here", "`Test`"] {
        assert!(question.contains(part), "{part}: {question}");
    }
    assert!(!question.contains("PRODUCTION"));
    let all = rig.everything(&result);
    assert!(!all.contains("Zq81") && !all.contains("Rot8"), "{all}");
    let entries = rig.harness.fixture.audit_entries();
    let entry = entries.iter().find(|entry| entry.tool == "update_connection").unwrap();
    assert_eq!((entry.outcome.as_str(), entry.approval.as_deref()), ("ok", Some("approved")));
    assert!(entry.statement.as_deref().unwrap().contains(&name), "{entry:?}");
}

#[tokio::test]
async fn an_update_by_host_changes_every_connection_of_the_server_and_says_what_it_leaves_alone() {
    let rig = approving().await;
    let (a, b, c, d) = (unique("fleet-a"), unique("fleet-b"), unique("fleet-c"), unique("fleet-d"));
    let mut pg = save_connection(&a, "postgresql://reader@fleet.example.test:5432/main", "postgresql", "production", "");
    // A record whose id is in lowercase, with its password saved under that spelling.
    engine_storage::connection::delete_connection(&pg.id).unwrap();
    pg.id = pg.id.to_lowercase();
    pg.save_password = true;
    engine_storage::connection::upsert_connection(&pg).unwrap();
    rig.harness.fixture.keys.write(SecretKind::Database, &pg.id, PASSWORD).unwrap();
    let mongo = saving(&b, "mongodb://writer@other.example.test:27017,FLEET.example.test.:27018/app?replicaSet=r0", "mongodb", "development", VISIBLE);
    let nats = saving(&c, "nats://fleet.example.test:4222?auth=token", "nats", "development", VISIBLE);
    let elsewhere = save_connection(&d, "postgresql://reader@fleet2.example.test:5432/main", "postgresql", "development", "");

    let result = rig.harness.call("update_connection", json!({"host": "Fleet.Example.Test", "password": ROTATED})).await;
    let body = structured(&result);
    let changed: Vec<(&str, &Value)> = body["connections"].as_array().unwrap().iter().map(|one| (one["name"].as_str().unwrap(), &one["changed"])).collect();
    assert_eq!(changed, [(a.as_str(), &json!(["password"])), (b.as_str(), &json!(["password"]))], "{body}");
    assert_eq!(body["skipped"][0]["name"], c.as_str(), "{body}");
    assert!(body["skipped"][0]["reason"].as_str().unwrap().contains("token"), "{body}");
    // Without `user` the saved users stay, and so does every byte of the addresses.
    assert_eq!(record_of(&pg.id).uri, pg.uri);
    assert_eq!(record_of(&mongo.id).uri, mongo.uri);
    assert!(record_of(&mongo.id).save_password);
    // Under the spelling the connection used.
    assert_eq!(rig.harness.fixture.keys.load(SecretKind::Database, &pg.id).unwrap().as_deref(), Some(ROTATED));
    assert_eq!(rig.secret(&pg.id), None);
    assert_eq!(rig.secret(&mongo.id).as_deref(), Some(ROTATED));
    for untouched in [&nats, &elsewhere] {
        assert_eq!(&record_of(&untouched.id), untouched);
        assert_eq!(rig.secret(&untouched.id), None);
    }
    let question = rig.seen.asked()[0].0.clone();
    for part in ["2 saved connections, 1 of them PRODUCTION,", &a, &b, "Not changed", &c, "`reader` (unchanged)", "`writer` (unchanged)"] {
        assert!(question.contains(part), "{part}: {question}");
    }
    assert!(!question.contains(&d));
    assert!(!rig.everything(&result).contains("Zq81"));

    // `port` and `kind` narrow the choice.
    let narrowed = rig.harness.call("update_connection", json!({"host": "fleet.example.test", "port": 27018, "user": "writer2"})).await;
    assert_eq!(structured(&narrowed)["connections"].as_array().unwrap().len(), 1);
    assert!(record_of(&mongo.id).uri.starts_with("mongodb://writer2@other.example.test:27017,"));
    let none = rig.harness.call("update_connection", json!({"host": "fleet.example.test", "kind": "mysql", "user": "x"})).await;
    assert_eq!(code(&none), "agent.invalid_arguments", "{}", text(&none));
}

#[tokio::test]
async fn a_declined_update_changes_nothing() {
    let rig = rig(true, Ok(accepted(false)), true).await;
    let record = saving(&unique("declined-update"), "mysql://old@declined.example.test/shop", "mysql", "development", "");
    rig.harness.fixture.keys.write(SecretKind::Database, &record.id, PASSWORD).unwrap();
    let result = rig.harness.call("update_connection", json!({"connection_id": shown_id(&record), "user": "new", "password": ROTATED})).await;
    assert_eq!(code(&result), "agent.write_refused");
    assert_eq!(record_of(&record.id), record);
    assert_eq!(rig.secret(&record.id).as_deref(), Some(PASSWORD));
    rig.app.expect_changed(0);
    assert!(!rig.everything(&result).contains("Zq81"));
}

#[tokio::test]
async fn a_connection_edited_removed_or_added_while_the_question_is_open_stops_the_whole_update() {
    for what in ["edited", "removed", "added"] {
        let (asker, mut desk) = Asker::manual(true);
        let app = FakeApp::listening();
        let fixture = Fixture::with_notify(Some(app.client()));
        fixture.set_mcp_writes(true);
        let harness = Harness::start_with(fixture, asker).await;
        let host = format!("moving-{what}.example.test");
        let uri = format!("postgresql://old@{host}/shop");
        let first = saving(&unique("moving-a"), &uri, "postgresql", "development", VISIBLE);
        let second = saving(&unique("moving-b"), &uri, "postgresql", "development", VISIBLE);
        let call = harness.start_call("update_connection", json!({"host": host, "user": "new", "password": ROTATED})).await;
        let question = within("a question", desk.recv()).await.expect("the question arrives");
        match what {
            "edited" => {
                engine_storage::connection::upsert_connection(&SavedConnectionRecord { uri: format!("{uri}2"), ..second.clone() }).unwrap();
            }
            "removed" => engine_storage::connection::delete_connection(&second.id).unwrap(),
            _ => {
                saving(&unique("moving-c"), &uri, "postgresql", "development", VISIBLE);
            }
        }
        question.accept(true);
        let result = unwrap_call(within("the call", call.await_response()).await.unwrap());
        assert_eq!(code(&result), "agent.not_connected", "{what}: {}", text(&result));
        assert_eq!(record_of(&first.id), first, "{what}: nothing was changed");
        assert_eq!(harness.fixture.keys.load(SecretKind::Database, &first.id).unwrap(), None, "{what}");
        app.expect_changed(0);
    }
}

#[tokio::test]
async fn an_update_that_makes_no_sense_is_refused_before_anything_is_asked() {
    let rig = approving().await;
    let file = rig.harness.fixture.connection(Some("read"));
    let token = saving(&unique("token-nats"), "nats://token.example.test?auth=token", "nats", "development", VISIBLE);
    for (args, says) in [
        (json!({"connection_id": file.id, "password": ROTATED}), "database file"),
        (json!({"connection_id": shown_id(&token), "password": ROTATED}), "token"),
        (json!({"host": "token.example.test", "password": ROTATED}), "token"),
        (json!({"host": "nobody.example.test", "password": ROTATED}), "no saved connection"),
        (json!({"connection_id": "no-such-id", "password": ROTATED}), "not a saved connection"),
        (json!({"connection_id": shown_id(&token), "user": "a\u{202e}b"}), "no shape"),
    ] {
        let result = rig.harness.call("update_connection", args.clone()).await;
        assert_eq!(code(&result), "agent.invalid_arguments", "{args}: {}", text(&result));
        assert!(error_message(&result).contains(says), "{says}: {}", error_message(&result));
        assert!(!everything(&rig, &result).contains("Zq81"), "{args}");
    }
    assert!(rig.seen.asked().is_empty());
}

#[tokio::test]
async fn a_password_that_cannot_be_saved_leaves_that_connection_as_it_was_and_the_others_change() {
    let rig = approving().await;
    let uri = "postgresql://old@partial.example.test/shop";
    let failing = saving(&unique("partial-a"), uri, "postgresql", "development", VISIBLE);
    let working = saving(&unique("partial-b"), uri, "postgresql", "development", VISIBLE);
    rig.harness.fixture.keys.refused_writes.lock().unwrap().push(failing.id.clone());
    let result = rig.harness.call("update_connection", json!({"host": "partial.example.test", "user": "new", "password": ROTATED})).await;
    let body = structured(&result);
    assert_eq!(body["connections"][0]["changed"], json!([]), "{body}");
    assert!(body["connections"][0]["error"].as_str().unwrap().contains("nothing was changed"), "{body}");
    assert_eq!(body["connections"][1]["changed"], json!(["user", "password"]), "{body}");
    // Neither the user name nor the flag of a password that was not saved.
    assert_eq!(record_of(&failing.id), failing);
    assert!(record_of(&working.id).save_password);
    assert!(record_of(&working.id).uri.starts_with("postgresql://new@"));
    assert!(!rig.everything(&result).contains("Zq81"));
    // When every one fails, the call does.
    let alone = rig.harness.call("update_connection", json!({"connection_id": shown_id(&failing), "password": ROTATED})).await;
    assert_eq!(code(&alone), "connections.store_failed", "{}", text(&alone));
    assert!(!rig.everything(&alone).contains("Zq81"));
}

#[tokio::test]
async fn a_host_never_selects_a_tunnelled_connection_and_its_question_shows_where_it_goes() {
    let rig = approving().await;
    let (a, b, direct) = (unique("tunnel-a"), unique("tunnel-b"), unique("tunnel-direct"));
    // Two `localhost` addresses behind different gateways are different servers.
    let first = tunnelled(&a, "postgresql://app@localhost:15999/shop", "bastion-a.example.test", "db-a.internal.example.test", VISIBLE);
    let second = tunnelled(&b, "postgresql://app@localhost:15999/shop", "bastion-b.example.test", "", VISIBLE);
    // The URI's host, or the tunnel's own remote host: neither selects them.
    for host in ["localhost", "db-a.internal.example.test"] {
        let mut args = json!({"host": host, "password": ROTATED});
        if host == "localhost" {
            args["port"] = json!(15999);
        }
        let result = rig.harness.call("update_connection", args).await;
        assert_eq!(code(&result), "agent.invalid_arguments", "{host}: {}", text(&result));
        assert!(error_message(&result).contains("SSH tunnel or a proxy") && error_message(&result).contains(&a), "{}", error_message(&result));
    }
    assert!(rig.seen.asked().is_empty());
    let third = saving(&direct, "postgresql://app@localhost:15999/shop", "postgresql", "development", VISIBLE);
    let result = rig.harness.call("update_connection", json!({"host": "localhost", "port": 15999, "password": ROTATED})).await;
    let body = structured(&result);
    assert_eq!(body["connections"].as_array().unwrap().len(), 1, "{body}");
    assert_eq!(body["connections"][0]["name"], direct.as_str());
    assert_eq!(body["skipped"].as_array().unwrap().len(), 2, "{body}");
    assert_eq!(rig.secret(&third.id).as_deref(), Some(ROTATED));
    for record in [&first, &second] {
        assert_eq!(rig.secret(&record.id), None);
    }
    // By id it is changed, and the question says the gateway and the real target.
    for (record, target) in [(&first, "`db-a.internal.example.test:15999`"), (&second, "`localhost:15999`")] {
        structured(&rig.harness.call("update_connection", json!({"connection_id": shown_id(record), "password": ROTATED})).await);
        let question = rig.seen.asked().last().unwrap().0.clone();
        let gateway = if record.id == first.id { "bastion-a" } else { "bastion-b" };
        assert!(question.contains(&format!("through SSH gateway `{gateway}.example.test:22` to {target}")), "{question}");
        assert_eq!(rig.secret(&record.id).as_deref(), Some(ROTATED));
    }
}

#[tokio::test]
async fn no_password_is_saved_for_a_connection_that_does_not_save_its_own() {
    let rig = approving().await;
    let uri = "postgresql://old@nosave.example.test/shop";
    let asks = save_connection(&unique("asks-each-time"), uri, "postgresql", "development", VISIBLE);
    for args in [json!({"password": ROTATED}), json!({"password": ROTATED, "user": "new"})] {
        let mut args = args;
        args["connection_id"] = json!(shown_id(&asks));
        let result = rig.harness.call("update_connection", args).await;
        assert_eq!(code(&result), "agent.invalid_arguments", "{}", text(&result));
        assert!(error_message(&result).contains("does not save its password"), "{}", error_message(&result));
    }
    assert!(rig.seen.asked().is_empty());
    let saves = saving(&unique("saves-it"), uri, "postgresql", "development", VISIBLE);
    let result = rig.harness.call("update_connection", json!({"host": "nosave.example.test", "password": ROTATED})).await;
    let body = structured(&result);
    assert_eq!(body["connections"][0]["connection_id"], shown_id(&saves).as_str(), "{body}");
    assert_eq!(body["skipped"][0]["connection_id"], shown_id(&asks).as_str(), "{body}");
    assert_eq!(record_of(&asks.id), asks);
    assert_eq!(rig.secret(&asks.id), None);
    // The user name alone can be changed, and the flag stays off.
    structured(&rig.harness.call("update_connection", json!({"connection_id": shown_id(&asks), "user": "new"})).await);
    let after = record_of(&asks.id);
    assert!(!after.save_password && after.uri.starts_with("postgresql://new@"), "{after:?}");
}

#[tokio::test]
async fn a_change_too_large_to_be_reviewed_is_refused_before_it_is_asked() {
    let rig = approving().await;
    for at in 0..41 {
        saving(&unique(&format!("many-{at}")), "postgresql://app@many.example.test/shop", "postgresql", "development", VISIBLE);
    }
    let many = rig.harness.call("update_connection", json!({"host": "many.example.test", "password": ROTATED})).await;
    assert_eq!(code(&many), "agent.invalid_arguments", "{}", text(&many));
    assert!(error_message(&many).contains("more connections than one call changes (40)"), "{}", error_message(&many));
    // Fewer, with addresses that fill the question.
    let long = format!("postgresql://app@wide.example.test/shop?application_name={}", "a".repeat(300));
    for at in 0..25 {
        saving(&unique(&format!("wide-{at}")), &long, "postgresql", "development", VISIBLE);
    }
    let wide = rig.harness.call("update_connection", json!({"host": "wide.example.test", "password": ROTATED})).await;
    assert_eq!(code(&wide), "agent.invalid_arguments", "{}", text(&wide));
    assert!(error_message(&wide).contains("8000 characters") && error_message(&wide).contains("Narrow it with `port` or `kind`"), "{}", error_message(&wide));
    assert!(rig.seen.asked().is_empty());
    // Forty ordinary ones fit.
    for at in 0..40 {
        saving(&unique(&format!("forty-{at}")), "postgresql://app@forty.example.test/shop", "postgresql", "production", VISIBLE);
    }
    let forty = rig.harness.call("update_connection", json!({"host": "forty.example.test", "password": ROTATED})).await;
    assert_eq!(structured(&forty)["connections"].as_array().unwrap().len(), 40);
    assert!(rig.seen.asked()[0].0.contains("40 saved connections, 40 of them PRODUCTION,"), "{}", rig.seen.asked()[0].0);
}

#[tokio::test]
async fn a_record_that_cannot_be_saved_gets_its_old_password_back() {
    let rig = approving().await;
    let record = saving(&unique("stuck"), "postgresql://old@stuck.example.test/shop", "postgresql", "development", VISIBLE);
    rig.harness.fixture.keys.write(SecretKind::Database, &record.id, PASSWORD).unwrap();
    // The store takes the password, then the record cannot be written.
    let db = rusqlite::Connection::open(engine_storage::app_db::default_path()).unwrap();
    let trigger = format!("stuck_{}", std::process::id());
    db.execute_batch(&format!(
        "CREATE TRIGGER {trigger} BEFORE UPDATE ON saved_connections WHEN NEW.id = '{}' BEGIN SELECT RAISE(ABORT, 'refused by the test'); END",
        record.id
    ))
    .unwrap();
    let result = rig.harness.call("update_connection", json!({"connection_id": shown_id(&record), "user": "new", "password": ROTATED})).await;
    db.execute_batch(&format!("DROP TRIGGER {trigger}")).unwrap();
    assert_eq!(code(&result), "connections.store_failed", "{}", text(&result));
    assert!(error_message(&result).contains("nothing was changed"), "{}", error_message(&result));
    assert_eq!(record_of(&record.id), record);
    assert_eq!(rig.secret(&record.id).as_deref(), Some(PASSWORD), "the old password is back");
    assert!(!rig.everything(&result).contains("Zq81"));
}

#[tokio::test]
async fn a_connection_agents_cannot_use_tells_nothing_about_how_it_signs_in() {
    let rig = approving().await;
    let name = unique("hidden-nats");
    let hidden = saving(&name, "nats://hidden.example.test?auth=token", "nats", "development", "");
    let call = |args: Value| rig.harness.call("update_connection", args);
    // By host it answers as a host nothing goes to.
    let there = call(json!({"host": "hidden.example.test", "password": ROTATED})).await;
    let nowhere = call(json!({"host": "nothing.example.test", "password": ROTATED})).await;
    assert_eq!(error_message(&there), error_message(&nowhere));
    assert!(!error_message(&there).contains(&name));
    let by_id = call(json!({"connection_id": shown_id(&hidden), "password": ROTATED})).await;
    assert!(error_message(&by_id).contains("does not change it") && !error_message(&by_id).contains("token"), "{}", error_message(&by_id));
    assert!(rig.seen.asked().is_empty());
    // Beside one that is changed, the user reads why and the model does not.
    saving(&unique("hidden-beside"), "nats://app@hidden.example.test", "nats", "development", VISIBLE);
    let body = structured(&call(json!({"host": "hidden.example.test", "password": ROTATED})).await);
    let reason = body["skipped"][0]["reason"].as_str().unwrap();
    assert!(reason.contains("does not change it") && !reason.contains("token"), "{body}");
    assert!(rig.seen.asked()[0].0.contains("token"), "{}", rig.seen.asked()[0].0);
}

#[tokio::test]
async fn the_question_shows_the_port_the_tls_options_give() {
    let rig = approving().await;
    let record = saving(&unique("tls-port"), "clickhouse://app@tlsport.example.test?secure=true", "clickhouse", "development", VISIBLE);
    let result = rig.harness.call("update_connection", json!({"host": "tlsport.example.test", "port": 8443, "password": ROTATED})).await;
    assert_eq!(structured(&result)["connections"][0]["connection_id"], shown_id(&record).as_str());
    let question = rig.seen.asked()[0].0.clone();
    assert!(question.contains("server `tlsport.example.test:8443`"), "{question}");
}

#[tokio::test]
async fn an_update_by_host_reads_the_port_and_address_options_of_postgresql() {
    let rig = approving().await;
    let by_options = saving(&unique("pg-options"), "postgresql:///shop?user=app&host=pgopts.example.test&port=6432", "postgresql", "development", VISIBLE);
    let plain = saving(&unique("pg-plain"), "postgresql://app@pgopts.example.test/shop", "postgresql", "development", VISIBLE);
    let pinned = saving(&unique("pg-hostaddr"), "postgresql://app@pgopts.example.test/shop?hostaddr=10.77.0.9", "postgresql", "development", VISIBLE);
    for (args, record, shown) in [
        (json!({"host": "pgopts.example.test", "port": 6432}), &by_options, "server `pgopts.example.test:6432`"),
        (json!({"host": "pgopts.example.test", "port": 5432}), &plain, "server `pgopts.example.test:5432`"),
        (json!({"host": "10.77.0.9"}), &pinned, "server `10.77.0.9:5432`"),
    ] {
        let mut args = args;
        args["password"] = json!(ROTATED);
        let body = structured(&rig.harness.call("update_connection", args.clone()).await);
        let changed: Vec<&str> = body["connections"].as_array().unwrap().iter().map(|one| one["connection_id"].as_str().unwrap()).collect();
        assert_eq!(changed, [shown_id(record).as_str()], "{args}: {body}");
        // The name alone does not select the one that dials another address, and the answer says so.
        if record.id == plain.id {
            assert_eq!(body["skipped"][0]["connection_id"], shown_id(&pinned).as_str(), "{body}");
            assert!(body["skipped"][0]["reason"].as_str().unwrap().contains("it connects to 10.77.0.9"), "{body}");
        }
        let question = rig.seen.asked().last().unwrap().0.clone();
        assert!(question.contains(shown), "{args}: {question}");
    }
}

#[tokio::test]
async fn a_host_that_only_hidden_connections_go_to_answers_as_an_unknown_one() {
    let rig = approving().await;
    let name = unique("hidden-only");
    let hidden = saving(&name, "postgresql://app@only-hidden.example.test/shop", "postgresql", "development", "");
    let call = |args: Value| rig.harness.call("update_connection", args);
    let there = call(json!({"host": "only-hidden.example.test", "password": ROTATED})).await;
    let nowhere = call(json!({"host": "nothing-at-all.example.test", "password": ROTATED})).await;
    assert_eq!((code(&there), error_message(&there)), (code(&nowhere), error_message(&nowhere)));
    assert!(rig.seen.asked().is_empty());
    // By its id it is put to the user like any other.
    structured(&call(json!({"connection_id": shown_id(&hidden), "password": ROTATED})).await);
    assert_eq!(rig.secret(&hidden.id).as_deref(), Some(ROTATED));
    // Beside one the model may see, the host selects both.
    saving(&unique("hidden-and-seen"), "postgresql://app@only-hidden.example.test/shop", "postgresql", "development", VISIBLE);
    let both = structured(&call(json!({"host": "only-hidden.example.test", "password": ROTATED})).await);
    assert_eq!(both["connections"].as_array().unwrap().len(), 2, "{both}");
    // The user is told which of the two agents have no access to.
    let question = rig.seen.asked().last().unwrap().0.clone();
    let off: Vec<&str> = question.lines().filter(|line| line.contains("agent access off")).collect();
    assert!(off.len() == 1 && off[0].contains(&name), "{question}");
}

#[tokio::test]
async fn a_host_whose_only_visible_connection_is_skipped_asks_about_no_hidden_one() {
    let rig = approving().await;
    let hidden = saving(&unique("beside-hidden"), "nats://app@skipped-only.example.test", "nats", "development", "");
    let visible = unique("beside-token");
    saving(&visible, "nats://skipped-only.example.test?auth=token", "nats", "development", VISIBLE);
    let result = rig.harness.call("update_connection", json!({"host": "skipped-only.example.test", "password": ROTATED})).await;
    assert_eq!(code(&result), "agent.invalid_arguments", "{}", text(&result));
    let message = error_message(&result);
    assert!(message.contains(&visible) && message.contains("token") && !message.contains("beside-hidden"), "{message}");
    assert!(rig.seen.asked().is_empty());
    assert_eq!(rig.secret(&hidden.id), None);
}

#[tokio::test]
async fn a_refusal_for_size_does_not_count_hidden_connections() {
    let rig = approving().await;
    saving(&unique("seen-of-many"), "postgresql://app@crowd.example.test/shop", "postgresql", "development", VISIBLE);
    for at in 0..40 {
        saving(&unique(&format!("crowd-{at}")), "postgresql://app@crowd.example.test/shop", "postgresql", "development", "");
    }
    let result = rig.harness.call("update_connection", json!({"host": "crowd.example.test", "password": ROTATED})).await;
    assert_eq!(code(&result), "agent.invalid_arguments", "{}", text(&result));
    let message = error_message(&result);
    assert!(message.contains("too long to be reviewed") && !message.contains("(40)") && !message.contains("more connections"), "{message}");
    assert!(rig.seen.asked().is_empty());
}

#[tokio::test]
async fn with_changes_turned_off_a_saved_host_and_an_unknown_one_are_refused_alike() {
    let rig = rig(true, Ok(accepted(true)), false).await;
    let record = saving(&unique("switched-off"), "postgresql://app@switched-off.example.test/shop", "postgresql", "development", VISIBLE);
    let call = |args: Value| rig.harness.call("update_connection", args);
    let there = call(json!({"host": "switched-off.example.test", "password": ROTATED})).await;
    for args in [json!({"host": "nothing.example.test", "password": ROTATED}), json!({"connection_id": shown_id(&record), "password": ROTATED}), json!({"connection_id": "no-such-id", "password": ROTATED})] {
        let other = call(args).await;
        assert_eq!((code(&there), error_message(&there)), (code(&other), error_message(&other)));
    }
    assert_eq!(code(&there), "agent.write_refused");
    assert!(error_message(&there).contains("turned off in tablex"), "{}", error_message(&there));
    assert!(rig.seen.asked().is_empty());
}

#[tokio::test]
async fn changes_turned_off_while_the_question_is_open_change_nothing() {
    let (asker, mut desk) = Asker::manual(true);
    let app = FakeApp::listening();
    let fixture = Fixture::with_notify(Some(app.client()));
    fixture.set_mcp_writes(true);
    let harness = Harness::start_with(fixture, asker).await;
    let record = saving(&unique("off-meanwhile"), "postgresql://old@off-meanwhile.example.test/shop", "postgresql", "development", VISIBLE);
    let call = harness.start_call("update_connection", json!({"connection_id": shown_id(&record), "user": "new"})).await;
    let question = within("a question", desk.recv()).await.expect("the question arrives");
    harness.fixture.set_mcp_writes(false);
    question.accept(true);
    let result = unwrap_call(within("the call", call.await_response()).await.unwrap());
    assert_eq!(code(&result), "agent.write_refused", "{}", text(&result));
    assert!(error_message(&result).contains("turned off in tablex"), "{}", error_message(&result));
    assert_eq!(record_of(&record.id), record);
}

#[tokio::test]
async fn right_to_left_letters_of_a_gateway_or_a_remote_host_are_announced() {
    let rig = approving().await;
    for (gateway, remote) in [("\u{05d0}\u{05d1}.example.test", ""), ("bastion.example.test", "\u{05d2}\u{05d3}.internal")] {
        let record = tunnelled(&unique("rtl-route"), "postgresql://app@rtl.example.test/shop", gateway, remote, VISIBLE);
        structured(&rig.harness.call("update_connection", json!({"connection_id": shown_id(&record), "password": ROTATED})).await);
        let question = rig.seen.asked().last().unwrap().0.clone();
        assert!(question.contains("right-to-left letters"), "{gateway} {remote}: {question}");
    }
}

#[tokio::test]
async fn an_address_too_long_to_be_reviewed_by_id_does_not_suggest_narrowing() {
    let rig = approving().await;
    let long = format!("postgresql://app@longer.example.test/shop?application_name={}", "a".repeat(400));
    let record = saving(&unique("too-long"), &long, "postgresql", "development", VISIBLE);
    let result = rig.harness.call("update_connection", json!({"connection_id": shown_id(&record), "password": ROTATED})).await;
    assert_eq!(code(&result), "agent.invalid_arguments", "{}", text(&result));
    let message = error_message(&result);
    assert!(message.contains("too long to be reviewed") && message.contains("tablex app"), "{message}");
    for word in ["`port`", "`kind`", "`connection_id`", "smaller parts"] {
        assert!(!message.contains(word), "{word}: {message}");
    }
    assert!(rig.seen.asked().is_empty());
}

#[tokio::test]
async fn a_postgresql_address_the_driver_refuses_is_not_selected_by_host() {
    let rig = approving().await;
    let refused = saving(&unique("pg-refused"), "postgresql://app@refused.example.test/shop?port=6432", "postgresql", "development", VISIBLE);
    let call = |args: Value| rig.harness.call("update_connection", args);
    let alone = call(json!({"host": "refused.example.test", "password": ROTATED})).await;
    assert_eq!(code(&alone), "agent.invalid_arguments", "{}", text(&alone));
    assert!(error_message(&alone).contains("driver refuses its address") && error_message(&alone).contains("number of ports"), "{}", error_message(&alone));
    assert!(rig.seen.asked().is_empty());
    let taken = saving(&unique("pg-taken"), "postgresql://app@refused.example.test:6432/shop", "postgresql", "development", VISIBLE);
    let body = structured(&call(json!({"host": "refused.example.test", "port": 6432, "password": ROTATED})).await);
    assert_eq!(body["connections"][0]["connection_id"], shown_id(&taken).as_str(), "{body}");
    assert_eq!(body["skipped"][0]["connection_id"], shown_id(&refused).as_str(), "{body}");
    assert_eq!(rig.secret(&refused.id), None);
    // By its id it can be changed, and the question does not guess a server.
    structured(&call(json!({"connection_id": shown_id(&refused), "password": ROTATED})).await);
    let question = rig.seen.asked().last().unwrap().0.clone();
    assert!(question.contains("an address the database driver refuses") && !question.contains("server `"), "{question}");
}
