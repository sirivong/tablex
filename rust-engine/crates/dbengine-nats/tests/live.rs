//! Live tests: the release dylib is loaded through the real host loader and driven against real
//! NATS servers (dedicated test containers: the tests create and delete streams, buckets and
//! stores of their own, named `txlive_<pid>_<n>`, and never touch anything else).
//!
//! ```text
//! docker run -d --name tablex-live-nats-js -p 127.0.0.1:63000:4222 nats:2 -js
//! # without JetStream
//! docker run -d --name tablex-live-nats-core -p 127.0.0.1:63001:4222 nats:2
//! docker run -d --name tablex-live-nats-pass -p 127.0.0.1:63010:4222 nats:2 -js --user alice --pass s3cret
//! docker run -d --name tablex-live-nats-token -p 127.0.0.1:63011:4222 nats:2 -js --auth tok3n
//! # NKey: `nk -gen user -pubout` prints the seed and the public key; the server's authorization
//! # lists the public key, the seed is in TABLEX_TEST_NATS_NKEY_SEED
//! docker run -d --name tablex-live-nats-nkey -p 127.0.0.1:63012:4222 -v $DIR/nkey.conf:/nats.conf:ro nats:2 -c /nats.conf
//! # TLS: $DIR holds ca.pem, server.pem/.key (SAN localhost, 127.0.0.1), client.pem/.key
//! docker run -d --name tablex-live-nats-tls  -p 127.0.0.1:63020:4222 -v $DIR:/certs:ro nats:2 -c /certs/tls.conf
//! docker run -d --name tablex-live-nats-mtls -p 127.0.0.1:63021:4222 -v $DIR:/certs:ro nats:2 -c /certs/mtls.conf
//! # restricted accounts: $DIR/perm.conf is
//! #   port: 4222
//! #   jetstream { store_dir: "/tmp/js" }
//! #   authorization { users: [
//! #     { user: "admin", password: "admin" }
//! #     { user: "limited", password: "limited", permissions: {
//! #         publish: { allow: ["ok.>", "_INBOX.>"] }, subscribe: { allow: ["ok.>", "_INBOX.>"] } } }
//! #     { user: "quiet", password: "quiet", permissions: {
//! #         publish: { allow: ["ok.>"] }, subscribe: { allow: ["ok.>", "_INBOX.>"] } } }
//! #     { user: "reader", password: "reader", permissions: {
//! #         publish: { allow: ["$JS.API.>", "ok.>", "_INBOX.>"], deny: ["$JS.API.CONSUMER.CREATE.>"] },
//! #         subscribe: { allow: ["_INBOX.>"] } } }
//! #     # no inbox to subscribe to
//! #     { user: "deaf", password: "deaf", permissions: {
//! #         publish: { allow: ["ok.>", "_INBOX.>"] }, subscribe: { allow: ["ok.>"] } } }
//! #     # may write a store but not read a message of a stream
//! #     { user: "writer", password: "writer", permissions: {
//! #         publish: { allow: [">"], deny: ["$JS.API.STREAM.MSG.GET.>", "$JS.API.DIRECT.GET.>"] }, subscribe: { allow: [">"] } } }
//! #     { user: "nopass", password: "" }
//! #     { user: "mirrorer", password: "mirrorer", permissions: {
//! #         publish: { allow: [">"], deny: ["$JS.API.STREAM.INFO.KV_txlive_sealed"] }, subscribe: { allow: [">"] } } }
//! #     { user: "nodelete", password: "nodelete", permissions: {
//! #         publish: { allow: [">"], deny: ["$JS.API.CONSUMER.DELETE.>"] }, subscribe: { allow: [">"] } } }
//! #     { user: "nopurge", password: "nopurge", permissions: {
//! #         publish: { allow: [">"], deny: ["$JS.API.STREAM.PURGE.>"] }, subscribe: { allow: [">"] } } }
//! #   ] }
//! docker run -d --name tablex-live-nats-perm -p 127.0.0.1:63030:4222 -v $DIR:/certs:ro nats:2 -c /certs/perm.conf
//!
//! TABLEX_TEST_NATS_HOST=127.0.0.1 TABLEX_TEST_NATS_DIR=$DIR \
//!   cargo test -p dbengine-nats --test live -- --ignored --nocapture --test-threads=1
//! ```
//!
//! The SQL conformance suite is for drivers that speak SQL; this one checks the driver contract
//! (capabilities, connect, navigator, query kinds, mutations, cancel) the way the host uses it.

use arrow_array::cast::AsArray;
use arrow_array::types::{Int64Type, TimestampMicrosecondType};
use arrow_array::{Array, RecordBatch};
use engine_driver_api::{CancelRequest, DriverCapabilities, MutationRequest, NavigatorPage, OperationId, QueryPage, RowFields};
use engine_driver_host::{DriverHandle, DriverLoader, DriverSession, LoaderError};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

fn host() -> String {
    std::env::var("TABLEX_TEST_NATS_HOST").unwrap_or_else(|_| "127.0.0.1".into())
}

fn dir() -> PathBuf {
    PathBuf::from(std::env::var("TABLEX_TEST_NATS_DIR").expect("TABLEX_TEST_NATS_DIR: the folder with the certificates and nkey.seed (see the top of this file)"))
}

fn plain_uri() -> String {
    format!("nats://{}:63000", host())
}

fn driver_path() -> &'static PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let target_dir = std::env::temp_dir().join("tablex-nats-live-driver");
        let output = Command::new(env!("CARGO"))
            .arg("build")
            .arg("--manifest-path")
            .arg(&manifest)
            .env("CARGO_PROFILE_RELEASE_STRIP", "none")
            .args(["--release", "--target-dir"])
            .arg(&target_dir)
            .output()
            .expect("run cargo build");
        assert!(output.status.success(), "NATS driver build failed: {}", String::from_utf8_lossy(&output.stderr));
        let file = if cfg!(target_os = "macos") { "libdbengine_nats.dylib" } else { "libdbengine_nats.so" };
        target_dir.join("release").join(file)
    })
}

fn handle() -> Arc<DriverHandle> {
    DriverLoader.load(driver_path()).expect("load the driver")
}

#[track_caller]
fn rejected<T: std::fmt::Debug>(result: Result<T, LoaderError>) -> (String, String) {
    match result {
        Err(LoaderError::DriverRejected { code, message, .. }) => (code, message),
        other => panic!("expected a rejection, got {other:?}"),
    }
}

fn unique() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!("txlive_{}_{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))
}

fn rt() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap())
}

/// One session of the driver.
struct Live {
    handle: Arc<DriverHandle>,
    session: DriverSession,
}

impl Live {
    fn connect(uri: &str) -> Result<Self, LoaderError> {
        let handle = handle();
        let session = handle.connect(&json!({ "uri": uri }).to_string())?;
        Ok(Self { handle, session })
    }

    fn open(uri: &str) -> Self {
        Self::connect(uri).unwrap_or_else(|error| panic!("connect {uri}: {error}"))
    }

    fn query(&mut self, kind: &str, object: Option<&str>, payload: Value, limit: u64) -> Result<QueryPage, LoaderError> {
        let operation = self.session.begin_operation()?;
        let request = json!({"kind": kind, "operation_id": operation.id().0, "database": null, "object": object, "offset": 0, "limit": limit, "payload": payload});
        self.session.open_query(&request.to_string())
    }

    fn batch(&mut self, page: &QueryPage) -> RecordBatch {
        let lease = self.session.acquire_arrow_page(page.page_id, 0, page.row_count).expect("acquire the page");
        unsafe { lease.into_record_batch() }.expect("import the page").batch
    }

    fn rows(&mut self, kind: &str, object: Option<&str>, payload: Value, limit: u64) -> (QueryPage, RecordBatch) {
        let page = self.query(kind, object, payload, limit).unwrap_or_else(|error| panic!("{kind}: {error}"));
        let batch = self.batch(&page);
        (page, batch)
    }

    fn mutate(&mut self, kind: &str, object: Option<&str>, payload: Value) -> Result<u64, LoaderError> {
        let operation = self.session.begin_operation()?;
        self.session
            .mutate(&MutationRequest { operation_id: operation.id(), kind: kind.into(), database: None, object: object.map(str::to_owned), identity: json!({}), payload })
            .map(|result| result.affected_rows)
    }

    fn do_(&mut self, kind: &str, object: Option<&str>, payload: Value) -> u64 {
        self.mutate(kind, object, payload).unwrap_or_else(|error| panic!("{kind} {object:?}: {error}"))
    }

    fn nav(&mut self, parent: Option<&str>, payload: Value) -> NavigatorPage {
        let request = json!({"parent": parent, "database": null, "payload": payload, "cursor": null, "limit": 0});
        self.session.list_nav_nodes(&request.to_string()).expect("navigator")
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        let _ = self.session.disconnect();
    }
}

fn text(batch: &RecordBatch, column: &str, row: usize) -> Option<String> {
    let array = batch.column_by_name(column).unwrap_or_else(|| panic!("no column {column}: {:?}", batch.schema()));
    if array.is_null(row) {
        return None;
    }
    use arrow_schema::DataType::*;
    Some(match array.data_type() {
        Utf8 => array.as_string::<i32>().value(row).to_owned(),
        Int64 => array.as_primitive::<Int64Type>().value(row).to_string(),
        Timestamp(..) => array.as_primitive::<TimestampMicrosecondType>().value(row).to_string(),
        Boolean => array.as_boolean().value(row).to_string(),
        other => panic!("column {column} is {other:?}"),
    })
}

fn column(batch: &RecordBatch, name: &str) -> Vec<String> {
    (0..batch.num_rows()).map(|row| text(batch, name, row).unwrap_or_else(|| "<null>".into())).collect()
}

fn seqs(batch: &RecordBatch) -> Vec<u64> {
    column(batch, "seq").iter().map(|seq| seq.parse().unwrap()).collect()
}

fn capabilities(live: &Live) -> &DriverCapabilities {
    live.session.capabilities()
}

/// A stream with `subjects`, deleted when dropped.
struct Stream {
    name: String,
    uri: String,
}

impl Stream {
    /// A memory stream whose subjects are `<name>.>`.
    fn new(live: &mut Live) -> Self {
        let name = unique();
        live.do_("stream_create", Some(&name), json!({"config": {"subjects": [format!("{name}.>")], "storage": "memory"}}));
        Self { name, uri: plain_uri() }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if let Ok(mut live) = Live::connect(&self.uri) {
            let _ = live.mutate("stream_delete", Some(&self.name), json!({}));
        }
    }
}

fn publish(live: &mut Live, subject: &str, data: &str) {
    live.do_("publish", None, json!({"subject": subject, "data": data, "jetstream": true}));
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn the_driver_advertises_what_it_implements() {
    let live = Live::open(&plain_uri());
    let capabilities = capabilities(&live);
    assert_eq!(capabilities.driver, "nats");
    assert!(capabilities.has_token("query.nats") && capabilities.has_any_mutation());
    assert!(capabilities.supports_mutation_kind("publish") && capabilities.supports_mutation_kind("kv_put"));
    assert!(capabilities.features().iter().any(|f| f == "operation.cancel"));
    assert_eq!(capabilities.uri_schemes, ["nats"]);
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn every_way_to_authenticate_and_secure_the_connection() {
    let host = host();
    let certs = dir();
    let ca = certs.join("ca.pem");
    let seed = std::fs::read_to_string(certs.join("nkey.seed")).expect("nkey.seed").trim().to_owned();
    // No authentication, user and password, token, NKey.
    for uri in [
        plain_uri(),
        format!("nats://alice:s3cret@{host}:63010"),
        format!("nats://:tok3n@{host}:63011?auth=token"),
        format!("nats://:{seed}@{host}:63012?auth=nkey"),
        // A second server address that is not there: the first one answers.
        format!("nats://{host}:63000?servers=127.0.0.1:1"),
    ] {
        let mut live = Live::open(&uri);
        let (_, info) = live.rows("nats.info", None, json!({}), 0);
        assert!(column(&info, "name").contains(&"version".to_owned()), "{uri}");
    }
    // Wrong secrets are refused, in the words the host reads as an authentication failure.
    for uri in [
        format!("nats://alice:nope@{host}:63010"),
        format!("nats://{host}:63010"),
        format!("nats://:wrong@{host}:63011?auth=token"),
    ] {
        let (code, message) = rejected(Live::connect(&uri).map(|_| ()));
        assert!(code.contains("auth") || message.to_lowercase().contains("authorization"), "{uri}: {code} {message}");
    }
    // TLS: a CA that signed the server, the same server with no CA given, skipping verification.
    let tls = format!("nats://{host}:63020?tls=true");
    Live::open(&format!("{tls}&ca_cert={}", ca.display()));
    Live::open(&format!("{tls}&tls_verify=false"));
    assert!(Live::connect(&tls).is_err(), "an unknown CA is refused");
    assert!(Live::connect(&format!("nats://{host}:63020")).is_err(), "a server that requires TLS is not reached without it");
    // Mutual TLS: the client certificate, and refused without it.
    let mutual = format!("nats://{host}:63021?tls=true&ca_cert={}", ca.display());
    Live::open(&format!("{mutual}&client_cert={}&client_key={}", certs.join("client.pem").display(), certs.join("client.key").display()));
    Live::open(&format!("nats://{host}:63021?tls=true&tls_verify=false&client_cert={}&client_key={}", certs.join("client.pem").display(), certs.join("client.key").display()));
    assert!(Live::connect(&mutual).is_err(), "a server that verifies clients refuses one with no certificate");
    // A missing file is a bad request, not a hang.
    let (code, _) = rejected(Live::connect(&format!("{tls}&ca_cert=/nonexistent/ca.pem")).map(|_| ()));
    assert_eq!(code, "connect.bad_request");
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn the_server_info_reports_the_server_and_jetstream() {
    let mut live = Live::open(&plain_uri());
    let (_, batch) = live.rows("nats.info", None, json!({}), 0);
    let section = column(&batch, "section");
    let name = column(&batch, "name");
    let value = column(&batch, "value");
    let get = |wanted: &str| value[name.iter().position(|n| n == wanted).unwrap_or_else(|| panic!("no {wanted}"))].clone();
    assert!(get("version").starts_with('2'), "{}", get("version"));
    assert!(!get("server_id").is_empty() && !get("server_name").is_empty());
    assert_eq!(get("enabled"), "true");
    assert!(section.iter().any(|s| s == "jetstream"));
    assert!(name.contains(&"max_storage".to_owned()) && name.contains(&"streams".to_owned()));
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn the_navigator_lists_streams_buckets_and_stores_apart() {
    let mut live = Live::open(&plain_uri());
    let stream = Stream::new(&mut live);
    let bucket = unique();
    let store = unique();
    live.do_("kv_create_bucket", Some(&bucket), json!({"config": {"history": 3}}));
    live.do_("object_create_store", Some(&store), json!({"config": {"storage": "memory"}}));
    publish(&mut live, &format!("{}.a", stream.name), "x");
    let root = live.nav(None, Value::Null);
    let ids: Vec<&str> = root.nodes.iter().map(|node| node.id.as_str()).collect();
    assert_eq!(ids, ["group:streams", "group:kv", "group:objects", "group:server"]);
    let streams = live.nav(Some("group:streams"), json!({"group": "streams"}));
    assert!(streams.nodes.iter().any(|node| node.label == stream.name && node.kind == "nats_stream"));
    assert!(streams.nodes.iter().all(|node| !node.label.starts_with("KV_") && !node.label.starts_with("OBJ_")));
    let kv = live.nav(Some("group:kv"), json!({"group": "kv"}));
    let node = kv.nodes.iter().find(|node| node.label == bucket).expect("the bucket");
    assert_eq!((node.kind.as_str(), node.payload["name"].as_str()), ("nats_kv", Some(bucket.as_str())));
    let objects = live.nav(Some("group:objects"), json!({"group": "objects"}));
    assert!(objects.nodes.iter().any(|node| node.label == store && node.kind == "nats_objects"));
    live.do_("kv_delete_bucket", Some(&bucket), json!({}));
    live.do_("object_delete_store", Some(&store), json!({}));
    let after = live.nav(Some("group:kv"), json!({"group": "kv"}));
    assert!(after.nodes.iter().all(|node| node.label != bucket));
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_stream_is_created_described_edited_purged_and_deleted() {
    let mut live = Live::open(&plain_uri());
    let name = unique();
    let subject = format!("{name}.>");
    live.do_("stream_create", Some(&name), json!({"config": {"subjects": [subject], "storage": "memory", "max_msgs": 100, "description": "first"}}));
    let (_, info) = live.rows("nats.stream_info", Some(&name), json!({}), 0);
    let names = column(&info, "name");
    let values = column(&info, "value");
    let of = |wanted: &str| values[names.iter().position(|n| n == wanted).unwrap()].clone();
    assert_eq!(of("description"), "first");
    assert_eq!(of("max_msgs"), "100");
    assert_eq!(of("storage"), "memory");
    // The last row is the configuration as the server takes it back.
    let json_row = names.iter().position(|n| n == "config").and_then(|_| column(&info, "section").iter().position(|s| s == "json")).expect("json row");
    let mut config: Value = serde_json::from_str(&values[json_row]).unwrap();
    assert_eq!(config["name"], name.as_str());
    config["description"] = json!("second");
    config["max_msgs"] = json!(50);
    live.do_("stream_update", Some(&name), json!({"config": config}));
    let (_, info) = live.rows("nats.stream_info", Some(&name), json!({}), 0);
    assert!(column(&info, "value").contains(&"second".to_owned()));
    // Messages: purge one subject, delete one message, then the rest.
    for n in 0..4 {
        publish(&mut live, &format!("{name}.a"), &format!("a{n}"));
        publish(&mut live, &format!("{name}.b"), &format!("b{n}"));
    }
    assert_eq!(live.do_("stream_purge", Some(&name), json!({"subject": format!("{name}.a")})), 4);
    let (_, left) = live.rows("nats.messages", Some(&name), json!({"start": "first"}), 0);
    assert_eq!(column(&left, "subject"), vec![format!("{name}.b"); 4]);
    let first = seqs(&left)[0];
    assert_eq!(live.do_("stream_delete_message", Some(&name), json!({"seq": first})), 1);
    let (_, left) = live.rows("nats.messages", Some(&name), json!({"start": "first"}), 0);
    assert_eq!(left.num_rows(), 3);
    assert_eq!(live.do_("stream_purge", Some(&name), json!({})), 3);
    let (page, none) = live.rows("nats.messages", Some(&name), json!({}), 0);
    assert_eq!((none.num_rows(), page.total_count), (0, Some(0)));
    // Invalid names never reach another API call.
    let (code, _) = rejected(live.query("nats.stream_info", Some("a.b"), json!({}), 0));
    assert_eq!(code, "query.bad_request");
    let (code, _) = rejected(live.mutate("stream_delete", Some("*"), json!({})).map(|_| ()));
    assert_eq!(code, "mutation.bad_request");
    live.do_("stream_delete", Some(&name), json!({}));
    let (code, _) = rejected(live.query("nats.stream_info", Some(&name), json!({}), 0));
    assert_eq!(code, "query.not_found");
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn browsing_reads_pages_in_every_start_mode_and_leaves_no_consumer() {
    let mut live = Live::open(&plain_uri());
    let stream = Stream::new(&mut live);
    let prefix = stream.name.clone();
    let started = Instant::now();
    for n in 1..=30 {
        let kind = if n % 3 == 0 { "c" } else if n % 2 == 0 { "b" } else { "a" };
        live.do_("publish", None, json!({"subject": format!("{prefix}.{kind}"), "data": if n == 7 { r#"{"n":7,"ok":true}"#.to_owned() } else { format!("m{n}") }, "headers": {"X-N": n.to_string()}, "jetstream": true}));
    }
    eprintln!("30 publishes: {:?}", started.elapsed());
    // The default page is the newest, oldest first.
    let (page, newest) = live.rows("nats.messages", Some(&stream.name), json!({}), 10);
    assert_eq!(seqs(&newest), (21..=30).collect::<Vec<_>>());
    assert!(page.flags.truncated, "older messages exist");
    assert_eq!(page.total_count, Some(30));
    // The page before it.
    let (page, older) = live.rows("nats.messages", Some(&stream.name), json!({"start": "last", "before_seq": 21}), 10);
    assert_eq!(seqs(&older), (11..=20).collect::<Vec<_>>());
    assert!(page.flags.truncated);
    let (page, oldest) = live.rows("nats.messages", Some(&stream.name), json!({"start": "last", "before_seq": 11}), 10);
    assert_eq!(seqs(&oldest), (1..=10).collect::<Vec<_>>());
    assert!(!page.flags.truncated, "nothing is older");
    // From the first, from a sequence, with a limit above the stream.
    let (page, first) = live.rows("nats.messages", Some(&stream.name), json!({"start": "first"}), 5);
    assert_eq!(seqs(&first), vec![1, 2, 3, 4, 5]);
    assert!(page.flags.truncated);
    let (page, from) = live.rows("nats.messages", Some(&stream.name), json!({"start": "seq", "seq": 28}), 10);
    assert_eq!(seqs(&from), vec![28, 29, 30]);
    assert!(!page.flags.truncated);
    // A subject filter, in both directions, with wildcards.
    let (_, only_c) = live.rows("nats.messages", Some(&stream.name), json!({"start": "first", "subject": format!("{prefix}.c")}), 100);
    assert_eq!(seqs(&only_c), vec![3, 6, 9, 12, 15, 18, 21, 24, 27, 30]);
    let (page, last_c) = live.rows("nats.messages", Some(&stream.name), json!({"start": "last", "subject": format!("{prefix}.c")}), 3);
    assert_eq!(seqs(&last_c), vec![24, 27, 30]);
    assert!(page.flags.truncated);
    let (_, wild) = live.rows("nats.messages", Some(&stream.name), json!({"start": "first", "subject": format!("{prefix}.*")}), 100);
    assert_eq!(wild.num_rows(), 30);
    // Time: after all messages nothing; from the epoch everything.
    let (_, none) = live.rows("nats.messages", Some(&stream.name), json!({"start": "time", "time": "2999-01-01T00:00:00Z"}), 100);
    assert_eq!(none.num_rows(), 0);
    let (_, all) = live.rows("nats.messages", Some(&stream.name), json!({"start": "time", "time": 0}), 100);
    assert_eq!(all.num_rows(), 30);
    // Cells: JSON text as sent, the headers, the sizes, and the subject.
    let row = seqs(&all).iter().position(|seq| *seq == 7).unwrap();
    assert_eq!(text(&all, "format", row).as_deref(), Some("json"));
    assert_eq!(text(&all, "data", row).as_deref(), Some(r#"{"n":7,"ok":true}"#));
    assert_eq!(text(&all, "headers", row).as_deref(), Some(r#"{"X-N":"7"}"#));
    assert_eq!(text(&all, "subject", row), Some(format!("{prefix}.a")));
    assert_eq!(text(&all, "format", 0).as_deref(), Some("text"));
    // A limit larger than the stream, and a sequence beyond it.
    let (page, big) = live.rows("nats.messages", Some(&stream.name), json!({"start": "last"}), 1000);
    assert_eq!((big.num_rows(), page.flags.truncated), (30, false));
    let (_, beyond) = live.rows("nats.messages", Some(&stream.name), json!({"start": "seq", "seq": 500}), 10);
    assert_eq!(beyond.num_rows(), 0);
    // Bad requests.
    assert_eq!(rejected(live.query("nats.messages", Some(&stream.name), json!({"start": "sideways"}), 1)).0, "query.bad_request");
    assert_eq!(rejected(live.query("nats.messages", Some(&stream.name), json!({"start": "time", "time": "yesterday"}), 1)).0, "query.bad_request");
    assert_eq!(rejected(live.query("nats.messages", Some("nope_missing_stream"), json!({}), 1)).0, "query.not_found");
    // Row details: the identity of a message.
    let page = live.query("nats.messages", Some(&stream.name), json!({"start": "first"}), 3).unwrap();
    let fields: RowFields = live.session.inspect_row(page.page_id, 1).unwrap();
    assert_eq!(fields.mutation_identity, json!({"stream": stream.name, "seq": "2"}));
    // Browsing created no consumer, and none of ours is left behind.
    let (_, consumers) = live.rows("nats.consumers", Some(&stream.name), json!({}), 0);
    assert_eq!(consumers.num_rows(), 0);
    let (_, info) = live.rows("nats.stream_info", Some(&stream.name), json!({}), 0);
    let names = column(&info, "name");
    assert_eq!(column(&info, "value")[names.iter().position(|n| n == "consumer_count").unwrap()], "0");
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn consumers_are_created_listed_and_deleted() {
    let mut live = Live::open(&plain_uri());
    let stream = Stream::new(&mut live);
    live.do_("consumer_create", Some(&stream.name), json!({"config": {"durable_name": "workers", "ack_policy": "explicit", "filter_subject": ">" , "deliver_policy": "all"}}));
    live.do_("consumer_create", Some(&stream.name), json!({"config": {"name": "ephemeral_view", "ack_policy": "none", "inactive_threshold": 60_000_000_000i64}}));
    let (_, consumers) = live.rows("nats.consumers", Some(&stream.name), json!({}), 0);
    let mut names = column(&consumers, "name");
    names.sort();
    assert_eq!(names, ["ephemeral_view", "workers"]);
    let at = column(&consumers, "name").iter().position(|n| n == "workers").unwrap();
    assert_eq!(text(&consumers, "durable", at).as_deref(), Some("true"));
    assert_eq!(text(&consumers, "type", at).as_deref(), Some("pull"));
    assert_eq!(text(&consumers, "ack_policy", at).as_deref(), Some("explicit"));
    assert_eq!(live.do_("consumer_delete", Some(&stream.name), json!({"name": "workers"})), 1);
    let (_, consumers) = live.rows("nats.consumers", Some(&stream.name), json!({}), 0);
    assert_eq!(column(&consumers, "name"), ["ephemeral_view"]);
    let (code, _) = rejected(live.mutate("consumer_delete", Some(&stream.name), json!({"name": "workers"})).map(|_| ()));
    assert_eq!(code, "mutation.not_found");
    let (code, _) = rejected(live.mutate("consumer_delete", Some(&stream.name), json!({"name": "a.b"})).map(|_| ()));
    assert_eq!(code, "mutation.bad_request");
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_key_value_bucket_keeps_keys_revisions_and_history() {
    let mut live = Live::open(&plain_uri());
    let bucket = unique();
    live.do_("kv_create_bucket", Some(&bucket), json!({"config": {"history": 5, "description": "live test"}}));
    live.do_("kv_put", Some(&bucket), json!({"key": "app.name", "data": "first"}));
    live.do_("kv_put", Some(&bucket), json!({"key": "app.name", "data": "second"}));
    live.do_("kv_put", Some(&bucket), json!({"key": "app.json", "data": r#"{"a":[1,2]}"#}));
    live.do_("kv_put", Some(&bucket), json!({"key": "other", "data_base64": "//4A"}));
    live.do_("kv_put", Some(&bucket), json!({"key": "gone", "data": "x"}));
    live.do_("kv_delete", Some(&bucket), json!({"key": "gone"}));
    live.do_("kv_put", Some(&bucket), json!({"key": "purged", "data": "x"}));
    live.do_("kv_purge", Some(&bucket), json!({"key": "purged"}));
    let (page, keys) = live.rows("nats.kv_keys", Some(&bucket), json!({}), 0);
    let by_key: std::collections::BTreeMap<_, _> = column(&keys, "key").into_iter().enumerate().map(|(row, key)| (key, row)).collect();
    assert_eq!(by_key.keys().map(String::as_str).collect::<Vec<_>>(), ["app.json", "app.name", "other"], "deleted and purged keys are hidden");
    let row = by_key["app.name"];
    assert_eq!(text(&keys, "value", row).as_deref(), Some("second"));
    assert_eq!(text(&keys, "operation", row).as_deref(), Some("PUT"));
    assert_eq!(text(&keys, "format", by_key["app.json"]).as_deref(), Some("json"));
    assert_eq!(text(&keys, "format", by_key["other"]).as_deref(), Some("base64"));
    assert_eq!(text(&keys, "value", by_key["other"]).as_deref(), Some("//4A"));
    // Row details: the key's identity and an editable value.
    let at = by_key["app.name"] as u64;
    let fields: RowFields = live.session.inspect_row(page.page_id, at).unwrap();
    assert_eq!(fields.mutation_identity["bucket"], bucket.as_str());
    assert_eq!(fields.mutation_identity["key"], "app.name");
    assert!(fields.fields.iter().any(|field| field.name == "value" && field.editable));
    assert!(fields.fields.iter().all(|field| field.name == "value" || !field.editable));
    // A pattern, and the deleted keys when asked for.
    let (_, app) = live.rows("nats.kv_keys", Some(&bucket), json!({"filter": "app.*"}), 0);
    assert_eq!(app.num_rows(), 2);
    let (_, everything) = live.rows("nats.kv_keys", Some(&bucket), json!({"include_deleted": true}), 0);
    let ops: std::collections::BTreeMap<_, _> = column(&everything, "key").into_iter().zip(column(&everything, "operation")).collect();
    assert_eq!((ops["gone"].as_str(), ops["purged"].as_str()), ("DEL", "PURGE"));
    // History: every revision, oldest first.
    let (_, history) = live.rows("nats.kv_history", Some(&bucket), json!({"key": "app.name"}), 0);
    assert_eq!(column(&history, "value"), ["first", "second"]);
    let revisions: Vec<u64> = column(&history, "revision").iter().map(|r| r.parse().unwrap()).collect();
    assert!(revisions[0] < revisions[1]);
    // An edit that says which revision it read goes through only if the key still has it.
    live.do_("kv_put", Some(&bucket), json!({"key": "app.name", "data": "third", "revision": revisions[1]}));
    let (code, _) = rejected(live.mutate("kv_put", Some(&bucket), json!({"key": "app.name", "data": "stale", "revision": revisions[1]})).map(|_| ()));
    assert_eq!(code, "mutation.bad_request");
    let (_, history) = live.rows("nats.kv_history", Some(&bucket), json!({"key": "app.name"}), 0);
    assert_eq!(column(&history, "value"), ["first", "second", "third"]);
    // Bad keys and buckets.
    assert_eq!(rejected(live.mutate("kv_put", Some(&bucket), json!({"key": "a b", "data": "x"})).map(|_| ())).0, "mutation.bad_request");
    assert_eq!(rejected(live.mutate("kv_put", Some("nope_missing_bucket"), json!({"key": "a", "data": "x"})).map(|_| ())).0, "mutation.bad_request");
    assert_eq!(rejected(live.query("nats.kv_keys", Some("nope_missing_bucket"), json!({}), 0)).0, "query.not_found");
    live.do_("kv_delete_bucket", Some(&bucket), json!({}));
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn an_object_store_uploads_lists_downloads_and_deletes() {
    let mut live = Live::open(&plain_uri());
    let store = unique();
    live.do_("object_create_store", Some(&store), json!({"config": {"storage": "memory", "description": "live test"}}));
    let folder = std::env::temp_dir().join(format!("tablex-nats-live-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    // Larger than a chunk (128 KiB) and not a multiple of it, with every byte value in it.
    let bytes: Vec<u8> = (0..300_000u32).map(|n| (n.wrapping_mul(31) % 251) as u8).collect();
    let source = folder.join("blob.bin");
    std::fs::write(&source, &bytes).unwrap();
    live.do_("object_put", Some(&store), json!({"name": "dir/blob.bin", "source": source.to_string_lossy(), "description": "a blob"}));
    let (_, list) = live.rows("nats.objects", Some(&store), json!({}), 0);
    assert_eq!(column(&list, "name"), ["dir/blob.bin"]);
    assert_eq!(column(&list, "size"), ["300000"]);
    assert_eq!(column(&list, "chunks"), ["3"]);
    assert_eq!(text(&list, "description", 0).as_deref(), Some("a blob"));
    assert!(text(&list, "digest", 0).unwrap().starts_with("SHA-256="));
    // Download: the same bytes, replacing a file that was there, with no part file left.
    let destination = folder.join("copy.bin");
    std::fs::write(&destination, b"old").unwrap();
    let (_, done) = live.rows("nats.object_get", Some(&store), json!({"name": "dir/blob.bin", "destination": destination.to_string_lossy()}), 0);
    assert_eq!(column(&done, "bytes"), ["300000"]);
    assert_eq!(std::fs::read(&destination).unwrap(), bytes);
    let leftovers: Vec<_> = std::fs::read_dir(&folder).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert!(!leftovers.iter().any(|name| name.contains("tablex-part")), "{leftovers:?}");
    // A link planted at the name a download used to write through is left alone, and so is what it points at.
    #[cfg(unix)]
    {
        let victim = folder.join("victim");
        std::fs::write(&victim, "kept").unwrap();
        std::os::unix::fs::symlink(&victim, folder.join(".planted.bin.tablex-part")).unwrap();
        let planted = folder.join("planted.bin");
        live.rows("nats.object_get", Some(&store), json!({"name": "dir/blob.bin", "destination": planted.to_string_lossy()}), 0);
        assert_eq!(std::fs::read(&planted).unwrap(), bytes);
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "kept");
        std::fs::remove_file(folder.join(".planted.bin.tablex-part")).unwrap();
    }
    // A missing object fails and writes nothing.
    let missing = folder.join("missing.bin");
    let (code, _) = rejected(live.query("nats.object_get", Some(&store), json!({"name": "nope", "destination": missing.to_string_lossy()}), 0));
    assert_eq!(code, "query.not_found");
    assert!(!missing.exists());
    assert_eq!(rejected(live.mutate("object_put", Some(&store), json!({"name": "x", "source": "/nonexistent/file"})).map(|_| ())).0, "mutation.bad_request");
    live.do_("object_delete", Some(&store), json!({"name": "dir/blob.bin"}));
    let (_, list) = live.rows("nats.objects", Some(&store), json!({}), 0);
    assert_eq!(list.num_rows(), 0, "a deleted object is not listed");
    live.do_("object_delete_store", Some(&store), json!({}));
    std::fs::remove_dir_all(&folder).ok();
}

/// Answers `subject` with `reply` until the test ends.
fn responder(subject: String, reply: &'static str) {
    rt().spawn(async move {
        let client = async_nats::connect(format!("{}:63000", host())).await.unwrap();
        let mut subscription = client.subscribe(subject).await.unwrap();
        use futures_util::StreamExt;
        while let Some(message) = subscription.next().await {
            if let Some(to) = message.reply {
                let mut headers = async_nats::HeaderMap::new();
                headers.insert("X-Echo", String::from_utf8_lossy(&message.payload).as_ref());
                client.publish_with_headers(to, headers, reply.into()).await.unwrap();
            }
        }
    });
    std::thread::sleep(Duration::from_millis(300));
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_request_gets_its_reply_and_the_errors_say_why() {
    let mut live = Live::open(&plain_uri());
    let subject = format!("{}.svc", unique());
    responder(subject.clone(), r#"{"pong":true}"#);
    let (_, reply) = live.rows("nats.request", None, json!({"subject": subject, "data": "ping", "headers": {"A": "1"}}), 0);
    assert_eq!(text(&reply, "data", 0).as_deref(), Some(r#"{"pong":true}"#));
    assert_eq!(text(&reply, "format", 0).as_deref(), Some("json"));
    assert_eq!(text(&reply, "headers", 0).as_deref(), Some(r#"{"X-Echo":"ping"}"#));
    // Nothing listens: no responders. A subscriber that never answers: a timeout.
    let nobody = format!("{}.nobody", unique());
    assert_eq!(rejected(live.query("nats.request", None, json!({"subject": nobody, "data": ""}), 0)).0, "query.no_responders");
    let silent = format!("{}.silent", unique());
    let silent_client = rt().block_on(async_nats::connect(format!("{}:63000", host()))).unwrap();
    let _silent_subscription = rt().block_on(silent_client.subscribe(silent.clone())).unwrap();
    rt().block_on(silent_client.flush()).unwrap();
    let started = Instant::now();
    let (code, _) = rejected(live.query("nats.request", None, json!({"subject": silent, "data": "", "timeout_ms": 300}), 0));
    assert_eq!(code, "operation.timeout");
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    // A wildcard is not a place to send to.
    assert_eq!(rejected(live.query("nats.request", None, json!({"subject": "a.*", "data": ""}), 0)).0, "query.bad_request");
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_request_can_be_cancelled_while_it_waits() {
    let mut live = Live::open(&plain_uri());
    let silent = format!("{}.silent", unique());
    let client = rt().block_on(async_nats::connect(format!("{}:63000", host()))).unwrap();
    let _subscription = rt().block_on(client.subscribe(silent.clone())).unwrap();
    rt().block_on(client.flush()).unwrap();
    let operation = live.session.begin_operation().unwrap();
    let id: OperationId = operation.id();
    let request = json!({"kind": "nats.request", "operation_id": id.0, "database": null, "object": null, "offset": 0, "limit": 0, "payload": {"subject": silent, "data": "", "timeout_ms": 30_000}});
    let runner = live.session.query_runner().unwrap();
    let thread = std::thread::spawn(move || runner.open_query(&request.to_string()));
    std::thread::sleep(Duration::from_millis(700));
    let started = Instant::now();
    live.handle.cancel_operation(live.session.connection_id(), &CancelRequest { operation_id: id }).expect("cancel");
    let (code, _) = rejected(thread.join().unwrap());
    assert_eq!(code, "query.cancelled");
    assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
    drop(operation);
    // The connection is usable afterwards.
    let (_, info) = live.rows("nats.info", None, json!({}), 0);
    assert!(info.num_rows() > 5);
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_subscription_streams_messages_through_the_poll() {
    let mut subscriber = Live::open(&plain_uri());
    let mut publisher = Live::open(&plain_uri());
    let base = unique();
    // An empty poll waits for the time it was given and returns nothing.
    let started = Instant::now();
    let (_, empty) = subscriber.rows("nats.subscribe", None, json!({"wait_ms": 200}), 0);
    assert_eq!(empty.num_rows(), 0);
    assert!(started.elapsed() < Duration::from_secs(2));
    // Subscribe with a wildcard and a queue group; the first poll has the subscription in place.
    let (_, _) = subscriber.rows("nats.subscribe", None, json!({"subscribe": [format!("{base}.*"), {"subject": format!("{base}.q"), "queue": "workers"}], "wait_ms": 100}), 0);
    for n in 0..5 {
        publisher.do_("publish", None, json!({"subject": format!("{base}.x"), "data": format!("m{n}"), "headers": {"H": "v"}}));
    }
    publisher.do_("publish", None, json!({"subject": format!("{base}.x"), "data_base64": "//4A"}));
    let deadline = Instant::now() + Duration::from_secs(15);
    let (_, mut got) = subscriber.rows("nats.subscribe", None, json!({"wait_ms": 1000}), 0);
    while got.num_rows() == 0 && Instant::now() < deadline {
        got = subscriber.rows("nats.subscribe", None, json!({"wait_ms": 1000}), 0).1;
    }
    // Later polls take what the first did not (a busy machine splits the messages differently from run to run).
    let mut data = column(&got, "data");
    while data.len() < 6 && Instant::now() < deadline {
        let (_, more) = subscriber.rows("nats.subscribe", None, json!({"wait_ms": 300}), 0);
        data.extend(column(&more, "data"));
    }
    assert_eq!(data, ["m0", "m1", "m2", "m3", "m4", "//4A"]);
    assert_eq!(column(&got, "pattern")[0], format!("{base}.*"));
    assert_eq!(text(&got, "headers", 0).as_deref(), Some(r#"{"H":"v"}"#));
    assert_eq!(text(&got, "dropped", 0).as_deref(), Some("0"));
    let seqs: Vec<i64> = column(&got, "seq").iter().map(|s| s.parse().unwrap()).collect();
    assert!(seqs.windows(2).all(|pair| pair[1] == pair[0] + 1), "{seqs:?}");
    // A message to the queue subject arrives twice? Once: the wildcard and the queue group are two subscriptions.
    publisher.do_("publish", None, json!({"subject": format!("{base}.q"), "data": "queued"}));
    let (_, both) = subscriber.rows("nats.subscribe", None, json!({"wait_ms": 1000}), 0);
    let (_, rest) = subscriber.rows("nats.subscribe", None, json!({"wait_ms": 200}), 0);
    assert_eq!(both.num_rows() + rest.num_rows(), 2);
    // Unsubscribing the wildcard stops it.
    subscriber.rows("nats.subscribe", None, json!({"unsubscribe": [format!("{base}.*")], "wait_ms": 100}), 0);
    publisher.do_("publish", None, json!({"subject": format!("{base}.x"), "data": "after"}));
    let (_, none) = subscriber.rows("nats.subscribe", None, json!({"wait_ms": 400}), 0);
    assert_eq!(none.num_rows(), 0);
    // A bad subject is refused.
    assert_eq!(rejected(subscriber.query("nats.subscribe", None, json!({"subscribe": ["a.>.b"]}), 0)).0, "query.bad_request");
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_full_buffer_drops_the_oldest_and_says_so() {
    let mut subscriber = Live::open(&plain_uri());
    let subject = format!("{}.flood", unique());
    subscriber.rows("nats.subscribe", None, json!({"subscribe": [subject], "wait_ms": 100}), 0);
    // 12 000 messages of 2 KiB: past the 10 000-message cap.
    let payload = "x".repeat(2048);
    let client = rt().block_on(async_nats::connect(format!("{}:63000", host()))).unwrap();
    rt().block_on(async {
        for _ in 0..12_000 {
            client.publish(subject.clone(), payload.clone().into()).await.unwrap();
        }
        client.flush().await.unwrap();
    });
    std::thread::sleep(Duration::from_millis(1500));
    let mut total = 0;
    let mut dropped = 0;
    let mut first_seq = None;
    for _ in 0..30 {
        let (_, page) = subscriber.rows("nats.subscribe", None, json!({"wait_ms": 100}), 1000);
        if page.num_rows() == 0 {
            break;
        }
        first_seq.get_or_insert_with(|| text(&page, "seq", 0).unwrap().parse::<i64>().unwrap());
        dropped = text(&page, "dropped", 0).unwrap().parse::<i64>().unwrap();
        total += page.num_rows();
    }
    assert!(total <= 10_000, "{total}");
    assert!(dropped > 0 && first_seq.unwrap() > 1, "dropped {dropped}, first seq {first_seq:?}");
    assert_eq!(total as i64 + dropped, 12_000);
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_server_without_jetstream_still_lists_the_server() {
    let mut live = Live::open(&format!("nats://{}:63001", host()));
    let (_, info) = live.rows("nats.info", None, json!({}), 0);
    assert!(info.num_rows() > 10);
    let names = column(&info, "name");
    assert_eq!(column(&info, "value")[names.iter().position(|n| n == "enabled").unwrap()], "false");
    let root = live.nav(None, Value::Null);
    assert_eq!(root.nodes.iter().map(|node| node.id.as_str()).collect::<Vec<_>>(), ["group:server"]);
    assert_eq!(rejected(live.query("nats.streams", None, json!({}), 0)).0, "query.not_found");
    assert_eq!(live.do_("publish", None, json!({"subject": "a.b", "data": "x"})), 1);
    let unsupported = rejected(live.query("nats.bogus", None, json!({}), 0));
    assert_eq!(unsupported.0, "query.unsupported");
    // A kind the driver does not advertise never reaches it: the host refuses.
    assert!(matches!(live.mutate("bogus", None, json!({})), Err(LoaderError::UnsupportedFeature { .. })));
}

/// A memory stream of `count` messages of 64 bytes on `<name>.a`, `.b`, `.c` in turn, published without waiting for acknowledgements.
fn big_stream(live: &mut Live, count: u64) -> Stream {
    let stream = Stream::new(live);
    let name = stream.name.clone();
    rt().block_on(async {
        let client = async_nats::connect(format!("{}:63000", host())).await.unwrap();
        let body = bytes::Bytes::from(vec![b'x'; 64]);
        for n in 0..count {
            let kind = ["a", "b", "c"][(n % 3) as usize];
            client.publish(format!("{name}.{kind}"), body.clone()).await.unwrap();
        }
        client.flush().await.unwrap();
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let (_, info) = live.rows("nats.stream_info", Some(&stream.name), json!({}), 0);
        let names = column(&info, "name");
        let messages = column(&info, "value")[names.iter().position(|n| n == "messages").unwrap()].parse::<u64>().unwrap();
        if messages == count {
            return stream;
        }
        assert!(Instant::now() < deadline, "the stream holds {messages} of {count}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_deep_page_of_a_big_stream_costs_the_page_and_not_the_stream() {
    let mut live = Live::open(&plain_uri());
    let stream = big_stream(&mut live, 30_000);
    for (payload, wanted) in [
        (json!({"start": "last"}), (29_981..=30_000).collect::<Vec<u64>>()),
        (json!({"start": "last", "before_seq": 15_001}), (14_981..=15_000).collect()),
        (json!({"start": "last", "before_seq": 101}), (81..=100).collect()),
        (json!({"start": "last", "before_seq": 21}), (1..=20).collect()),
    ] {
        let started = Instant::now();
        let (page, batch) = live.rows("nats.messages", Some(&stream.name), payload.clone(), 20);
        assert_eq!(seqs(&batch), wanted, "{payload}");
        assert!(started.elapsed() < Duration::from_secs(5), "{payload}: {:?}", started.elapsed());
        assert_eq!(page.flags.truncated, wanted[0] > 1, "{payload}");
    }
    // A filter that matches every third message widens the window until the page is full.
    let started = Instant::now();
    let (_, sparse) = live.rows("nats.messages", Some(&stream.name), json!({"start": "last", "before_seq": 20_001, "subject": format!("{}.c", stream.name)}), 10);
    let wanted: Vec<u64> = (0..10u64).map(|n| 19_998 - 3 * (9 - n)).collect();
    assert_eq!(seqs(&sparse), wanted);
    assert_eq!(sparse.num_rows(), 10);
    assert!(column(&sparse, "subject").iter().all(|subject| subject.ends_with(".c")));
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    // Forward from the middle: the page, not the rest of the stream.
    let started = Instant::now();
    let (_, forward) = live.rows("nats.messages", Some(&stream.name), json!({"start": "seq", "seq": 12_345}), 50);
    assert_eq!(seqs(&forward), (12_345..12_395).collect::<Vec<u64>>());
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    // Nothing of the reads is left on the server.
    let (_, consumers) = live.rows("nats.consumers", Some(&stream.name), json!({}), 0);
    assert_eq!(consumers.num_rows(), 0);
    let (_, info) = live.rows("nats.stream_info", Some(&stream.name), json!({}), 0);
    let names = column(&info, "name");
    assert_eq!(column(&info, "value")[names.iter().position(|n| n == "consumer_count").unwrap()], "0");
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_cancel_in_the_middle_of_a_browse_ends_it_and_leaves_no_consumer() {
    let mut live = Live::open(&plain_uri());
    let mut watcher = Live::open(&plain_uri());
    let stream = big_stream(&mut live, 30_000);
    // `nats.consumers` leaves the browse consumers out, so the stream's own count is what shows one.
    let consumers = |watcher: &mut Live| stream_value(watcher, &stream.name, "consumer_count");
    let mut landed = false;
    for _ in 0..20 {
        let operation = live.session.begin_operation().unwrap();
        let id = operation.id();
        let request = json!({"kind": "nats.messages", "operation_id": id.0, "database": null, "object": stream.name, "offset": 0, "limit": 10_000, "payload": {"start": "first"}});
        let runner = live.session.query_runner().unwrap();
        let thread = std::thread::spawn(move || runner.open_query(&request.to_string()));
        // The read is under way once its consumer is there.
        while !thread.is_finished() && consumers(&mut watcher) == "0" {}
        let started = Instant::now();
        live.handle.cancel_operation(live.session.connection_id(), &CancelRequest { operation_id: id }).expect("cancel");
        // Either it was cancelled, or it had finished by then: never a hang.
        let result = thread.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
        drop(operation);
        // The consumer of a browse that was dropped is deleted from the drop, long before its inactive threshold (30 s).
        let deadline = Instant::now() + Duration::from_secs(5);
        while consumers(&mut watcher) != "0" {
            assert!(Instant::now() < deadline, "a consumer is left behind");
            std::thread::sleep(Duration::from_millis(50));
        }
        if let Err(error) = result {
            assert_eq!(rejected::<()>(Err(error)).0, "query.cancelled");
            landed = true;
            break;
        }
    }
    assert!(landed, "no cancel landed while the read was under way");
    // The connection is usable afterwards.
    let (_, info) = live.rows("nats.info", None, json!({}), 0);
    assert!(info.num_rows() > 5);
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_key_listing_pages_on_live_keys_and_deleted_ones_do_not_count() {
    let mut live = Live::open(&plain_uri());
    let bucket = unique();
    live.do_("kv_create_bucket", Some(&bucket), json!({"config": {"history": 1, "storage": "memory"}}));
    for n in 0..30 {
        live.do_("kv_put", Some(&bucket), json!({"key": format!("k{n:02}"), "data": format!("v{n}")}));
    }
    for n in 0..20 {
        live.do_("kv_delete", Some(&bucket), json!({"key": format!("k{n:02}")}));
    }
    let (page, first) = live.rows("nats.kv_keys", Some(&bucket), json!({}), 4);
    assert_eq!(column(&first, "key"), ["k20", "k21", "k22", "k23"], "twenty deleted keys do not eat the page");
    assert!(page.flags.truncated, "there is a next page");
    let mut seen = column(&first, "key");
    let mut after = *seqs_of(&first, "revision").last().unwrap();
    loop {
        let (page, next) = live.rows("nats.kv_keys", Some(&bucket), json!({"after_seq": after}), 4);
        seen.extend(column(&next, "key"));
        if !page.flags.truncated {
            break;
        }
        after = *seqs_of(&next, "revision").last().unwrap();
    }
    assert_eq!(seen, (20..30).map(|n| format!("k{n:02}")).collect::<Vec<_>>());
    let (_, with_deleted) = live.rows("nats.kv_keys", Some(&bucket), json!({"include_deleted": true}), 100);
    assert_eq!(with_deleted.num_rows(), 30);
    live.do_("kv_delete_bucket", Some(&bucket), json!({}));
}

fn seqs_of(batch: &RecordBatch, name: &str) -> Vec<u64> {
    column(batch, name).iter().map(|value| value.parse().unwrap()).collect()
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_value_larger_than_the_grid_holds_is_cut_and_read_whole_on_request() {
    let mut live = Live::open(&plain_uri());
    let bucket = unique();
    live.do_("kv_create_bucket", Some(&bucket), json!({"config": {"storage": "memory"}}));
    let big = "y".repeat(200_000);
    live.do_("kv_put", Some(&bucket), json!({"key": "big", "data": big}));
    let (_, cut) = live.rows("nats.kv_keys", Some(&bucket), json!({}), 0);
    assert_eq!(text(&cut, "truncated", 0).as_deref(), Some("true"));
    assert_eq!(text(&cut, "size", 0).as_deref(), Some("200000"));
    assert_eq!(text(&cut, "value", 0).unwrap().len(), 64 << 10);
    let (_, whole) = live.rows("nats.kv_keys", Some(&bucket), json!({"filter": "big", "full": true}), 0);
    assert_eq!(text(&whole, "truncated", 0).as_deref(), Some("false"));
    assert_eq!(text(&whole, "value", 0).unwrap().len(), 200_000);
    live.do_("kv_delete_bucket", Some(&bucket), json!({}));
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn the_servers_own_subjects_are_not_for_a_publish_or_a_request() {
    let mut live = Live::open(&plain_uri());
    let stream = Stream::new(&mut live);
    for subject in [format!("$JS.API.STREAM.DELETE.{}", stream.name), "$KV.cfg.k".to_owned(), "$SYS.REQ.SERVER.PING".to_owned(), "$JS.ACK.x".to_owned()] {
        let (code, message) = rejected(live.mutate("publish", None, json!({"subject": subject, "data": ""})).map(|_| ()));
        assert_eq!(code, "mutation.bad_request", "{subject}");
        assert!(message.contains("own subjects"), "{message}");
        let (code, _) = rejected(live.query("nats.request", None, json!({"subject": subject, "data": ""}), 0));
        assert_eq!(code, "query.bad_request", "{subject}");
    }
    let (code, _) = rejected(live.mutate("publish", None, json!({"subject": "a.b", "reply": "$JS.ACK.x", "data": ""})).map(|_| ()));
    assert_eq!(code, "mutation.bad_request");
    // A rollup header on a stream's subject deletes messages: refused, whatever the case of its name.
    let (code, message) = rejected(live.mutate("publish", None, json!({"subject": format!("{}.x", stream.name), "data": "", "headers": {"nats-rollup": "all"}})).map(|_| ()));
    assert_eq!(code, "mutation.bad_request");
    assert!(message.contains("purge"), "{message}");
    // The stream is still there.
    let (_, info) = live.rows("nats.stream_info", Some(&stream.name), json!({}), 0);
    assert!(info.num_rows() > 5);
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_tunnelled_address_names_the_server_the_certificate_is_checked_against() {
    let host = host();
    let ca = dir().join("ca.pem");
    // The address is an IP the certificate also names; the name it is checked against is the one given.
    Live::open(&format!("nats://{host}:63020?tls=true&ca_cert={}&tls_server_name=localhost", ca.display()));
    assert!(Live::connect(&format!("nats://{host}:63020?tls=true&ca_cert={}&tls_server_name=wrong.example.com", ca.display())).is_err(), "a name the certificate does not carry is refused");
    // A certificate that is not checked is TLS without saying so.
    Live::open(&format!("nats://{host}:63020?tls_verify=false"));
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_key_page_costs_its_values_and_an_empty_one_that_has_more_says_where_to_go_on() {
    let mut live = Live::open(&plain_uri());
    let bucket = unique();
    live.do_("kv_create_bucket", Some(&bucket), json!({"config": {"history": 1, "storage": "memory"}}));
    for n in 0..50 {
        live.do_("kv_put", Some(&bucket), json!({"key": format!("k{n:02}"), "data": format!("v{n}")}));
    }
    // The first 50 keys are deleted, then ten more are written: the listing meets 50 delete markers before any live key, so a scan that
    // stops inside them finds no key but is not at the end.
    for n in 0..50 {
        live.do_("kv_delete", Some(&bucket), json!({"key": format!("k{n:02}")}));
    }
    for n in 50..60 {
        live.do_("kv_put", Some(&bucket), json!({"key": format!("k{n:02}"), "data": format!("v{n}")}));
    }
    let (page, empty) = live.rows("nats.kv_keys", Some(&bucket), json!({"max_scan": 20}), 5);
    assert_eq!(empty.num_rows(), 0);
    assert!(page.flags.truncated, "there is more");
    let mut cursor = page.total_count.expect("the sequence the scan got to");
    assert!(cursor > 50, "{cursor}: the scan went over the markers");
    // Following the cursors, a capped scan at a time, reaches every live key once.
    let mut seen = Vec::new();
    for _ in 0..40 {
        let (page, batch) = live.rows("nats.kv_keys", Some(&bucket), json!({"max_scan": 20, "after_seq": cursor}), 5);
        seen.extend(column(&batch, "key"));
        if batch.num_rows() > 0 {
            cursor = *seqs_of(&batch, "revision").last().unwrap();
        } else if let Some(reached) = page.total_count.filter(|_| page.flags.truncated) {
            assert!(reached > cursor, "the cursor moves on");
            cursor = reached;
        }
        if !page.flags.truncated {
            break;
        }
    }
    seen.sort();
    seen.dedup();
    assert_eq!(seen, (50..60).map(|n| format!("k{n:02}")).collect::<Vec<_>>());
    // Sizes and truncation come from the headers: a big value is announced, not read, until it is asked for whole.
    live.do_("kv_put", Some(&bucket), json!({"key": "big", "data": "z".repeat(150_000)}));
    let (_, page) = live.rows("nats.kv_keys", Some(&bucket), json!({"filter": "big"}), 10);
    assert_eq!(text(&page, "size", 0).as_deref(), Some("150000"));
    assert_eq!(text(&page, "truncated", 0).as_deref(), Some("true"));
    assert_eq!(text(&page, "value", 0).unwrap().len(), 64 << 10);
    live.do_("kv_delete_bucket", Some(&bucket), json!({}));
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn one_message_bigger_than_a_fetch_default_is_read_whole() {
    let mut live = Live::open(&plain_uri());
    let stream = Stream::new(&mut live);
    let name = stream.name.clone();
    // 900 KiB: under the server's default `max_payload` (1 MiB), above what the grid holds.
    rt().block_on(async {
        let client = async_nats::connect(format!("{}:63000", host())).await.unwrap();
        client.publish(format!("{name}.big"), bytes::Bytes::from(vec![b'q'; 900 << 10])).await.unwrap();
        client.flush().await.unwrap();
    });
    std::thread::sleep(Duration::from_millis(500));
    let (_, whole) = live.rows("nats.messages", Some(&stream.name), json!({"start": "first", "full": true}), 10);
    assert_eq!(text(&whole, "data", 0).unwrap().len(), 900 << 10);
    assert_eq!(text(&whole, "truncated", 0).as_deref(), Some("false"));
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_name_alone_leaves_tls_to_the_server_plain_connects_and_tls_is_checked_against_the_name() {
    let host = host();
    let ca = dir().join("ca.pem");
    let certs = dir();
    // With a CA or a client certificate TLS is required: a plain server gets no sign-in in clear.
    assert!(Live::connect(&format!("nats://{host}:63000?tls_server_name=localhost&ca_cert={}", ca.display())).is_err());
    let client = format!("client_cert={}&client_key={}", certs.join("client.pem").display(), certs.join("client.key").display());
    assert!(Live::connect(&format!("nats://{host}:63000?tls_server_name=localhost&{client}")).is_err());
    // A plain server with a name given (what a tunnel writes): no TLS is asked, the connection works.
    let mut plain = Live::open(&format!("nats://{host}:63000?tls_server_name=localhost&discover=false"));
    let (_, info) = plain.rows("nats.info", None, json!({}), 0);
    assert!(info.num_rows() > 5);
    // A server that needs TLS, the address not asking for it: TLS is made, and checked against the name.
    let mut secure = Live::open(&format!("nats://{host}:63020?tls_server_name=localhost&ca_cert={}", ca.display()));
    let (_, info) = secure.rows("nats.info", None, json!({}), 0);
    assert!(info.num_rows() > 5);
    assert!(Live::connect(&format!("nats://{host}:63020?tls_server_name=wrong.example.com&ca_cert={}", ca.display())).is_err(), "a name the certificate does not carry is refused");
}

/// A client of its own, for what a test sets up behind the driver's back.
fn raw(port: u16) -> async_nats::Client {
    rt().block_on(async_nats::connect(format!("{}:{port}", host()))).unwrap()
}

/// One value of `nats.stream_info` (`messages`, `consumer_count`, `retention`, ...).
fn stream_value(live: &mut Live, stream: &str, wanted: &str) -> String {
    let (_, info) = live.rows("nats.stream_info", Some(stream), json!({}), 0);
    let at = column(&info, "name").iter().position(|name| name == wanted).unwrap_or_else(|| panic!("no {wanted}"));
    column(&info, "value")[at].clone()
}

/// Publishes `count` messages of `size` bytes on `subject` and waits until the stream has them.
fn publish_many(subject: &str, count: usize, size: usize) {
    let subject = subject.to_owned();
    rt().block_on(async {
        let context = async_nats::jetstream::new(async_nats::connect(format!("{}:63000", host())).await.unwrap());
        let body = bytes::Bytes::from(vec![b'x'; size]);
        for _ in 0..count {
            context.publish(subject.clone(), body.clone()).await.unwrap().await.unwrap();
        }
    });
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_page_that_does_not_fit_one_fetch_is_read_in_several() {
    let mut live = Live::open(&plain_uri());
    let stream = Stream::new(&mut live);
    publish_many(&format!("{}.big", stream.name), 400, 100 << 10);
    let (page, newest) = live.rows("nats.messages", Some(&stream.name), json!({}), 100);
    assert_eq!(seqs(&newest), (301..=400).collect::<Vec<_>>());
    assert!(page.flags.truncated);
    let (page, first) = live.rows("nats.messages", Some(&stream.name), json!({"start": "first"}), 100);
    assert_eq!(seqs(&first), (1..=100).collect::<Vec<_>>());
    assert!(page.flags.truncated);
    // More rows than a page may carry in bytes: the page stops early, says there is more, and the next one goes on.
    for payload in [json!({"start": "first"}), json!({"start": "last"})] {
        let (page, all) = live.rows("nats.messages", Some(&stream.name), payload.clone(), 400);
        let got = seqs(&all);
        assert!(got.len() > 100 && got.len() < 400, "{payload}: {}", got.len());
        assert!(got.windows(2).all(|pair| pair[1] == pair[0] + 1), "{payload}");
        assert!(page.flags.truncated, "{payload}");
        let end = if payload["start"] == "first" { got[0] } else { *got.last().unwrap() };
        assert_eq!(end, if payload["start"] == "first" { 1 } else { 400 }, "{payload}");
    }
    // A whole message is a page of its own, however many rows were asked for.
    let (page, whole) = live.rows("nats.messages", Some(&stream.name), json!({"start": "seq", "seq": 7, "full": true}), 100);
    assert_eq!((seqs(&whole), page.flags.truncated), (vec![7], true));
    assert_eq!(text(&whole, "data", 0).unwrap().len(), 100 << 10);
    let bucket = unique();
    live.do_("kv_create_bucket", Some(&bucket), json!({"config": {"history": 64, "storage": "memory"}}));
    publish_many(&format!("$KV.{bucket}.k"), 64, 1_000_000);
    let (page, history) = live.rows("nats.kv_history", Some(&bucket), json!({"key": "k"}), 1000);
    assert_eq!((history.num_rows(), page.flags.truncated), (64, false));
    live.do_("kv_delete_bucket", Some(&bucket), json!({}));
}

/// Browses `stream` in every way and checks that nothing was consumed, acknowledged or removed.
fn browse_every_way(live: &mut Live, stream: &str, prefix: &str) {
    let (page, newest) = live.rows("nats.messages", Some(stream), json!({}), 4);
    assert_eq!(seqs(&newest), [7, 8, 9, 10]);
    assert!(page.flags.truncated);
    let (page, older) = live.rows("nats.messages", Some(stream), json!({"before_seq": 7}), 10);
    assert_eq!(seqs(&older), [1, 2, 3, 4, 5, 6]);
    assert!(!page.flags.truncated);
    let (page, first) = live.rows("nats.messages", Some(stream), json!({"start": "first"}), 4);
    assert_eq!(seqs(&first), [1, 2, 3, 4]);
    assert!(page.flags.truncated);
    let (page, from) = live.rows("nats.messages", Some(stream), json!({"start": "seq", "seq": 8}), 10);
    assert_eq!(seqs(&from), [8, 9, 10]);
    assert!(!page.flags.truncated);
    let (_, even) = live.rows("nats.messages", Some(stream), json!({"start": "first", "subject": format!("{prefix}.even")}), 10);
    assert_eq!(seqs(&even), [2, 4, 6, 8, 10]);
    let (_, last_even) = live.rows("nats.messages", Some(stream), json!({"subject": format!("{prefix}.even")}), 2);
    assert_eq!(seqs(&last_even), [8, 10]);
    let (_, all) = live.rows("nats.messages", Some(stream), json!({"start": "time", "time": 0}), 100);
    assert_eq!(seqs(&all), (1..=10).collect::<Vec<_>>());
    let times: Vec<i64> = column(&all, "time").iter().map(|time| time.parse().unwrap()).collect();
    // The sixth message was written later: a start at its time begins with it.
    let (_, later) = live.rows("nats.messages", Some(stream), json!({"start": "time", "time": times[5] / 1000}), 100);
    assert_eq!(seqs(&later), [6, 7, 8, 9, 10]);
    assert_eq!(text(&all, "data", 2).as_deref(), Some("m3"));
    assert_eq!(text(&all, "headers", 2).as_deref(), Some(r#"{"X-N":"3"}"#));
    assert_eq!(stream_value(live, stream, "messages"), "10", "browsing removed nothing");
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn browsing_never_consumes_whatever_the_retention() {
    let mut live = Live::open(&plain_uri());
    for retention in ["limits", "interest", "workqueue"] {
        let name = unique();
        live.do_("stream_create", Some(&name), json!({"config": {"subjects": [format!("{name}.>")], "storage": "memory", "retention": retention}}));
        // An interest stream keeps what some consumer still has to read.
        live.do_("consumer_create", Some(&name), json!({"config": {"durable_name": "keeper", "ack_policy": "explicit", "deliver_policy": "all"}}));
        for n in 1..=10 {
            if n == 6 {
                std::thread::sleep(Duration::from_millis(20));
            }
            let kind = if n % 2 == 0 { "even" } else { "odd" };
            live.do_("publish", None, json!({"subject": format!("{name}.{kind}"), "data": format!("m{n}"), "headers": {"X-N": n.to_string()}, "jetstream": true}));
        }
        browse_every_way(&mut live, &name, &name);
        let (_, consumers) = live.rows("nats.consumers", Some(&name), json!({}), 0);
        assert_eq!(column(&consumers, "pending"), ["10"], "{retention}: the consumer still has every message to read");
        assert_eq!(column(&consumers, "delivered"), ["0"], "{retention}");
        assert_eq!(stream_value(&mut live, &name, "consumer_count"), "1", "{retention}: no browse consumer stays");
        live.do_("stream_delete", Some(&name), json!({}));
    }
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_value_written_as_a_limit_marker_is_not_a_live_key() {
    let mut live = Live::open(&plain_uri());
    let bucket = unique();
    rt().block_on(async {
        let context = async_nats::jetstream::new(async_nats::connect(format!("{}:63000", host())).await.unwrap());
        let config = async_nats::jetstream::kv::Config {
            bucket: bucket.clone(),
            history: 5,
            storage: async_nats::jetstream::stream::StorageType::Memory,
            // The server keeps a message at least as long as the marker that follows it.
            limit_markers: Some(Duration::from_secs(5)),
            ..Default::default()
        };
        let store = context.create_key_value(config).await.unwrap();
        let mut headers = async_nats::HeaderMap::new();
        headers.insert("Nats-TTL", "1s");
        context.publish_with_headers(format!("$KV.{bucket}.short"), headers, "gone soon".into()).await.unwrap().await.unwrap();
        store.put("stays", "here".into()).await.unwrap();
    });
    // Expired after five seconds; its marker stays for five more.
    std::thread::sleep(Duration::from_millis(6500));
    let (_, keys) = live.rows("nats.kv_keys", Some(&bucket), json!({}), 0);
    assert_eq!(column(&keys, "key"), ["stays"], "an expired key is not live");
    let (_, everything) = live.rows("nats.kv_keys", Some(&bucket), json!({"include_deleted": true, "filter": "short"}), 0);
    assert_eq!(column(&everything, "operation"), ["PURGE"]);
    assert_eq!(text(&everything, "value", 0), None);
    live.do_("kv_delete_bucket", Some(&bucket), json!({}));
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_key_rewritten_while_it_is_listed_stays_listed() {
    let mut live = Live::open(&plain_uri());
    let bucket = unique();
    live.do_("kv_create_bucket", Some(&bucket), json!({"config": {"history": 1, "storage": "memory"}}));
    for key in ["a", "b", "c"] {
        live.do_("kv_put", Some(&bucket), json!({"key": key, "data": "0"}));
    }
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer = {
        let (stop, client, subject) = (Arc::clone(&stop), raw(63000), format!("$KV.{bucket}.a"));
        rt().spawn(async move {
            // Without waiting for acknowledgements: the key is written faster than it can be read.
            while !stop.load(Ordering::Relaxed) {
                for _ in 0..64 {
                    client.publish(subject.clone(), "1".into()).await.unwrap();
                }
                client.flush().await.unwrap();
            }
        })
    };
    let mut missing = 0;
    for _ in 0..200 {
        let (page, keys) = live.rows("nats.kv_keys", Some(&bucket), json!({}), 0);
        if !column(&keys, "key").contains(&"a".to_owned()) && !page.flags.truncated {
            missing += 1;
        }
        let (page, one) = live.rows("nats.kv_keys", Some(&bucket), json!({"filter": "a", "full": true}), 1);
        if one.num_rows() == 0 {
            missing += 1;
        }
        assert!(!page.flags.truncated, "one key, and it is there: nothing more");
    }
    stop.store(true, Ordering::Relaxed);
    rt().block_on(writer).unwrap();
    assert_eq!(missing, 0);
    live.do_("kv_delete_bucket", Some(&bucket), json!({}));
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_filtered_page_before_gaps_and_late_matches_is_found() {
    let mut live = Live::open(&plain_uri());
    let stream = Stream::new(&mut live);
    let name = stream.name.clone();
    publish_many(&format!("{name}.rare"), 3, 8);
    publish_many(&format!("{name}.common"), 3_000, 8);
    publish_many(&format!("{name}.rare"), 3, 8);
    // Holes in the sequence: every second common message of a stretch goes.
    for seq in (100..400).step_by(2) {
        live.do_("stream_delete_message", Some(&name), json!({"seq": seq}));
    }
    let rare = json!({"subject": format!("{name}.rare")});
    let (page, newest) = live.rows("nats.messages", Some(&name), rare.clone(), 3);
    assert_eq!(seqs(&newest), [3004, 3005, 3006]);
    assert!(page.flags.truncated);
    let (page, older) = live.rows("nats.messages", Some(&name), json!({"subject": rare["subject"], "before_seq": 3004}), 3);
    assert_eq!(seqs(&older), [1, 2, 3]);
    assert!(!page.flags.truncated);
    let (_, holes) = live.rows("nats.messages", Some(&name), json!({"before_seq": 201}), 4);
    assert_eq!(seqs(&holes), [193, 195, 197, 199]);
    // A work queue's holes are what its workers took: pages go over them both ways, and take nothing themselves.
    let queue = unique();
    live.do_("stream_create", Some(&queue), json!({"config": {"subjects": [format!("{queue}.>")], "storage": "memory", "retention": "workqueue"}}));
    live.do_("consumer_create", Some(&queue), json!({"config": {"durable_name": "worker", "ack_policy": "explicit", "deliver_policy": "all", "filter_subject": format!("{queue}.done")}}));
    for n in 1..=40 {
        let kind = if n % 4 == 0 { "kept" } else { "done" };
        publish(&mut live, &format!("{queue}.{kind}"), "x");
    }
    rt().block_on(async {
        use futures_util::StreamExt;
        let context = async_nats::jetstream::new(async_nats::connect(format!("{}:63000", host())).await.unwrap());
        let worker: async_nats::jetstream::consumer::PullConsumer = context.get_stream(&queue).await.unwrap().get_consumer("worker").await.unwrap();
        let mut batch = worker.fetch().max_messages(30).messages().await.unwrap();
        while let Some(message) = batch.next().await {
            message.unwrap().double_ack().await.unwrap();
        }
    });
    wait_for_messages(&mut live, &queue, 10);
    let kept: Vec<u64> = (1..=10).map(|n| n * 4).collect();
    let (page, newest) = live.rows("nats.messages", Some(&queue), json!({}), 3);
    assert_eq!((seqs(&newest), page.flags.truncated), (kept[7..].to_vec(), true));
    let (page, older) = live.rows("nats.messages", Some(&queue), json!({"before_seq": 32}), 20);
    assert_eq!((seqs(&older), page.flags.truncated), (kept[..7].to_vec(), false));
    let (page, forward) = live.rows("nats.messages", Some(&queue), json!({"start": "seq", "seq": 5}), 100);
    assert_eq!((seqs(&forward), page.flags.truncated), (kept[1..].to_vec(), false));
    assert_eq!(stream_value(&mut live, &queue, "messages"), "10");
    live.do_("stream_delete", Some(&queue), json!({}));
}

/// Many matches after the page and few before it, far down the stream: the older page is found, not an empty one with nowhere to go.
#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_filtered_page_far_below_many_later_matches_is_found() {
    let mut live = Live::open(&plain_uri());
    let stream = Stream::new(&mut live);
    let name = stream.name.clone();
    let client = raw(63000);
    let send = |subject: String, count: usize| {
        rt().block_on(async {
            for _ in 0..count {
                client.publish(subject.clone(), "x".into()).await.unwrap();
            }
            client.flush().await.unwrap();
        })
    };
    send(format!("{name}.rare"), 3);
    send(format!("{name}.other"), 300_000);
    send(format!("{name}.rare"), 220_000);
    let deadline = Instant::now() + Duration::from_secs(60);
    while stream_value(&mut live, &name, "messages") != "520003" {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(200));
    }
    let (page, older) = live.rows("nats.messages", Some(&name), json!({"subject": format!("{name}.rare"), "before_seq": 300_004}), 1000);
    assert_eq!(seqs(&older), [1, 2, 3]);
    assert!(!page.flags.truncated);
}

/// A purge while a page is being read ends the read with what was there: the consumer then has nothing more, which is the end, not
/// a server that stopped delivering.
#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_purge_during_a_read_ends_it() {
    let mut live = Live::open(&plain_uri());
    let mut other = Live::open(&plain_uri());
    let mut landed = false;
    for _ in 0..10 {
        let stream = big_stream(&mut live, 30_000);
        let operation = live.session.begin_operation().unwrap();
        let request = json!({"kind": "nats.messages", "operation_id": operation.id().0, "database": null, "object": stream.name, "offset": 0, "limit": 10_000, "payload": {"start": "first"}});
        let runner = live.session.query_runner().unwrap();
        let thread = std::thread::spawn(move || runner.open_query(&request.to_string()));
        // The read is under way once its consumer is there.
        while !thread.is_finished() && stream_value(&mut other, &stream.name, "consumer_count") == "0" {}
        other.do_("stream_purge", Some(&stream.name), json!({}));
        let started = Instant::now();
        let page = thread.join().unwrap().unwrap_or_else(|error| panic!("{error}"));
        assert!(started.elapsed() < Duration::from_secs(12), "{:?}", started.elapsed());
        eprintln!("purged during the read: {} rows, more {}, {:?}", page.row_count, page.flags.truncated, started.elapsed());
        // The purge landed when the read ends short of the page it asked for: there is nothing more to page to.
        if page.row_count < 10_000 {
            assert!(!page.flags.truncated, "{} rows", page.row_count);
            landed = true;
            break;
        }
    }
    assert!(landed, "no purge landed while the read was under way");
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn an_address_that_does_not_say_how_it_signs_in_is_refused() {
    for uri in [format!("nats://tok3n@{}:63011", host()), format!("nats://:tok3n@{}:63011", host()), format!("nats://{}:63000?servers=u:tok3n@h:1", host())] {
        let (code, message) = rejected(Live::connect(&uri).map(|_| ()));
        assert_eq!(code, "connect.bad_request", "{uri}");
        assert!(!message.contains("tok3n"), "{message}");
    }
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_parameter_that_is_not_valid_changes_nothing() {
    let mut live = Live::open(&plain_uri());
    let stream = Stream::new(&mut live);
    let name = stream.name.clone();
    for n in 0..5 {
        publish(&mut live, &format!("{name}.a"), &n.to_string());
    }
    for payload in [json!({"keep": "2"}), json!({"seq": "3"}), json!({"subject": ""}), json!({"sequence": 3}), json!({"keep": 0})] {
        let (code, message) = rejected(live.mutate("stream_purge", Some(&name), payload.clone()).map(|_| ()));
        assert_eq!(code, "mutation.bad_request", "{payload}: {message}");
    }
    assert_eq!(stream_value(&mut live, &name, "messages"), "5");
    assert_eq!(live.do_("stream_purge", Some(&name), json!({"keep": 3})), 2);
    assert_eq!(live.do_("stream_purge", Some(&name), json!({"seq": 4})), 1);
    let bucket = unique();
    live.do_("kv_create_bucket", Some(&bucket), json!({"config": {"storage": "memory"}}));
    live.do_("kv_put", Some(&bucket), json!({"key": "a", "data": "first"}));
    let (code, _) = rejected(live.mutate("kv_put", Some(&bucket), json!({"key": "a", "data": "second", "revision": "1"})).map(|_| ()));
    assert_eq!(code, "mutation.bad_request");
    let (_, keys) = live.rows("nats.kv_keys", Some(&bucket), json!({}), 0);
    assert_eq!(column(&keys, "value"), ["first"]);
    live.do_("kv_delete_bucket", Some(&bucket), json!({}));
    // A message the stream already has is not stored again, and that is what the change reports.
    let again = json!({"subject": format!("{name}.id"), "data": "x", "headers": {"Nats-Msg-Id": "one"}, "jetstream": true});
    assert_eq!(live.do_("publish", None, again.clone()), 1);
    assert_eq!(live.do_("publish", None, again), 0);
    // Header names the client would panic on are refused.
    for header in ["a\tb", "é", "a:b"] {
        let (code, _) = rejected(live.mutate("publish", None, json!({"subject": "a.b", "headers": {header: "x"}})).map(|_| ()));
        assert_eq!(code, "mutation.bad_request", "{header:?}");
    }
    // Nothing is set up that would have the server send messages to its own API.
    let target = unique();
    let republish = json!({"config": {"subjects": [format!("{target}.>")], "republish": {"src": ">", "dest": "$JS.API.STREAM.PURGE.x"}}});
    assert_eq!(rejected(live.mutate("stream_create", Some(&target), republish).map(|_| ())).0, "mutation.bad_request");
    let old = json!({"config": {"subjects": [format!("{target}.*")], "republish": {"src": format!("{target}.*"), "dest": "$1.API.STREAM.PURGE.x"}}});
    assert_eq!(rejected(live.mutate("stream_create", Some(&target), old).map(|_| ())).0, "mutation.bad_request");
    // A scheduled message that rolls its target up is a purge by another name.
    let schedule = json!({"subject": "a.b", "headers": {"Nats-Schedule-Rollup": "sub"}});
    assert_eq!(rejected(live.mutate("publish", None, schedule).map(|_| ())).0, "mutation.bad_request");
    let push = json!({"config": {"durable_name": "p", "deliver_subject": "$JS.API.STREAM.PURGE.x"}});
    assert_eq!(rejected(live.mutate("consumer_create", Some(&name), push).map(|_| ())).0, "mutation.bad_request");
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_mirrored_bucket_lists_the_keys_of_its_origin() {
    let mut live = Live::open(&plain_uri());
    let origin = unique();
    let mirror = unique();
    live.do_("kv_create_bucket", Some(&origin), json!({"config": {"history": 3, "storage": "memory"}}));
    live.do_("kv_put", Some(&origin), json!({"key": "app.name", "data": "one"}));
    rt().block_on(async {
        let context = async_nats::jetstream::new(async_nats::connect(format!("{}:63000", host())).await.unwrap());
        let config = async_nats::jetstream::kv::Config {
            bucket: mirror.clone(),
            history: 3,
            storage: async_nats::jetstream::stream::StorageType::Memory,
            mirror: Some(async_nats::jetstream::stream::Source { name: origin.clone(), ..Default::default() }),
            ..Default::default()
        };
        context.create_key_value(config).await.unwrap();
    });
    std::thread::sleep(Duration::from_millis(1000));
    let (_, keys) = live.rows("nats.kv_keys", Some(&mirror), json!({}), 0);
    assert_eq!((column(&keys, "key"), column(&keys, "value")), (vec!["app.name".to_owned()], vec!["one".to_owned()]));
    let (_, history) = live.rows("nats.kv_history", Some(&mirror), json!({"key": "app.name"}), 0);
    assert_eq!(column(&history, "value"), ["one"]);
    // A mirror of the mirror holds the first bucket's subjects still.
    let second = unique();
    rt().block_on(async {
        let context = async_nats::jetstream::new(async_nats::connect(format!("{}:63000", host())).await.unwrap());
        let config = async_nats::jetstream::kv::Config {
            bucket: second.clone(),
            history: 3,
            storage: async_nats::jetstream::stream::StorageType::Memory,
            mirror: Some(async_nats::jetstream::stream::Source { name: format!("KV_{mirror}"), ..Default::default() }),
            ..Default::default()
        };
        context.create_key_value(config).await.unwrap();
    });
    std::thread::sleep(Duration::from_millis(1000));
    let (_, keys) = live.rows("nats.kv_keys", Some(&second), json!({}), 0);
    assert_eq!(column(&keys, "key"), ["app.name"]);
    live.do_("kv_delete_bucket", Some(&second), json!({}));
    live.do_("kv_delete_bucket", Some(&mirror), json!({}));
    live.do_("kv_delete_bucket", Some(&origin), json!({}));
}

/// Fails as a permissions violation, at once rather than at the end of a timeout.
#[track_caller]
fn refused<T: std::fmt::Debug>(area: &str, result: impl FnOnce() -> Result<T, LoaderError>) {
    let started = Instant::now();
    let (code, message) = rejected(result());
    assert_eq!(code, format!("{area}.permission_denied"), "{message}");
    assert!(message.contains("permissions violation") || message.contains("Permissions Violation"), "{message}");
    assert!(started.elapsed() < Duration::from_secs(5), "{message}: {:?}", started.elapsed());
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn what_an_account_may_not_do_is_said_at_once() {
    // `limited` has no JetStream API and may publish to `_INBOX`; `quiet` may not even do that.
    for user in ["limited", "quiet"] {
        let mut live = Live::open(&format!("nats://{user}:{user}@{}:63030", host()));
        // The tree and the server's information stand without JetStream, and say why.
        let started = Instant::now();
        let root = live.nav(None, Value::Null);
        assert_eq!(root.nodes.iter().map(|node| node.id.as_str()).collect::<Vec<_>>(), ["group:server"], "{user}");
        assert!(root.nodes[0].subtitle.as_deref().is_some_and(|note| note.contains("permission")), "{:?}", root.nodes[0].subtitle);
        assert!(live.nav(Some("group:streams"), json!({"group": "streams"})).nodes.is_empty());
        let (_, info) = live.rows("nats.info", None, json!({}), 0);
        let names = column(&info, "name");
        assert_eq!(column(&info, "value")[names.iter().position(|n| n == "enabled").unwrap()], "unknown");
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());

        // A publish the account may make reports success, one it may not does not.
        for _ in 0..3 {
            assert_eq!(live.do_("publish", None, json!({"subject": "ok.a", "data": "x"})), 1);
            refused("mutation", || live.mutate("publish", None, json!({"subject": "secret.a", "data": "x"})));
        }
        refused("mutation", || live.mutate("publish", None, json!({"subject": "secret.js", "data": "x", "jetstream": true})));
        refused("mutation", || live.mutate("stream_delete", Some("orders"), json!({})));
        refused("mutation", || live.mutate("kv_put", Some("cfg"), json!({"key": "a", "data": "x"})));
        refused("query", || live.query("nats.request", None, json!({"subject": "secret.svc", "data": ""}), 0));
        refused("query", || live.query("nats.streams", None, json!({}), 0));
        refused("query", || live.query("nats.messages", Some("orders"), json!({}), 0));

        // A subscription it may not make is refused and ended; the others go on.
        live.rows("nats.subscribe", None, json!({"subscribe": ["ok.sub"], "wait_ms": 50}), 0);
        refused("query", || live.query("nats.subscribe", None, json!({"subscribe": ["ok.sub", "secret.>"], "wait_ms": 50}), 0));
        refused("query", || live.query("nats.subscribe", None, json!({"subscribe": [{"subject": "secret.q", "queue": "w"}], "wait_ms": 50}), 0));
        live.do_("publish", None, json!({"subject": "ok.sub", "data": "still here"}));
        let (_, got) = live.rows("nats.subscribe", None, json!({"subscribe": ["ok.sub"], "wait_ms": 1000}), 0);
        assert_eq!(column(&got, "data"), ["still here"], "{user}");
    }
    // `reader` may ask about streams but not make a consumer: browsing says so instead of waiting.
    let mut admin = Live::open(&format!("nats://admin:admin@{}:63030", host()));
    let name = unique();
    admin.do_("stream_create", Some(&name), json!({"config": {"subjects": [format!("ok.{name}")], "storage": "memory"}}));
    publish(&mut admin, &format!("ok.{name}"), "x");
    let mut reader = Live::open(&format!("nats://reader:reader@{}:63030", host()));
    refused("query", || reader.query("nats.messages", Some(&name), json!({}), 0));
    refused("query", || reader.query("nats.subscribe", None, json!({"subscribe": ["ok.a"], "wait_ms": 50}), 0));
    let (_, info) = reader.rows("nats.stream_info", Some(&name), json!({}), 0);
    assert!(info.num_rows() > 5);
    admin.do_("stream_delete", Some(&name), json!({}));
}

/// Somebody watching `>` listens to every inbox too, so a publish cannot count on being told that nobody does.
#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_publish_stays_quick_while_somebody_watches_everything() {
    let mut live = Live::open(&plain_uri());
    let client = raw(63000);
    let watching = rt().block_on(client.subscribe(">")).unwrap();
    rt().block_on(client.flush()).unwrap();
    let started = Instant::now();
    for _ in 0..5 {
        assert_eq!(live.do_("publish", None, json!({"subject": "a.b", "data": "x"})), 1);
    }
    live.rows("nats.subscribe", None, json!({"subscribe": ["a.c"], "wait_ms": 0}), 0);
    assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
    drop(watching);
}

/// What passes by while a test reads: the requests to the JetStream API, and the messages a consumer delivers (those whose body is
/// `tapped`: a delivery goes to an inbox, which a wildcard hears too).
struct Tap {
    requests: Arc<AtomicU64>,
    delivered: Arc<AtomicU64>,
}

impl Tap {
    fn start() -> Self {
        use futures_util::StreamExt;
        let (requests, delivered) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        let client = raw(63000);
        rt().block_on(async {
            let mut api = client.subscribe("$JS.API.>").await.unwrap();
            let mut inboxes = client.subscribe("_INBOX.>").await.unwrap();
            client.flush().await.unwrap();
            let count = Arc::clone(&requests);
            tokio::spawn(async move {
                while api.next().await.is_some() {
                    count.fetch_add(1, Ordering::Relaxed);
                }
            });
            let count = Arc::clone(&delivered);
            tokio::spawn(async move {
                while let Some(message) = inboxes.next().await {
                    if message.payload.as_ref() == b"tapped" {
                        count.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        });
        Self { requests, delivered }
    }

    /// `(requests, delivered)` since the last call.
    fn take(&self) -> (u64, u64) {
        std::thread::sleep(Duration::from_millis(300));
        (self.requests.swap(0, Ordering::Relaxed), self.delivered.swap(0, Ordering::Relaxed))
    }
}

fn send_many(subject: &str, body: &'static str, count: usize) {
    let subject = subject.to_owned();
    let client = raw(63000);
    rt().block_on(async {
        for _ in 0..count {
            client.publish(subject.clone(), body.into()).await.unwrap();
        }
        client.flush().await.unwrap();
    });
}

fn wait_for_messages(live: &mut Live, stream: &str, count: usize) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while stream_value(live, stream, "messages") != count.to_string() {
        assert!(Instant::now() < deadline, "{stream}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The newest part of the stream does not match and a large older part all does: a page reads about itself, not the older part.
#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_filtered_page_reads_little_more_than_itself() {
    let mut live = Live::open(&plain_uri());
    for (retention, matching, other) in [("limits", 100_000usize, 30_000usize), ("workqueue", 20_000, 7_000)] {
        let name = unique();
        live.do_("stream_create", Some(&name), json!({"config": {"subjects": [format!("{name}.>")], "storage": "memory", "retention": retention}}));
        send_many(&format!("{name}.match"), "tapped", matching);
        send_many(&format!("{name}.other"), "other", other);
        wait_for_messages(&mut live, &name, matching + other);
        let tap = Tap::start();
        let filter = format!("{name}.match");
        let last = matching as u64;
        for (payload, wanted) in [
            (json!({"subject": filter}), (last - 99..=last).collect::<Vec<_>>()),
            (json!({"subject": filter, "before_seq": last - 99}), (last - 199..=last - 100).collect()),
            // From far above the matches.
            (json!({"subject": filter, "before_seq": (matching + other - 10) as u64}), (last - 99..=last).collect()),
        ] {
            tap.take();
            let started = Instant::now();
            let (page, batch) = live.rows("nats.messages", Some(&name), payload.clone(), 100);
            let elapsed = started.elapsed();
            let (requests, delivered) = tap.take();
            eprintln!("{retention} {payload}: {requests} requests, {delivered} delivered, {elapsed:?}");
            assert_eq!(seqs(&batch), wanted, "{retention} {payload}");
            assert!(page.flags.truncated);
            if retention == "limits" {
                // At most two windows' worth (4 x 101 each) are delivered, over a search of the window by count.
                assert!((100..=900).contains(&delivered), "{payload}: {delivered} delivered");
                assert!(requests <= 150, "{payload}: {requests} requests");
            } else {
                // One request a message: a few pages' worth, and the halvings that find the last match.
                assert!((100..=1_500).contains(&requests), "{payload}: {requests} requests");
            }
        }
        live.do_("stream_delete", Some(&name), json!({}));
    }
}

/// Several writers rewriting many keys while they are listed: a key may be listed twice over the pages, never left out by a listing that
/// says there is nothing more.
#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_busy_bucket_never_loses_a_key_silently() {
    const KEYS: usize = 200;
    let mut live = Live::open(&plain_uri());
    let bucket = unique();
    live.do_("kv_create_bucket", Some(&bucket), json!({"config": {"history": 1, "storage": "memory"}}));
    for n in 0..KEYS {
        live.do_("kv_put", Some(&bucket), json!({"key": format!("k{n:03}"), "data": "0"}));
    }
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writers: Vec<_> = (0..4)
        .map(|writer| {
            let (stop, client, bucket) = (Arc::clone(&stop), raw(63000), bucket.clone());
            rt().spawn(async move {
                let context = async_nats::jetstream::new(client);
                let mut n = writer * 37;
                while !stop.load(Ordering::Relaxed) {
                    n = (n + 7) % KEYS;
                    context.publish(format!("$KV.{bucket}.k{n:03}"), "1".into()).await.unwrap().await.unwrap();
                }
            })
        })
        .collect();
    let mut silent = Vec::new();
    for round in 0..30 {
        let mut seen = std::collections::BTreeSet::new();
        let mut after = 0u64;
        for _ in 0..100 {
            let (page, batch) = live.rows("nats.kv_keys", Some(&bucket), json!({"after_seq": after}), 1000);
            seen.extend(column(&batch, "key"));
            if !page.flags.truncated || seen.len() == KEYS {
                break;
            }
            let next = if batch.num_rows() > 0 { *seqs_of(&batch, "revision").last().unwrap() } else { page.total_count.expect("a cursor") };
            assert!(next > after, "round {round}: the cursor moves on");
            after = next;
        }
        if seen.len() != KEYS {
            silent.push((round, KEYS - seen.len()));
        }
    }
    stop.store(true, Ordering::Relaxed);
    for writer in writers {
        rt().block_on(writer).unwrap();
    }
    assert!(silent.is_empty(), "(round, keys missing): {silent:?}");
    live.do_("kv_delete_bucket", Some(&bucket), json!({}));
}

/// A relay to a server, slow each way, whose answers can be cut off: a slow link, or a half-open one.
struct Relay {
    port: u16,
    mute: Arc<std::sync::atomic::AtomicBool>,
}

impl Relay {
    fn start(to: u16, delay: Duration) -> Self {
        let mute = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let listener = rt().block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
        let port = listener.local_addr().unwrap().port();
        let answers = Arc::clone(&mute);
        rt().spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let Ok(server) = tokio::net::TcpStream::connect(format!("{}:{to}", host())).await else { break };
                let (from_client, to_client) = client.into_split();
                let (from_server, to_server) = server.into_split();
                tokio::spawn(relay(from_client, to_server, delay, None));
                tokio::spawn(relay(from_server, to_client, delay, Some(Arc::clone(&answers))));
            }
        });
        Self { port, mute }
    }
}

/// Passes on what it reads, in order, `delay` later; nothing while `mute` says so.
async fn relay(mut from: tokio::net::tcp::OwnedReadHalf, mut to: tokio::net::tcp::OwnedWriteHalf, delay: Duration, mute: Option<Arc<std::sync::atomic::AtomicBool>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (queue, mut due) = tokio::sync::mpsc::unbounded_channel::<(tokio::time::Instant, Vec<u8>)>();
    tokio::spawn(async move {
        while let Some((at, bytes)) = due.recv().await {
            tokio::time::sleep_until(at).await;
            if to.write_all(&bytes).await.is_err() {
                break;
            }
        }
    });
    let mut buffer = vec![0; 64 << 10];
    while let Ok(read) = from.read(&mut buffer).await {
        if read == 0 {
            break;
        }
        if mute.as_ref().is_some_and(|mute| mute.load(Ordering::Relaxed)) {
            continue;
        }
        if queue.send((tokio::time::Instant::now() + delay, buffer[..read].to_vec())).is_err() {
            break;
        }
    }
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_publish_the_server_never_answers_is_not_a_success() {
    let link = Relay::start(63001, Duration::ZERO);
    let mut live = Live::open(&format!("nats://127.0.0.1:{}", link.port));
    let publish = json!({"subject": "a.b", "data": "x"});
    assert_eq!(live.do_("publish", None, publish.clone()), 1);
    link.mute.store(true, Ordering::Relaxed);
    let started = Instant::now();
    let (code, message) = rejected(live.mutate("publish", None, publish).map(|_| ()));
    assert_eq!(code, "operation.timeout", "{message}");
    assert!(message.contains("may have been applied"), "{message}");
    assert!(started.elapsed() < Duration::from_secs(30), "{:?}", started.elapsed());
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn an_account_without_an_inbox_publishes_and_subscribes_at_once() {
    let mut live = Live::open(&format!("nats://deaf:deaf@{}:63030", host()));
    let started = Instant::now();
    for _ in 0..5 {
        assert_eq!(live.do_("publish", None, json!({"subject": "ok.a", "data": "x"})), 1);
    }
    refused("mutation", || live.mutate("publish", None, json!({"subject": "secret.a", "data": "x"})));
    live.rows("nats.subscribe", None, json!({"subscribe": ["ok.sub"], "wait_ms": 0}), 0);
    assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
    refused("query", || live.query("nats.subscribe", None, json!({"subscribe": ["secret.sub"], "wait_ms": 0}), 0));
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_user_with_an_empty_password_signs_in_when_the_address_says_password() {
    let mut live = Live::open(&format!("nats://nopass@{}:63030?auth=password", host()));
    assert_eq!(live.do_("publish", None, json!({"subject": "ok.a", "data": "x"})), 1);
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn an_upload_goes_on_when_only_its_first_look_is_refused() {
    let mut admin = Live::open(&format!("nats://admin:admin@{}:63030", host()));
    let store = unique();
    admin.do_("object_create_store", Some(&store), json!({"config": {"storage": "memory"}}));
    let source = std::env::temp_dir().join(format!("tablex-nats-live-upload-{}", std::process::id()));
    std::fs::write(&source, b"contents").unwrap();
    let mut writer = Live::open(&format!("nats://writer:writer@{}:63030", host()));
    assert_eq!(writer.do_("object_put", Some(&store), json!({"name": "a", "source": source.to_string_lossy()})), 1);
    let (_, list) = admin.rows("nats.objects", Some(&store), json!({}), 0);
    assert_eq!(column(&list, "name"), ["a"]);
    std::fs::remove_file(&source).ok();
    admin.do_("object_delete_store", Some(&store), json!({}));
}

/// A work queue takes a request a message: asked for a few at once, a page over a slow link does not cost a round trip a row.
#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_work_queue_page_over_a_slow_link_does_not_cost_a_round_trip_a_row() {
    let mut near = Live::open(&plain_uri());
    let name = unique();
    near.do_("stream_create", Some(&name), json!({"config": {"subjects": [format!("{name}.>")], "storage": "memory", "retention": "workqueue"}}));
    publish_many(&format!("{name}.a"), 120, 16);
    // 40 ms there and back: a hundred requests one after another are four seconds.
    let link = Relay::start(63000, Duration::from_millis(20));
    let mut far = Live::open(&format!("nats://127.0.0.1:{}", link.port));
    for (payload, wanted) in [(json!({"start": "first"}), 1..=100u64), (json!({}), 21..=120), (json!({"before_seq": 101}), 1..=100)] {
        let started = Instant::now();
        let (_, batch) = far.rows("nats.messages", Some(&name), payload.clone(), 100);
        let elapsed = started.elapsed();
        eprintln!("{payload}: {elapsed:?}");
        assert_eq!(seqs(&batch), wanted.collect::<Vec<_>>(), "{payload}");
        assert!(elapsed < Duration::from_millis(1_500), "{payload}: {elapsed:?}");
    }
    near.do_("stream_delete", Some(&name), json!({}));
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn the_address_server_is_tried_before_the_ones_listed() {
    let server = |uri: &str| {
        let mut live = Live::open(uri);
        let (_, info) = live.rows("nats.info", None, json!({}), 0);
        let names = column(&info, "name");
        column(&info, "value")[names.iter().position(|n| n == "server_id").unwrap()].clone()
    };
    let first = server(&plain_uri());
    // Picked at random, twenty connections would all reach the first one time in a million.
    for _ in 0..20 {
        assert_eq!(server(&format!("nats://{}:63000?servers={}:63001", host(), host())), first);
    }
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_key_page_stops_at_its_byte_budget_and_the_next_one_goes_on() {
    let mut live = Live::open(&plain_uri());
    let bucket = unique();
    live.do_("kv_create_bucket", Some(&bucket), json!({"config": {"history": 1, "storage": "memory"}}));
    // 600 values of 40 KiB, none cut in the grid: 24 MiB, more than a page holds.
    let value = "v".repeat(40 << 10);
    for n in 0..600 {
        live.do_("kv_put", Some(&bucket), json!({"key": format!("k{n:03}"), "data": value}));
    }
    let (page, first) = live.rows("nats.kv_keys", Some(&bucket), json!({}), 1_000);
    assert!(page.flags.truncated);
    let rows = first.num_rows();
    assert!((350..450).contains(&rows), "{rows}");
    let after = *seqs_of(&first, "revision").last().unwrap();
    let (page, rest) = live.rows("nats.kv_keys", Some(&bucket), json!({"after_seq": after}), 1_000);
    assert!(!page.flags.truncated);
    let mut keys = column(&first, "key");
    keys.extend(column(&rest, "key"));
    assert_eq!(keys, (0..600).map(|n| format!("k{n:03}")).collect::<Vec<_>>());
    live.do_("kv_delete_bucket", Some(&bucket), json!({}));
}

#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_bucket_that_removes_messages_by_retention_is_listed_without_a_consumer() {
    let mut live = Live::open(&plain_uri());
    for retention in ["interest", "workqueue"] {
        let bucket = unique();
        let stream = format!("KV_{bucket}");
        live.do_("stream_create", Some(&stream), json!({"config": {"subjects": [format!("$KV.{bucket}.>")], "storage": "memory", "retention": retention, "max_msgs_per_subject": 1}}));
        live.do_("consumer_create", Some(&stream), json!({"config": {"durable_name": "keeper", "ack_policy": "explicit", "deliver_policy": "all"}}));
        for key in ["a", "b", "c"] {
            live.do_("kv_put", Some(&bucket), json!({"key": key, "data": key}));
        }
        let (page, first) = live.rows("nats.kv_keys", Some(&bucket), json!({}), 2);
        assert_eq!((column(&first, "key"), page.flags.truncated), (vec!["a".to_owned(), "b".to_owned()], true), "{retention}");
        let after = *seqs_of(&first, "revision").last().unwrap();
        let (page, rest) = live.rows("nats.kv_keys", Some(&bucket), json!({"after_seq": after}), 2);
        assert_eq!((column(&rest, "value"), page.flags.truncated), (vec!["c".to_owned()], false), "{retention}");
        let (_, consumers) = live.rows("nats.consumers", Some(&stream), json!({}), 0);
        assert_eq!((column(&consumers, "pending"), column(&consumers, "delivered")), (vec!["3".to_owned()], vec!["0".to_owned()]), "{retention}");
        live.do_("stream_delete", Some(&stream), json!({}));
    }
}

/// A mirror says whose subjects it holds by what it holds: no other stream has to be asked about, and none that may not be.
#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_mirrored_bucket_is_listed_without_asking_about_its_origin() {
    let mut admin = Live::open(&format!("nats://admin:admin@{}:63030", host()));
    // `mirrorer` may not ask about this one.
    let sealed = "txlive_sealed";
    let (origin, top) = (unique(), unique());
    let _ = admin.mutate("kv_delete_bucket", Some(sealed), json!({}));
    admin.do_("kv_create_bucket", Some(&origin), json!({"config": {"storage": "memory"}}));
    admin.do_("kv_put", Some(&origin), json!({"key": "a", "data": "one"}));
    let mirror = |name: String, of: String| {
        rt().block_on(async {
            let context = async_nats::jetstream::new(async_nats::ConnectOptions::with_user_and_password("admin".into(), "admin".into()).connect(format!("{}:63030", host())).await.unwrap());
            let config = async_nats::jetstream::kv::Config {
                bucket: name,
                storage: async_nats::jetstream::stream::StorageType::Memory,
                mirror: Some(async_nats::jetstream::stream::Source { name: of, ..Default::default() }),
                ..Default::default()
            };
            context.create_key_value(config).await.unwrap();
        });
        std::thread::sleep(Duration::from_millis(1000));
    };
    mirror(sealed.to_owned(), origin.clone());
    mirror(top.clone(), format!("KV_{sealed}"));
    let mut live = Live::open(&format!("nats://mirrorer:mirrorer@{}:63030", host()));
    let started = Instant::now();
    let (page, keys) = live.rows("nats.kv_keys", Some(&top), json!({}), 0);
    assert_eq!((column(&keys, "key"), column(&keys, "value"), page.flags.truncated), (vec!["a".to_owned()], vec!["one".to_owned()], false));
    let (_, history) = live.rows("nats.kv_history", Some(&top), json!({"key": "a"}), 0);
    assert_eq!(column(&history, "value"), ["one"]);
    assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
    for bucket in [top.as_str(), sealed, origin.as_str()] {
        admin.do_("kv_delete_bucket", Some(bucket), json!({}));
    }
}

/// An account that may not delete consumers leaves them to the server: a page does not wait for each.
#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_page_back_does_not_wait_for_consumers_it_may_not_delete() {
    let mut admin = Live::open(&format!("nats://admin:admin@{}:63030", host()));
    let name = unique();
    admin.do_("stream_create", Some(&name), json!({"config": {"subjects": [format!("ok.{name}.>")], "storage": "memory"}}));
    // Three matches far below many others: the window is searched for over several counts.
    for n in 0..3 {
        publish(&mut admin, &format!("ok.{name}.rare"), &n.to_string());
    }
    let client = rt().block_on(async_nats::ConnectOptions::with_user_and_password("admin".into(), "admin".into()).connect(format!("{}:63030", host()))).unwrap();
    rt().block_on(async {
        for _ in 0..20_000 {
            client.publish(format!("ok.{name}.other"), "x".into()).await.unwrap();
        }
        client.flush().await.unwrap();
    });
    wait_for_messages(&mut admin, &name, 20_003);
    let mut live = Live::open(&format!("nats://nodelete:nodelete@{}:63030", host()));
    let started = Instant::now();
    let (page, rare) = live.rows("nats.messages", Some(&name), json!({"subject": format!("ok.{name}.rare")}), 100);
    assert_eq!((seqs(&rare), page.flags.truncated), (vec![1, 2, 3], false));
    // One wait is allowed for the first delete that is refused, and it is refused at once.
    assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
    admin.do_("stream_delete", Some(&name), json!({}));
}

/// A stream that takes one consumer can still be paged back: a page holds one at a time.
#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_stream_with_room_for_one_consumer_is_paged_back() {
    let mut live = Live::open(&plain_uri());
    let name = unique();
    live.do_("stream_create", Some(&name), json!({"config": {"subjects": [format!("{name}.>")], "storage": "memory", "max_consumers": 1}}));
    send_many(&format!("{name}.a"), "x", 2_000);
    wait_for_messages(&mut live, &name, 2_000);
    for (payload, wanted, more) in [
        (json!({}), 1_901..=2_000u64, true),
        (json!({"before_seq": 1_001}), 901..=1_000, true),
        (json!({"before_seq": 5_000}), 1_901..=2_000, true),
        (json!({"before_seq": 51}), 1..=50, false),
    ] {
        let (page, batch) = live.rows("nats.messages", Some(&name), payload.clone(), 100);
        assert_eq!((seqs(&batch), page.flags.truncated), (wanted.collect::<Vec<_>>(), more), "{payload}");
    }
    live.do_("stream_delete", Some(&name), json!({}));
}

/// The new version is stored before the old one's chunks are purged: a purge that is refused does not undo the upload.
#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn an_upload_whose_old_chunks_cannot_be_purged_says_it_was_uploaded() {
    let mut admin = Live::open(&format!("nats://admin:admin@{}:63030", host()));
    let store = unique();
    admin.do_("object_create_store", Some(&store), json!({"config": {"storage": "memory"}}));
    let folder = std::env::temp_dir().join(format!("tablex-nats-live-purge-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let source = folder.join("source");
    let mut live = Live::open(&format!("nats://nopurge:nopurge@{}:63030", host()));
    let upload = json!({"name": "a", "source": source.to_string_lossy()});
    std::fs::write(&source, b"first").unwrap();
    assert_eq!(live.do_("object_put", Some(&store), upload.clone()), 1);
    std::fs::write(&source, b"the second version").unwrap();
    let started = Instant::now();
    let (code, message) = rejected(live.mutate("object_put", Some(&store), upload).map(|_| ()));
    assert_eq!(code, "mutation.partial", "{message}");
    assert!(message.contains("was uploaded") && message.contains("remain"), "{message}");
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    let copy = folder.join("copy");
    admin.rows("nats.object_get", Some(&store), json!({"name": "a", "destination": copy.to_string_lossy()}), 0);
    assert_eq!(std::fs::read(&copy).unwrap(), b"the second version");
    std::fs::remove_dir_all(&folder).ok();
    admin.do_("object_delete_store", Some(&store), json!({}));
}

/// A key with history, rewritten while it is listed, is one row.
#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_listing_of_a_busy_bucket_with_history_has_one_row_a_key() {
    const KEYS: usize = 2_000;
    let mut live = Live::open(&plain_uri());
    let bucket = unique();
    live.do_("kv_create_bucket", Some(&bucket), json!({"config": {"history": 2, "storage": "memory"}}));
    let client = raw(63000);
    rt().block_on(async {
        for n in 0..KEYS {
            client.publish(format!("$KV.{bucket}.k{n:04}"), "0".into()).await.unwrap();
        }
        client.flush().await.unwrap();
    });
    wait_for_messages(&mut live, &format!("KV_{bucket}"), KEYS);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writers: Vec<_> = (0..4)
        .map(|writer| {
            let (stop, client, bucket) = (Arc::clone(&stop), raw(63000), bucket.clone());
            rt().spawn(async move {
                // Not waiting for acknowledgements: keys are rewritten while a listing of them is under way.
                let mut n = writer * 537;
                while !stop.load(Ordering::Relaxed) {
                    for _ in 0..32 {
                        n = (n + 7) % KEYS;
                        client.publish(format!("$KV.{bucket}.k{n:04}"), "1".into()).await.unwrap();
                    }
                    client.flush().await.unwrap();
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
        })
        .collect();
    let mut twice = 0;
    for _ in 0..50 {
        let (_, batch) = live.rows("nats.kv_keys", Some(&bucket), json!({}), 10_000);
        let mut keys = column(&batch, "key");
        let rows = keys.len();
        keys.sort();
        keys.dedup();
        twice += rows - keys.len();
    }
    stop.store(true, Ordering::Relaxed);
    for writer in writers {
        rt().block_on(writer).unwrap();
    }
    assert_eq!(twice, 0, "rows for a key that had one already");
    live.do_("kv_delete_bucket", Some(&bucket), json!({}));
}

/// A page back from the newest sequence while the stream is written: the second count is skipped at first, and what the first one
/// then over-counts must not have the window creep back a message at a time. Over a slow link, so that more than a window is
/// written between the look at the stream and the count.
#[test]
#[ignore = "needs the live NATS containers (see the top of this file)"]
fn a_page_back_from_the_end_of_a_busy_stream_is_quick() {
    let mut near = Live::open(&plain_uri());
    let stream = Stream::new(&mut near);
    let name = stream.name.clone();
    send_many(&format!("{name}.a"), "x", 2_000);
    wait_for_messages(&mut near, &name, 2_000);
    let link = Relay::start(63000, Duration::from_millis(10));
    let mut far = Live::open(&format!("nats://127.0.0.1:{}", link.port));
    // Some 200 000 messages a second: thousands in one round trip of the link, where the page's window holds 404.
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer = {
        let (stop, client, subject) = (Arc::clone(&stop), raw(63000), format!("{name}.a"));
        rt().spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(5));
            // Bounded: a test that waits long must not fill the server.
            for _ in 0..3_000 {
                tick.tick().await;
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                for _ in 0..1_000 {
                    client.publish(subject.clone(), "y".into()).await.unwrap();
                }
                client.flush().await.unwrap();
            }
        })
    };
    std::thread::sleep(Duration::from_millis(200));
    let held = |near: &mut Live| stream_value(near, &name, "last_seq").parse::<u64>().unwrap();
    let written = held(&mut near) - 2_000;
    let started = Instant::now();
    // Below a sequence the stream has not reached: the page ends where the stream does when the driver looks at it.
    let before = 1_000_000_000u64;
    let (_, batch) = far.rows("nats.messages", Some(&name), json!({"before_seq": before}), 100);
    let elapsed = started.elapsed();
    stop.store(true, Ordering::Relaxed);
    rt().block_on(writer).unwrap();
    eprintln!("a page back from a busy end: {elapsed:?}; {written} written in the first 200 ms, {} by the end", held(&mut near) - 2_000);
    // Fewer than a window in a round trip would not tell the two apart.
    assert!(written > 10_000, "the writer is too slow for the test to say anything: {written}");
    let got = seqs(&batch);
    assert_eq!(got.len(), 100);
    assert!(elapsed < Duration::from_secs(10), "{elapsed:?}");
}
