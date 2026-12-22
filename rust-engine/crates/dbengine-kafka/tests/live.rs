//! Live tests against dedicated Kafka brokers (never a real cluster: the tests create and delete topics and groups, and one fills a
//! topic with 300 000 messages and one with 1 GB). They are `#[ignore]`d like the other drivers' live tests. `tests/live-brokers.sh` starts the two
//! containers they need (`apache/kafka:4.0.0`, KRaft, one node each) and prints the environment:
//!
//! ```text
//! rust-engine/crates/dbengine-kafka/tests/live-brokers.sh        # prints the `export ...` line
//! eval "$(... the line ...)"
//! cargo test -p dbengine-kafka --test live -- --ignored --nocapture --test-threads=1
//! rust-engine/crates/dbengine-kafka/tests/live-brokers.sh stop
//! ```
//!
//! * `TABLEX_KAFKA_URL`: the plain broker, `kafka://127.0.0.1:64000`.
//! * `TABLEX_KAFKA_CONTAINER`: its container, in which the tests run Kafka's own command line tools (a real consumer of either
//!   protocol for the group tests, the producer benchmark for compression and a large topic; they reach the broker on its `INTERNAL`
//!   listener, `localhost:9094`). Without it those tests are skipped.
//! * `TABLEX_KAFKA_CERTS`: the directory of the certificates of the second broker (`ca.pem`, `client.pem`, `client.key`), which has
//!   SASL_SSL on 64011 (user `alice` / `alice-secret`: PLAIN, SCRAM-SHA-256, SCRAM-SHA-512) and SSL with a required client certificate
//!   on 64012. Its server certificate names `localhost` only, which is also what it advertises. Without it those tests are skipped.

use engine_driver_api::QueryPage;
use engine_driver_conformance::build_release_dylib;
use engine_driver_conformance::harness::{Conn, Ctx, Failure};
use engine_driver_conformance::{MutationTarget, Scratch, SqlFixture};
use engine_driver_host::LoaderError;
use serde_json::{json, Value};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// The harness wants a SQL fixture to load a driver; nothing of it is used (no scratch, no admin).
struct Bare;

impl SqlFixture for Bare {
    fn label(&self) -> &str {
        "kafka"
    }
    fn driver_id(&self) -> &str {
        "kafka"
    }
    fn identifier_quote(&self) -> &str {
        "\""
    }
    fn supports_schemas(&self) -> bool {
        true
    }
    fn current_database_query(&self) -> String {
        "SHOW CLUSTER".into()
    }
    fn create_scratch(&self, _: &Scratch) -> Vec<String> {
        Vec::new()
    }
    fn drop_scratch(&self, _: &Scratch) -> Vec<String> {
        Vec::new()
    }
    fn create_tables(&self, _: &Scratch) -> Vec<String> {
        Vec::new()
    }
    fn table(&self, _: &Scratch, table: &str) -> String {
        table.to_owned()
    }
    fn numbers(&self, _: u64) -> String {
        "SHOW TOPICS".into()
    }
    fn slow_query(&self, _: u32) -> String {
        "SHOW TOPICS".into()
    }
    fn backend_id_query(&self) -> String {
        "SHOW CLUSTER".into()
    }
    fn interrupt_backend_statement(&self, _: &str) -> String {
        "SHOW CLUSTER".into()
    }
    fn write_statements(&self, _: &Scratch) -> Vec<String> {
        Vec::new()
    }
    fn write_returning_statements(&self, _: &Scratch) -> Vec<String> {
        Vec::new()
    }
    fn grant_statement(&self, _: &Scratch) -> String {
        "SHOW CLUSTER".into()
    }
    fn navigator_tables_request(&self, _: &Scratch) -> Value {
        json!({})
    }
    fn object_ref(&self, _: &Scratch, table: &str) -> engine_driver_api::sql::SqlObjectRef {
        engine_driver_api::sql::SqlObjectRef { database: None, schema: None, object: table.to_owned() }
    }
    fn mutation_target(&self, _: &Scratch, table: &str) -> MutationTarget {
        MutationTarget { database: None, object: table.to_owned(), identity: json!({}) }
    }
    fn drop_database(&self, _: &str) -> Vec<String> {
        Vec::new()
    }
}

fn url() -> String {
    std::env::var("TABLEX_KAFKA_URL").expect("set TABLEX_KAFKA_URL (see the top of this file)")
}

fn container() -> Option<String> {
    std::env::var("TABLEX_KAFKA_CONTAINER").ok().filter(|name| !name.is_empty())
}

fn load(uri: &str) -> Ctx<'static> {
    let dylib = build_release_dylib(&Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"), "dbengine_kafka", &[])
        .expect("build the driver");
    Ctx::load_bare(&dylib, uri, &Bare).expect("load the driver")
}

fn ok<T>(result: Result<T, Failure>) -> T {
    match result {
        Ok(value) => value,
        Err(Failure::Fail(message) | Failure::Skip(message)) => panic!("{message}"),
    }
}

/// `(code, retryable, message)` of a rejected call.
fn rejected<T: std::fmt::Debug>(result: Result<T, LoaderError>) -> (String, bool, String) {
    match result {
        Err(LoaderError::DriverRejected { code, message, retryable }) => (code, retryable, message),
        other => panic!("expected a rejection, got {other:?}"),
    }
}

fn unique() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!("{}_{}", std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

fn cells(conn: &mut Conn<'_>, page: &QueryPage) -> Vec<Vec<String>> {
    let columns = page.columns.len() as u64;
    let mut rows = vec![vec![String::new(); page.columns.len()]; page.row_count as usize];
    if page.row_count > 0 && columns > 0 {
        let batch = conn.session.render_cell_batch(page.page_id, 0, page.row_count, 0, columns).expect("render");
        for index in 0..batch.cell_count() {
            if let Some(cell) = batch.cell(index) {
                rows[cell.row as usize][cell.column as usize] = cell.text;
            }
        }
    }
    rows
}

/// Rows of a command (confirmed, so a change runs) as text.
fn run(conn: &mut Conn<'_>, text: &str) -> Vec<Vec<String>> {
    let page = conn.open_page(text, 0, 1000, true).unwrap_or_else(|error| panic!("`{text}`: {error}"));
    cells(conn, &page)
}

fn page(conn: &mut Conn<'_>, text: &str, offset: u64, limit: u64) -> (QueryPage, Vec<Vec<String>>) {
    let page = conn.open_page(text, offset, limit, false).unwrap_or_else(|error| panic!("`{text}`: {error}"));
    let rows = cells(conn, &page);
    (page, rows)
}

/// A topic the test deletes first and last.
struct Topic<'a> {
    ctx: &'a Ctx<'a>,
    name: String,
}

impl<'a> Topic<'a> {
    fn new(ctx: &'a Ctx<'a>, conn: &mut Conn<'_>, partitions: u32, extra: &str) -> Self {
        let name = format!("txlive_{}", unique());
        run(conn, &format!("CREATE TOPIC {name} PARTITIONS {partitions} {extra}"));
        // The topic is visible in the metadata of every broker a moment after it was created.
        Self { ctx, name }
    }
}

impl Drop for Topic<'_> {
    fn drop(&mut self) {
        if let Ok(mut conn) = self.ctx.connect() {
            let _ = conn.exec(&format!("DELETE TOPIC {}", self.name));
        }
    }
}

/// A child process that is killed when the test ends, however it ends (a left-over `docker exec` would keep the file descriptors of
/// the test run open).
struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn docker(container: &str, args: &[&str]) -> std::process::Output {
    Command::new("docker").arg("exec").arg(container).args(args).output().expect("docker")
}

#[test]
#[ignore = "needs a Kafka broker: see the top of this file"]
fn the_cluster_has_an_id_a_controller_and_its_brokers() {
    let ctx = load(&url());
    let mut conn = ok(ctx.connect());
    let summary = run(&mut conn, "SHOW CLUSTER");
    let value = |name: &str| summary.iter().find(|row| row[0] == name).map(|row| row[1].clone()).unwrap_or_else(|| panic!("{name} in {summary:?}"));
    assert!(!value("cluster_id").is_empty());
    assert_eq!(value("brokers"), "1");
    assert!(value("controller").starts_with("1 ("), "{}", value("controller"));
    assert!(value("version").starts_with("Kafka "), "{}", value("version"));
    let brokers = run(&mut conn, "SHOW BROKERS");
    assert_eq!(brokers.len(), 1);
    assert_eq!((brokers[0][0].as_str(), brokers[0][4].as_str()), ("1", "true"));
}

#[test]
#[ignore = "needs a Kafka broker: see the top of this file"]
fn a_wrong_address_or_an_unknown_parameter_fails_the_connect() {
    let ctx = load(&url());
    for (uri, expected) in [
        ("kafka://127.0.0.1:1?connect_timeout=2", "cannot connect to 127.0.0.1:1"),
        ("kafka://127.0.0.1:1?acks=all", "acks"),
        ("redis://127.0.0.1:64000", "kafka://"),
    ] {
        match ctx.connect_to(uri) {
            Err(Failure::Fail(message) | Failure::Skip(message)) => assert!(message.contains(expected), "{uri}: {message}"),
            Ok(_) => panic!("{uri} connected"),
        }
    }
}

#[test]
#[ignore = "needs a Kafka broker: see the top of this file"]
fn topics_are_created_changed_and_deleted_with_their_safeguards() {
    let ctx = load(&url());
    let mut conn = ok(ctx.connect());
    let topic = Topic::new(&ctx, &mut conn, 3, "CONFIG 'retention.ms' = '86400000', 'cleanup.policy' = 'compact'");
    let name = &topic.name;
    let listed = run(&mut conn, "SHOW TOPICS");
    assert!(listed.iter().any(|row| row[0] == *name && row[1] == "3"), "{listed:?}");
    // The internal topics are hidden.
    assert!(!listed.iter().any(|row| row[0].starts_with("__")), "{listed:?}");
    let partitions = run(&mut conn, &format!("DESCRIBE TOPIC {name}"));
    assert_eq!(partitions.len(), 3);
    assert_eq!((partitions[0][0].as_str(), partitions[0][2].as_str(), partitions[0][3].as_str()), ("0", "1", "1"));
    let configs = run(&mut conn, &format!("SHOW CONFIGS TOPIC {name}"));
    let config = |key: &str| configs.iter().find(|row| row[0] == key).cloned().unwrap_or_else(|| panic!("{key}"));
    assert_eq!(config("retention.ms")[1], "86400000");
    assert_eq!(config("retention.ms")[2], "DYNAMIC_TOPIC_CONFIG");
    assert_eq!(config("cleanup.policy")[1], "compact");
    // More partitions, never fewer.
    run(&mut conn, &format!("ALTER TOPIC {name} ADD PARTITIONS TO 5"));
    assert_eq!(run(&mut conn, &format!("DESCRIBE TOPIC {name}")).len(), 5);
    let (code, _, message) = rejected(conn.open_page(&format!("ALTER TOPIC {name} ADD PARTITIONS TO 2"), 0, 10, true));
    assert_eq!(code, "query.bad_request");
    assert!(message.contains("larger"), "{message}");
    // Configs: set, reset.
    run(&mut conn, &format!("ALTER TOPIC {name} SET CONFIG 'retention.ms' = '1000'"));
    let after = run(&mut conn, &format!("SHOW CONFIGS TOPIC {name}"));
    assert_eq!(after.iter().find(|row| row[0] == "retention.ms").unwrap()[1], "1000");
    run(&mut conn, &format!("ALTER TOPIC {name} RESET CONFIG 'retention.ms'"));
    let reset = run(&mut conn, &format!("SHOW CONFIGS TOPIC {name}"));
    assert_eq!(reset.iter().find(|row| row[0] == "retention.ms").unwrap()[2], "DEFAULT_CONFIG");
    // Creating it again is an error the broker names.
    let (code, _, _) = rejected(conn.open_page(&format!("CREATE TOPIC {name}"), 0, 10, true));
    assert_eq!(code, "kafka.topic_already_exists");
    // Deleting needs the confirmation, and a read-only connection refuses it.
    let (code, _, _) = rejected(conn.open_page(&format!("DELETE TOPIC {name}"), 0, 10, false));
    assert_eq!(code, "query.confirmation_required");
    let (code, _, _) = rejected(conn.open_page_with(&format!("DELETE TOPIC {name}"), 0, 10, json!({"read_only": true, "confirmed": true})));
    assert_eq!(code, "query.read_only_violation");
    assert!(run(&mut conn, "SHOW TOPICS").iter().any(|row| row[0] == *name));
    run(&mut conn, &format!("DELETE TOPIC {name}"));
    for _ in 0..50 {
        if !run(&mut conn, "SHOW TOPICS").iter().any(|row| row[0] == *name) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("the topic is still listed");
}

#[test]
#[ignore = "needs a Kafka broker: see the top of this file"]
fn messages_are_produced_and_browsed_newest_first_with_paging_filters_and_positions() {
    let ctx = load(&url());
    let mut conn = ok(ctx.connect());
    let topic = Topic::new(&ctx, &mut conn, 1, "");
    let name = &topic.name;
    for n in 0..25 {
        run(&mut conn, &format!("PRODUCE {name} KEY 'k{n}' VALUE '{{\"n\": {n}, \"even\": {}}}' HEADER 'seq' = '{n}'", n % 2 == 0));
    }
    // The newest first, 10 rows a page; the page says whether more follow.
    let (first, rows) = page(&mut conn, &format!("CONSUME {name}"), 0, 10);
    assert_eq!(rows.len(), 10);
    assert_eq!((rows[0][0].as_str(), rows[0][1].as_str(), rows[0][3].as_str()), ("0", "24", "k24"));
    assert!(first.flags.truncated);
    assert_eq!(first.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["partition", "offset", "timestamp", "key", "value", "headers"]);
    assert_eq!(first.columns[1].data_type, "bigint");
    assert_eq!(first.columns[2].data_type, "timestamp");
    assert_eq!(rows[0][4], r#"{"n": 24, "even": true}"#);
    assert_eq!(rows[0][5], r#"{"seq":"24"}"#);
    assert_eq!(first.total_count, Some(25));
    let (_, third) = page(&mut conn, &format!("CONSUME {name}"), 20, 10);
    assert_eq!(third.iter().map(|row| row[1].clone()).collect::<Vec<_>>(), ["4", "3", "2", "1", "0"]);
    let (last, _) = page(&mut conn, &format!("CONSUME {name}"), 20, 10);
    assert!(!last.flags.truncated);
    // Oldest first, from an offset, from a time.
    let (_, oldest) = page(&mut conn, &format!("CONSUME {name} FROM OLDEST"), 0, 3);
    assert_eq!(oldest.iter().map(|row| row[1].clone()).collect::<Vec<_>>(), ["0", "1", "2"]);
    let (_, from_offset) = page(&mut conn, &format!("CONSUME {name} FROM OFFSET 22"), 0, 100);
    assert_eq!(from_offset.iter().map(|row| row[1].clone()).collect::<Vec<_>>(), ["22", "23", "24"]);
    let (_, past) = page(&mut conn, &format!("CONSUME {name} FROM OFFSET 9999"), 0, 100);
    assert!(past.is_empty());
    let (_, future) = page(&mut conn, &format!("CONSUME {name} FROM TIMESTAMP '2100-01-01'"), 0, 100);
    assert!(future.is_empty());
    let (_, all) = page(&mut conn, &format!("CONSUME {name} FROM TIMESTAMP '1971-01-01'"), 0, 100);
    assert_eq!(all.len(), 25);
    // A text filter on the key and the value, newest first.
    let (_, matched) = page(&mut conn, &format!("CONSUME {name} FILTER 'K1'"), 0, 100);
    assert_eq!(matched.iter().map(|row| row[3].clone()).collect::<Vec<_>>(), ["k19", "k18", "k17", "k16", "k15", "k14", "k13", "k12", "k11", "k10", "k1"]);
    let (_, by_value) = page(&mut conn, &format!("CONSUME {name} FILTER '\"n\": 7,'"), 0, 100);
    assert_eq!(by_value.len(), 1);
    // A partition that is not there.
    let (code, _, message) = rejected(conn.open_page(&format!("CONSUME {name} PARTITION 4"), 0, 10, false));
    assert_eq!(code, "query.bad_request");
    assert!(message.contains("no partition 4"), "{message}");
    let (code, _, _) = rejected(conn.open_page("CONSUME txlive_no_such_topic", 0, 10, false));
    assert_eq!(code, "kafka.unknown_topic_or_partition");
    // The value of a JSON message is pretty in the detail panel, and a binary one is base64.
    let json_row = conn.session.inspect_row(first.page_id, 0).expect("inspect");
    let value = json_row.fields.iter().find(|field| field.name == "value").unwrap();
    assert_eq!(value.native_type, "json");
    assert!(value.display_text.contains("\n  \"n\": 24"), "{}", value.display_text);
    run(&mut conn, &format!("PRODUCE {name} KEY 'bin' VALUE BASE64 '/wA='"));
    let (binary, rows) = page(&mut conn, &format!("CONSUME {name} FILTER 'bin'"), 0, 10);
    assert_eq!(rows[0][4], "/wA=");
    let fields = conn.session.inspect_row(binary.page_id, 0).expect("inspect");
    assert_eq!(fields.fields.iter().find(|field| field.name == "value").unwrap().native_type, "base64");
    // A record with no value is a tombstone: NULL.
    run(&mut conn, &format!("PRODUCE {name} KEY 'gone'"));
    let (_, tombstone) = page(&mut conn, &format!("CONSUME {name} FILTER 'gone'"), 0, 10);
    assert_eq!(tombstone.len(), 1);
}

#[test]
#[ignore = "needs a Kafka broker: see the top of this file"]
fn messages_of_several_partitions_interleave_by_time_and_a_partition_can_be_chosen() {
    let ctx = load(&url());
    let mut conn = ok(ctx.connect());
    let topic = Topic::new(&ctx, &mut conn, 3, "");
    let name = &topic.name;
    for n in 0..30 {
        run(&mut conn, &format!("PRODUCE {name} PARTITION {} VALUE 'm{n}'", n % 3));
        std::thread::sleep(Duration::from_millis(2));
    }
    let (_, newest) = page(&mut conn, &format!("CONSUME {name}"), 0, 7);
    assert_eq!(newest.iter().map(|row| row[4].clone()).collect::<Vec<_>>(), ["m29", "m28", "m27", "m26", "m25", "m24", "m23"]);
    let (_, second) = page(&mut conn, &format!("CONSUME {name}"), 7, 7);
    assert_eq!(second.first().map(|row| row[4].as_str()), Some("m22"));
    let (_, one) = page(&mut conn, &format!("CONSUME {name} PARTITION 1 FROM OLDEST"), 0, 100);
    assert_eq!(one.len(), 10);
    assert!(one.iter().all(|row| row[0] == "1"));
    // The same key always lands on the same partition.
    for _ in 0..4 {
        run(&mut conn, &format!("PRODUCE {name} KEY 'same' VALUE 'x'"));
    }
    let (_, same) = page(&mut conn, &format!("CONSUME {name} FILTER 'same'"), 0, 100);
    assert_eq!(same.len(), 4);
    assert!(same.iter().all(|row| row[0] == same[0][0]));
    let described = run(&mut conn, &format!("DESCRIBE TOPIC {name}"));
    assert_eq!(described.iter().map(|row| row[6].parse::<i64>().unwrap()).sum::<i64>(), 34);
}

#[test]
#[ignore = "needs a Kafka broker: see the top of this file"]
fn a_group_with_no_member_has_lag_and_its_offsets_can_be_reset_then_deleted() {
    let ctx = load(&url());
    let mut conn = ok(ctx.connect());
    let topic = Topic::new(&ctx, &mut conn, 2, "");
    let name = &topic.name;
    for n in 0..20 {
        run(&mut conn, &format!("PRODUCE {name} PARTITION {} VALUE 'm{n}'", n % 2));
    }
    let group = format!("txlive_group_{}", unique());
    // A reset to an offset is the group's first commit.
    let reset = run(&mut conn, &format!("RESET GROUP {group} TOPIC {name} PARTITION 0 TO OFFSET 4"));
    assert_eq!(reset, [[name.as_str(), "0", "NULL", "4"]]);
    run(&mut conn, &format!("RESET GROUP {group} TOPIC {name} PARTITION 1 TO OFFSET 10"));
    let lag = run(&mut conn, &format!("LAG {group}"));
    assert_eq!(lag.len(), 3, "{lag:?}");
    assert_eq!((lag[0][1].as_str(), lag[0][2].as_str(), lag[0][3].as_str(), lag[0][4].as_str()), ("0", "4", "10", "6"));
    assert_eq!((lag[1][1].as_str(), lag[1][4].as_str()), ("1", "0"));
    assert_eq!((lag[2][0].as_str(), lag[2][4].as_str()), ("(total)", "6"));
    let groups = run(&mut conn, "SHOW GROUPS");
    let listed = groups.iter().find(|row| row[0] == group).unwrap_or_else(|| panic!("{groups:?}"));
    assert_eq!((listed[1].as_str(), listed[2].as_str()), ("Empty", ""));
    let described = run(&mut conn, &format!("DESCRIBE GROUP {group}"));
    assert_eq!((described[0][0].as_str(), described.len()), ("Empty", 1));
    // Earliest, latest, a time.
    let earliest = run(&mut conn, &format!("RESET GROUP {group} TOPIC {name} TO EARLIEST"));
    assert_eq!(earliest.iter().map(|row| row[3].clone()).collect::<Vec<_>>(), ["0", "0"]);
    assert_eq!(earliest[0][2], "4");
    let latest = run(&mut conn, &format!("RESET GROUP {group} TOPIC {name} TO LATEST"));
    assert_eq!(latest.iter().map(|row| row[3].clone()).collect::<Vec<_>>(), ["10", "10"]);
    let by_time = run(&mut conn, &format!("RESET GROUP {group} TOPIC {name} TO TIMESTAMP '1971-01-01'"));
    assert_eq!(by_time.iter().map(|row| row[3].clone()).collect::<Vec<_>>(), ["0", "0"]);
    let (_, _, message) = rejected(conn.open_page(&format!("RESET GROUP {group} TOPIC {name} TO OFFSET 99"), 0, 10, true));
    assert!(message.contains("outside partition"), "{message}");
    // Moving offsets is dangerous: it needs the confirmation.
    let (code, _, _) = rejected(conn.open_page(&format!("RESET GROUP {group} TOPIC {name} TO LATEST"), 0, 10, false));
    assert_eq!(code, "query.confirmation_required");
    run(&mut conn, &format!("DELETE GROUP {group}"));
    assert!(!run(&mut conn, "SHOW GROUPS").iter().any(|row| row[0] == group));
    let (code, _, _) = rejected(conn.open_page(&format!("LAG {group}"), 0, 10, false));
    assert_eq!(code, "kafka.group_id_not_found");
}

#[test]
#[ignore = "needs a Kafka broker and its container: see the top of this file"]
fn a_group_with_a_consumer_has_members_an_assignment_and_refuses_a_reset() {
    a_group_with_a_consumer("classic");
}

/// Kafka 4 groups of the new consumer protocol (KIP-848) are described by their own request: the classic one says `Dead` for them,
/// and a reset must still be refused while the group has a member.
#[test]
#[ignore = "needs a Kafka broker and its container: see the top of this file"]
fn a_group_of_the_new_consumer_protocol_has_members_an_assignment_and_refuses_a_reset() {
    a_group_with_a_consumer("consumer");
}

fn a_group_with_a_consumer(protocol: &str) {
    let Some(container) = container() else { return eprintln!("TABLEX_KAFKA_CONTAINER is not set: skipped") };
    let ctx = load(&url());
    let mut conn = ok(ctx.connect());
    let topic = Topic::new(&ctx, &mut conn, 2, "");
    let name = &topic.name;
    for n in 0..10 {
        run(&mut conn, &format!("PRODUCE {name} PARTITION {} VALUE 'm{n}'", n % 2));
    }
    let group = format!("txlive_member_{}", unique());
    // One real consumer reads three messages and commits.
    let mut consumer = Reaped(Command::new("docker")
        .args(["exec", &container, "/opt/kafka/bin/kafka-console-consumer.sh", "--bootstrap-server", "localhost:9094", "--topic", name, "--group", &group, "--from-beginning", "--max-messages", "11", "--consumer-property", &format!("group.protocol={protocol}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("docker"));
    let started = Instant::now();
    let mut stable = false;
    while started.elapsed() < Duration::from_secs(40) {
        let rows = run(&mut conn, &format!("DESCRIBE GROUP {group}"));
        if rows.first().is_some_and(|row| row[0] == "Stable" && !row[4].is_empty()) {
            let member = &rows[0];
            assert_eq!(member[1], "consumer");
            assert!(!member[0].is_empty() && member[3] == "1", "{member:?}");
            assert!(member[5].contains("console-consumer"), "{member:?}");
            assert!(member[7].starts_with(&format!("{name}[")), "{member:?}");
            stable = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    assert!(stable, "the consumer never joined the group");
    // It has read everything: no lag, and its client is named on each partition.
    let mut caught_up = false;
    for _ in 0..40 {
        let lag = run(&mut conn, &format!("LAG {group}"));
        if lag.len() == 3 && lag[2][4] == "0" && lag[0][2] == "5" {
            assert!(lag[0][5].contains("console-consumer"), "{lag:?}");
            caught_up = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    assert!(caught_up, "the group never committed");
    let (code, _, message) = rejected(conn.open_page(&format!("RESET GROUP {group} TOPIC {name} TO EARLIEST"), 0, 10, true));
    assert_eq!(code, "kafka.group_not_empty");
    assert!(message.contains("stop its consumers"), "{message}");
    // It stops after its eleventh message (it leaves the group then): send it.
    run(&mut conn, &format!("PRODUCE {name} PARTITION 0 VALUE 'last'"));
    let _ = consumer.0.wait();
    // Once the consumer left, the reset runs, and what is behind shows as lag.
    for _ in 0..60 {
        if run(&mut conn, &format!("DESCRIBE GROUP {group}"))[0][0] == "Empty" {
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    run(&mut conn, &format!("RESET GROUP {group} TOPIC {name} TO EARLIEST"));
    assert_eq!(run(&mut conn, &format!("LAG {group}")).last().unwrap()[4], "11");
    run(&mut conn, &format!("DELETE GROUP {group}"));
}

#[test]
#[ignore = "needs a Kafka broker: see the top of this file"]
fn the_navigator_lists_the_cluster_its_schemas_topics_groups_brokers_and_columns() {
    let ctx = load(&url());
    let mut conn = ok(ctx.connect());
    let topic = Topic::new(&ctx, &mut conn, 2, "");
    let name = &topic.name;
    let databases = ok_nav(&mut conn, json!({"limit": 0}));
    assert_eq!(databases.nodes.len(), 1);
    assert_eq!(databases.nodes[0].kind, "database");
    let database = databases.nodes[0].label.clone();
    // The cluster is the one database, called `cluster`; its id is the subtitle.
    assert_eq!(database, "cluster");
    assert!(databases.nodes[0].subtitle.as_deref().is_some_and(|id| !id.is_empty()));
    let schemas = ok_nav(&mut conn, json!({"database": database, "payload": {"database": database}, "limit": 0}));
    assert_eq!(schemas.nodes.iter().map(|node| node.label.as_str()).collect::<Vec<_>>(), ["topics", "groups", "brokers"]);
    assert!(schemas.nodes.iter().all(|node| node.kind == "schema"));
    let request = |schema: &str, extra: Value| {
        let mut payload = json!({"database": database, "schema": schema});
        payload.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        json!({"database": database, "payload": payload, "limit": 0})
    };
    let topics = ok_nav(&mut conn, request("topics", json!({})));
    let node = topics.nodes.iter().find(|node| node.label == *name).expect("the topic");
    assert_eq!((node.kind.as_str(), node.subtitle.as_deref()), ("table", Some("2 partitions")));
    assert_eq!(node.payload, json!({"database": database, "schema": "topics", "object": name}));
    assert!(node.actions.contains(&"describe".to_owned()));
    assert!(!topics.nodes.iter().any(|node| node.label.starts_with("__")), "internal topics are hidden");
    let internal = ok_nav(&mut conn, request("topics", json!({"system": true})));
    assert!(internal.nodes.iter().any(|node| node.label == "__consumer_offsets"));
    let filtered = ok_nav(&mut conn, request("topics", json!({"filter": name.to_uppercase()})));
    assert_eq!(filtered.nodes.len(), 1);
    let limited = ok_nav(&mut conn, json!({"database": database, "payload": {"database": database, "schema": "topics", "filter": "txlive_"}, "limit": 1}));
    assert!(limited.nodes.len() == 1 || limited.next_cursor.is_none());
    let brokers = ok_nav(&mut conn, request("brokers", json!({})));
    assert_eq!(brokers.nodes.iter().map(|node| node.label.as_str()).collect::<Vec<_>>(), ["1"]);
    assert!(ok_nav(&mut conn, request("topics", json!({"kind": "function"}))).nodes.is_empty());
    let columns = ok_nav(&mut conn, request("topics", json!({"object": name})));
    assert_eq!(columns.nodes.iter().map(|node| node.label.as_str()).collect::<Vec<_>>(), ["partition", "offset", "timestamp", "key", "value", "headers"]);
    assert!(columns.nodes.iter().all(|node| node.kind == "column"));
    // The properties of a topic: the columns, the key of a message and the command that makes it.
    let properties = conn.describe(&json!({"database": database, "schema": "topics", "object": name})).expect("describe");
    assert_eq!(properties["columns"].as_array().unwrap().len(), 6);
    assert_eq!(properties["keys"][0]["columns"], json!(["partition", "offset"]));
    let ddl = properties["ddl"].as_str().expect("ddl");
    assert!(ddl.starts_with(&format!("CREATE TOPIC {name} PARTITIONS 2 REPLICATION 1")), "{ddl}");
    let (code, _, _) = rejected(conn.describe(&json!({"database": database, "schema": "queues", "object": "x"})));
    assert_eq!(code, "describe.bad_request");
    let (code, _, _) = rejected(conn.describe(&json!({"database": database, "schema": "topics", "object": "x", "kind": "function"})));
    assert_eq!(code, "describe.bad_request");
}

fn ok_nav(conn: &mut Conn<'_>, request: Value) -> engine_driver_api::NavigatorPage {
    conn.nav(&request).unwrap_or_else(|error| panic!("{request}: {error}"))
}

#[test]
#[ignore = "needs a Kafka broker and its container: see the top of this file"]
fn compressed_messages_of_every_codec_are_read() {
    let Some(container) = container() else { return eprintln!("TABLEX_KAFKA_CONTAINER is not set: skipped") };
    let ctx = load(&url());
    let mut conn = ok(ctx.connect());
    let topic = Topic::new(&ctx, &mut conn, 1, "");
    let name = &topic.name;
    for codec in ["gzip", "snappy", "lz4", "zstd"] {
        let output = docker(
            &container,
            &["/opt/kafka/bin/kafka-producer-perf-test.sh", "--topic", name, "--num-records", "100", "--record-size", "200", "--throughput", "-1", "--producer-props", "bootstrap.servers=localhost:9094", &format!("compression.type={codec}"), "linger.ms=50"],
        );
        assert!(output.status.success(), "{codec}: {}", String::from_utf8_lossy(&output.stderr));
    }
    let (_, rows) = page(&mut conn, &format!("CONSUME {name} FROM OLDEST"), 0, 1000);
    assert_eq!(rows.len(), 400);
    assert!(rows.iter().all(|row| row[4].len() == 200), "{:?}", rows.iter().find(|row| row[4].len() != 200));
    assert_eq!(rows.last().unwrap()[1], "399");
}

#[test]
#[ignore = "needs a Kafka broker and its container: see the top of this file"]
fn a_scan_of_a_large_topic_reads_only_the_page_and_a_cancel_stops_a_slow_one() {
    let Some(container) = container() else { return eprintln!("TABLEX_KAFKA_CONTAINER is not set: skipped") };
    let ctx = load(&url());
    let mut conn = ok(ctx.connect());
    let topic = Topic::new(&ctx, &mut conn, 3, "");
    let name = &topic.name;
    let output = docker(
        &container,
        &["/opt/kafka/bin/kafka-producer-perf-test.sh", "--topic", name, "--num-records", "300000", "--record-size", "1000", "--throughput", "-1", "--producer-props", "bootstrap.servers=localhost:9094"],
    );
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    // The newest page reads only the page.
    let started = Instant::now();
    let (first, rows) = page(&mut conn, &format!("CONSUME {name}"), 0, 200);
    assert_eq!(rows.len(), 200);
    assert!(first.flags.truncated);
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
    assert_eq!(first.total_count, Some(300_000));
    // A filter nothing matches reads one partition (about 100 MB) whole and finds nothing: not cut, nothing more to show.
    let (none, rows) = page(&mut conn, &format!("CONSUME {name} PARTITION 0 FILTER 'no-such-text'"), 0, 10);
    assert!(rows.is_empty() && !none.flags.truncated, "{:?}", none.flags);
    // On all three (300 MB) it stops at the budget of 256 MiB, and with nothing to show it says why.
    let (code, _, message) = rejected(conn.open_page(&format!("CONSUME {name} FILTER 'no-such-text'"), 0, 10, false));
    assert_eq!(code, "kafka.read_stopped_early", "{message}");
    assert!(message.contains("256 MiB"), "{message}");
    // A page deeper than one request reads is refused with the way out.
    let (code, _, message) = rejected(conn.open_page(&format!("CONSUME {name}"), 200_000, 200, false));
    assert_eq!(code, "query.not_pageable");
    assert!(message.contains("FROM OFFSET"), "{message}");
    // A broker that throttles the client (a byte-rate quota of 2 MB/s on its id) makes the same
    // scan slow: it is cancelled at once, the connection stays good, and the quota goes away.
    let alter = |args: &[&str]| {
        let mut all = vec!["/opt/kafka/bin/kafka-configs.sh", "--bootstrap-server", "localhost:9094", "--alter", "--entity-type", "clients", "--entity-name", "tablex-cancel-test"];
        all.extend_from_slice(args);
        let output = docker(&container, &all);
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    };
    alter(&["--add-config", "consumer_byte_rate=2097152"]);
    let slow = load(&format!("{}?client_id=tablex-cancel-test", url()));
    let mut throttled = ok(slow.connect());
    let running = ok(throttled.spawn_query(&format!("CONSUME {name} FILTER 'no-such-text'")));
    std::thread::sleep(Duration::from_millis(1500));
    let asked = Instant::now();
    throttled.cancel(running.operation.id()).expect("cancel");
    let result = throttled.join(running, Duration::from_secs(30));
    alter(&["--delete-config", "consumer_byte_rate"]);
    let (code, _, message) = rejected(result);
    assert_eq!((code.as_str(), message.as_str()), ("query.cancelled", "operation cancelled"));
    assert!(asked.elapsed() < Duration::from_secs(5), "{:?}", asked.elapsed());
    assert_eq!(page(&mut throttled, "SHOW CLUSTER", 0, 10).1.len(), 4);
}

/// Creation times that go back within a partition (normal with several producers): one message a page, every one once.
#[test]
#[ignore = "needs a Kafka broker and its container: see the top of this file"]
fn out_of_order_times_are_paged_one_at_a_time_without_a_repeat_or_a_gap() {
    let Some(container) = container() else { return eprintln!("TABLEX_KAFKA_CONTAINER is not set: skipped") };
    let ctx = load(&url());
    let mut conn = ok(ctx.connect());
    let topic = Topic::new(&ctx, &mut conn, 1, "CONFIG 'retention.ms' = '-1'");
    let name = &topic.name;
    for time in ["100000", "50000", "10000"] {
        let output = docker(
            &container,
            &["/opt/kafka/bin/kafka-verifiable-producer.sh", "--bootstrap-server", "localhost:9094", "--topic", name, "--max-messages", "1", "--message-create-time", time],
        );
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }
    let times: Vec<String> = run(&mut conn, &format!("CONSUME {name} FROM OLDEST")).iter().map(|row| row[2].clone()).collect();
    assert!(times.len() == 3 && times[0] > times[1] && times[1] > times[2], "{times:?}");
    for (from, order) in [("OLDEST", ["0", "1", "2"]), ("NEWEST", ["2", "1", "0"])] {
        let mut seen = Vec::new();
        for offset in 0..3 {
            let (shown, rows) = page(&mut conn, &format!("CONSUME {name} FROM {from}"), offset, 1);
            assert_eq!((rows.len(), shown.flags.truncated), (1, offset < 2), "{from} {offset}");
            seen.push(rows[0][1].clone());
        }
        assert_eq!(seen, order, "{from}");
    }
}

/// A thousand messages of 1 MB, far more than one request reads: newest first starts at the last one.
#[test]
#[ignore = "needs a Kafka broker and its container: see the top of this file"]
fn large_messages_are_browsed_from_the_true_end() {
    let Some(container) = container() else { return eprintln!("TABLEX_KAFKA_CONTAINER is not set: skipped") };
    let ctx = load(&url());
    let mut conn = ok(ctx.connect());
    let topic = Topic::new(&ctx, &mut conn, 1, "");
    let name = &topic.name;
    let output = docker(
        &container,
        &["/opt/kafka/bin/kafka-producer-perf-test.sh", "--topic", name, "--num-records", "1000", "--record-size", "1000000", "--throughput", "-1", "--producer-props", "bootstrap.servers=localhost:9094"],
    );
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let (first, rows) = page(&mut conn, &format!("CONSUME {name}"), 0, 200);
    assert_eq!((rows.len(), rows[0][1].as_str(), rows[199][1].as_str()), (200, "999", "800"));
    assert!(first.flags.truncated);
    // A page larger than a request reads is the start of the list, short and said to be cut.
    let (cut, rows) = page(&mut conn, &format!("CONSUME {name}"), 0, 500);
    assert!(rows.len() > 100 && rows.len() < 500 && cut.flags.truncated, "{} rows", rows.len());
    assert!(rows.iter().enumerate().all(|(n, row)| row[1] == (999 - n).to_string()));
    let (_, rows) = page(&mut conn, &format!("CONSUME {name} FROM OLDEST"), 0, 10);
    assert_eq!((rows.len(), rows[0][1].as_str()), (10, "0"));
}

/// One batch of 1 MB in each of 256 partitions is as much as one request reads: the page comes all the same, from records that are
/// let go and fetched again when due.
#[test]
#[ignore = "needs a Kafka broker and its container: see the top of this file"]
fn a_wide_topic_of_large_batches_gives_a_page() {
    let Some(container) = container() else { return eprintln!("TABLEX_KAFKA_CONTAINER is not set: skipped") };
    let ctx = load(&url());
    let mut conn = ok(ctx.connect());
    let topic = Topic::new(&ctx, &mut conn, 256, "");
    let name = &topic.name;
    let output = docker(
        &container,
        &["/opt/kafka/bin/kafka-producer-perf-test.sh", "--topic", name, "--num-records", "768", "--record-size", "1000000", "--throughput", "-1", "--producer-props", "bootstrap.servers=localhost:9094", "partitioner.class=org.apache.kafka.clients.producer.RoundRobinPartitioner"],
    );
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let filled = run(&mut conn, &format!("DESCRIBE TOPIC {name}")).iter().filter(|row| row[6] != "0").count();
    assert!(filled > 100, "only {filled} partitions hold data");
    // One producer: newest first is by time, and each partition goes down its offsets.
    let mut last: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
    let mut times = Vec::new();
    for offset in [0, 100] {
        let (shown, rows) = page(&mut conn, &format!("CONSUME {name}"), offset, 100);
        assert_eq!((rows.len(), shown.flags.truncated), (100, true), "offset {offset}");
        for row in rows {
            let at: i64 = row[1].parse().unwrap();
            assert!(last.insert(row[0].clone(), at).is_none_or(|before| at == before - 1), "partition {} at {at}", row[0]);
            times.push(row[2].clone());
        }
    }
    assert!(times.windows(2).all(|pair| pair[0] >= pair[1]), "newest first");
}

#[test]
#[ignore = "needs a Kafka broker: see the top of this file"]
fn the_last_partitions_of_a_wide_topic_are_read() {
    let ctx = load(&url());
    let mut conn = ok(ctx.connect());
    let topic = Topic::new(&ctx, &mut conn, 100, "");
    let name = &topic.name;
    for n in 0..20 {
        run(&mut conn, &format!("PRODUCE {name} PARTITION {} VALUE 'm{n}'", 95 + n % 5));
    }
    for from in ["OLDEST", "NEWEST"] {
        let (shown, rows) = page(&mut conn, &format!("CONSUME {name} FROM {from}"), 0, 200);
        assert_eq!((rows.len(), shown.flags.truncated), (20, false), "{from}");
    }
}

/// The plain broker closes a connection that is idle for 10 seconds (`connections.max.idle.ms`): the next command opens another.
#[test]
#[ignore = "needs a Kafka broker: see the top of this file"]
fn a_connection_the_broker_closed_while_idle_is_opened_again() {
    let ctx = load(&url());
    let mut conn = ok(ctx.connect());
    let topic = Topic::new(&ctx, &mut conn, 1, "");
    let name = &topic.name;
    let idle = || std::thread::sleep(Duration::from_secs(13));
    run(&mut conn, &format!("PRODUCE {name} VALUE 'a'"));
    idle();
    // Reads first, then changes first, each on connections the broker closed.
    assert_eq!(run(&mut conn, &format!("CONSUME {name}")).len(), 1);
    idle();
    run(&mut conn, &format!("PRODUCE {name} VALUE 'b'"));
    idle();
    run(&mut conn, &format!("ALTER TOPIC {name} ADD PARTITIONS TO 2"));
    assert_eq!(run(&mut conn, &format!("CONSUME {name}")).len(), 2, "each message was sent once");
}

#[test]
#[ignore = "needs a Kafka broker: see the top of this file"]
fn the_contract_of_the_sql_suite_holds_for_paging_limits_cursors_and_the_default_page() {
    let ctx = load(&url());
    let mut conn = ok(ctx.connect());
    let prefix = format!("txpage_{}_", unique());
    let topics: Vec<Topic> = (0..7)
        .map(|n| {
            let name = format!("{prefix}{n}");
            run(&mut conn, &format!("CREATE TOPIC {name}"));
            Topic { ctx: &ctx, name }
        })
        .collect();
    // The navigator pages by cursor: limit 3 gives 3, 3 and 1, in name order, with the cursor of the last empty.
    let database = ok_nav(&mut conn, json!({"limit": 0})).nodes[0].label.clone();
    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    for expected in [3, 3, 1] {
        let request = json!({"database": database, "payload": {"database": database, "schema": "topics", "filter": prefix}, "cursor": cursor, "limit": 3});
        let page = ok_nav(&mut conn, request);
        assert_eq!(page.nodes.len(), expected);
        seen.extend(page.nodes.iter().map(|node| node.label.clone()));
        cursor = page.next_cursor;
    }
    assert!(cursor.is_none());
    let mut sorted = seen.clone();
    sorted.sort();
    assert_eq!((seen.len(), seen), (7, sorted));
    // The filter is a case-insensitive substring; a cursor that is no number is refused.
    let none = ok_nav(&mut conn, json!({"database": database, "payload": {"database": database, "schema": "topics", "filter": "NO-SUCH-TOPIC"}, "limit": 0}));
    assert!(none.nodes.is_empty());
    let (code, _, _) = rejected(conn.nav(&json!({"database": database, "payload": {"database": database, "schema": "topics"}, "cursor": "x", "limit": 0})));
    assert_eq!(code, "navigator.bad_request");
    // A listing is a page of its own: limit 2 of SHOW TOPICS says more follow, the total is known and a page past the end is empty.
    let (first, rows) = page(&mut conn, "SHOW TOPICS", 0, 2);
    assert!(rows.len() == 2 && first.flags.truncated && first.total_count.unwrap() >= 7);
    let (past, rows) = page(&mut conn, "SHOW TOPICS", 10_000, 2);
    assert!(rows.is_empty() && !past.flags.truncated);
    // limit 0 is a page of 200 and a huge limit is capped at 100 000: both are accepted on a small result.
    assert!(page(&mut conn, "SHOW TOPICS", 0, 0).1.len() >= 7);
    assert!(page(&mut conn, "SHOW TOPICS", 0, 10_000_000).1.len() >= 7);
    // A change runs once, at offset 0, and is refused beyond it; a read-only run refuses it; run_to_end takes offset 0.
    let (code, _, _) = rejected(conn.open_page(&format!("PRODUCE {} VALUE 'v'", topics[0].name), 5, 10, false));
    assert_eq!(code, "query.not_pageable");
    let (code, _, _) = rejected(conn.open_page_with(&format!("PRODUCE {} VALUE 'v'", topics[0].name), 0, 10, json!({"read_only": true})));
    assert_eq!(code, "query.read_only_violation");
    let (code, _, _) = rejected(conn.open_page_with("SHOW TOPICS", 3, 10, json!({"run_to_end": true})));
    assert_eq!(code, "query.bad_request");
    let (code, _, _) = rejected(conn.open_page("SHOW TOPICS; DELETE TOPIC x", 0, 10, true));
    assert_eq!(code, "query.bad_request");
    let (code, _, _) = rejected(conn.open_page("SELECT 1", 0, 10, true));
    assert_eq!(code, "query.bad_request");
}

fn certs() -> Option<String> {
    std::env::var("TABLEX_KAFKA_CERTS").ok().filter(|dir| !dir.is_empty())
}

fn failure(ctx: &Ctx<'_>, uri: &str) -> String {
    match ctx.connect_to(uri) {
        Err(Failure::Fail(message) | Failure::Skip(message)) => message,
        Ok(_) => panic!("{uri} connected"),
    }
}

#[test]
#[ignore = "needs the secure Kafka broker: see the top of this file"]
fn sasl_plain_and_scram_over_tls_sign_in_and_a_wrong_password_or_name_or_ca_is_said_plainly() {
    let Some(dir) = certs() else { return eprintln!("TABLEX_KAFKA_CERTS is not set: skipped") };
    let ctx = load("kafka://localhost:64011");
    let tls = format!("tls=true&ca_cert={dir}/ca.pem");
    for mechanism in ["plain", "scram-sha-256", "scram-sha-512"] {
        let mut conn = ok(ctx.connect_to(&format!("kafka://alice:alice-secret@localhost:64011/?sasl={mechanism}&{tls}")));
        let summary = run(&mut conn, "SHOW CLUSTER");
        assert_eq!(summary.iter().find(|row| row[0] == "brokers").unwrap()[1], "1", "{mechanism}");
        // The broker advertises `localhost`: the other requests go there, checked against the name it advertises.
        let created = format!("txsasl_{}", unique());
        run(&mut conn, &format!("CREATE TOPIC {created}"));
        run(&mut conn, &format!("PRODUCE {created} VALUE 'over {mechanism}'"));
        assert_eq!(page(&mut conn, &format!("CONSUME {created}"), 0, 10).1[0][4], format!("over {mechanism}"));
        run(&mut conn, &format!("DELETE TOPIC {created}"));
    }
    // A wrong password, an unknown user and a mechanism the broker does not offer.
    for (uri, expected) in [
        (format!("kafka://alice:wrong@localhost:64011/?sasl=scram-sha-256&{tls}"), "authentication failed"),
        (format!("kafka://alice:wrong@localhost:64011/?sasl=plain&{tls}"), "authentication failed"),
        (format!("kafka://nobody:alice-secret@localhost:64011/?sasl=scram-sha-512&{tls}"), "authentication failed"),
    ] {
        let message = failure(&ctx, &uri);
        assert!(message.contains("connect.auth_failed") && message.contains(expected), "{message}");
        assert!(!message.contains("alice-secret") && !message.contains("wrong"), "the password stays out of the error: {message}");
    }
    // No credentials: the broker closes the connection at the first request; plain text to a TLS port is no Kafka.
    assert!(failure(&ctx, &format!("kafka://localhost:64011/?{tls}")).contains("connect."));
    let message = failure(&ctx, "kafka://alice:alice-secret@localhost:64011/?sasl=plain&connect_timeout=3");
    assert!(message.contains("connect."), "{message}");
    // TLS: an unknown CA is refused, `tls_verify=none` accepts it, a wrong name is refused with `full` and accepted with `ca`.
    let login = "kafka://alice:alice-secret@localhost:64011/?sasl=plain&tls=true";
    assert!(failure(&ctx, &format!("{login}&ca_cert={dir}/client.pem")).contains("connect.tls"));
    ok(ctx.connect_to(&format!("{login}&tls_verify=none")));
    ok(ctx.connect_to(&format!("{login}&tls_verify=ca&ca_cert={dir}/ca.pem")));
}

#[test]
#[ignore = "needs the secure Kafka broker: see the top of this file"]
fn a_client_certificate_is_needed_where_the_broker_asks_for_one_and_a_route_dials_the_local_address() {
    let Some(dir) = certs() else { return eprintln!("TABLEX_KAFKA_CERTS is not set: skipped") };
    let ctx = load("kafka://localhost:64012");
    let client = format!("client_cert={dir}/client.pem&client_key={dir}/client.key");
    let base = format!("kafka://localhost:64012/?tls=true&ca_cert={dir}/ca.pem");
    let mut conn = ok(ctx.connect_to(&format!("{base}&{client}")));
    assert_eq!(run(&mut conn, "SHOW BROKERS").len(), 1);
    // Without it the handshake fails, and a certificate without its key is refused before any connection.
    assert!(failure(&ctx, &base).contains("connect."));
    assert!(failure(&ctx, &format!("{base}&client_cert={dir}/client.pem")).contains("go together"));
    assert!(failure(&ctx, &format!("{base}&client_cert={dir}/nope.pem&client_key={dir}/client.key")).contains("nope.pem"));
    // The certificate names `localhost` only: the address `127.0.0.1` is refused by the full check, accepted by `ca`.
    let by_address = "kafka://127.0.0.1:64012/?tls=true";
    assert!(failure(&ctx, &format!("{by_address}&ca_cert={dir}/ca.pem&{client}")).contains("connect.tls"));
    ok(ctx.connect_to(&format!("{by_address}&tls_verify=ca&ca_cert={dir}/ca.pem&{client}")));
    // A tunnel: the bootstrap address is the local forward `127.0.0.1:64012`, and the route says it is the broker `localhost:64012`.
    // The connection is opened as that broker (the dial goes through the route, the certificate is checked for `localhost`, not for
    // `127.0.0.1`), and so is every later one to the broker the metadata advertises.
    let tunnel = format!("{by_address}&ca_cert={dir}/ca.pem&{client}");
    let routed = format!("{tunnel}&route=localhost%3A64012%3E127.0.0.1%3A64012");
    let mut conn = ok(ctx.connect_to(&routed));
    let name = format!("txroute_{}", unique());
    run(&mut conn, &format!("CREATE TOPIC {name}"));
    assert_eq!(run(&mut conn, &format!("DESCRIBE TOPIC {name}")).len(), 1);
    run(&mut conn, "SHOW CLUSTER");
    // The route names another broker: the connection is opened as it, and its certificate does not name it.
    let wrong = format!("{tunnel}&route=other.example%3A64012%3E127.0.0.1%3A64012");
    assert!(failure(&ctx, &wrong).contains("connect.tls"), "the certificate is checked for the name behind the route");
    // A broker the tunnel does not forward is not dialled outside it: with a route for something else, the bootstrap server (a local
    // forward) answers, and the broker it names, which leads the topic, is refused.
    let unrouted = format!("kafka://127.0.0.1:64012/?tls=true&tls_verify=none&{client}&route=other.example%3A9092%3E127.0.0.1%3A1");
    let mut conn = ok(ctx.connect_to(&unrouted));
    let (code, _, message) = rejected(conn.open_page(&format!("DESCRIBE TOPIC {name}"), 0, 10, false));
    assert_eq!(code, "connect.unrouted_broker");
    assert!(message.contains("localhost:64012") && message.contains("tunnel"), "{message}");
    let mut direct = ok(ctx.connect_to(&format!("{base}&{client}")));
    run(&mut direct, &format!("DELETE TOPIC {name}"));
}
