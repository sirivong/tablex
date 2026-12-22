//! Live tests: the release dylib is loaded through the real host loader and driven against real
//! NATS servers (dedicated test containers: the tests create and delete streams, buckets and
//! stores of their own, named `txlive_<pid>_<n>`, and never touch anything else).
//!
//! ```text
//! docker run -d --name tablex-live-nats-js -p 127.0.0.1:63000:4222 nats:2 -js
//! docker run -d --name tablex-live-nats-pass -p 127.0.0.1:63010:4222 nats:2 -js --user alice --pass s3cret
//! docker run -d --name tablex-live-nats-token -p 127.0.0.1:63011:4222 nats:2 -js --auth tok3n
//! # NKey: `nk -gen user -pubout` prints the seed and the public key; the server's authorization
//! # lists the public key, the seed is in TABLEX_TEST_NATS_NKEY_SEED
//! docker run -d --name tablex-live-nats-nkey -p 127.0.0.1:63012:4222 -v $DIR/nkey.conf:/nats.conf:ro nats:2 -c /nats.conf
//! # TLS: $DIR holds ca.pem, server.pem/.key (SAN localhost, 127.0.0.1), client.pem/.key
//! docker run -d --name tablex-live-nats-tls  -p 127.0.0.1:63020:4222 -v $DIR:/certs:ro nats:2 -c /certs/tls.conf
//! docker run -d --name tablex-live-nats-mtls -p 127.0.0.1:63021:4222 -v $DIR:/certs:ro nats:2 -c /certs/mtls.conf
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
fn an_account_without_jetstream_still_lists_the_server() {
    // Core NATS still answers `nats.info`; JetStream's absence is a value, not a failure.
    let mut live = Live::open(&plain_uri());
    let (_, info) = live.rows("nats.info", None, json!({}), 0);
    assert!(info.num_rows() > 10);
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
    let stream = big_stream(&mut live, 30_000);
    let operation = live.session.begin_operation().unwrap();
    let id = operation.id();
    let request = json!({"kind": "nats.messages", "operation_id": id.0, "database": null, "object": stream.name, "offset": 0, "limit": 10_000, "payload": {"start": "first"}});
    let runner = live.session.query_runner().unwrap();
    let thread = std::thread::spawn(move || runner.open_query(&request.to_string()));
    std::thread::sleep(Duration::from_millis(3));
    let started = Instant::now();
    live.handle.cancel_operation(live.session.connection_id(), &CancelRequest { operation_id: id }).expect("cancel");
    // Either it was cancelled, or it had finished by then: never a hang.
    match thread.join().unwrap() {
        Ok(_) => {}
        Err(error) => assert_eq!(rejected::<()>(Err(error)).0, "query.cancelled"),
    }
    assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
    drop(operation);
    // The consumer of a browse that was dropped is deleted from the drop.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (_, consumers) = live.rows("nats.consumers", Some(&stream.name), json!({}), 0);
        if consumers.num_rows() == 0 {
            break;
        }
        assert!(Instant::now() < deadline, "a consumer is left behind");
        std::thread::sleep(Duration::from_millis(100));
    }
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
