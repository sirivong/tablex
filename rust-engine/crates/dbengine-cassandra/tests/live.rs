//! Live tests against a dedicated Cassandra or ScyllaDB node (never a real one: the tests create and
//! drop keyspaces and tables). Every test makes keyspaces of its own (a process-wide counter in the
//! name), so they pass side by side with the default number of test threads, on either server:
//!
//! ```text
//! docker run -d --name tablex-cassandra-dev -p 127.0.0.1:19042:9042 cassandra:5.0
//! docker run -d --name tablex-scylla-dev -p 127.0.0.1:19043:9042 scylladb/scylla:2026.4.2 \
//!   --smp 1 --memory 1G --overprovisioned 1
//! TABLEX_CASSANDRA_URL='cassandra://127.0.0.1:19042' \
//!   cargo test -p dbengine-cassandra --test live -- --ignored --nocapture
//! ```
//!
//! The SQL contract itself is covered by `engine-driver-conformance`'s `cassandra` test; these cover
//! what is specific to CQL: the type mapping, paging by the server's paging state (sequential and
//! jumping), the keyspace a statement runs in, the confirmation of a `DELETE` that does not name the
//! whole primary key, the navigator and `describe_object` over every kind of object, edits by
//! primary key and the outcome of a write whose reply never came, and what happens to a request
//! when the node stops answering (a proxy of the test holds the replies back).

use engine_driver_conformance::fixtures::CassandraFixture;
use engine_driver_conformance::harness::{Conn, Ctx, Failure};
use engine_driver_conformance::build_release_dylib;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn uri() -> String {
    std::env::var("TABLEX_CASSANDRA_URL")
        .unwrap_or_else(|_| panic!("set TABLEX_CASSANDRA_URL (for example cassandra://127.0.0.1:19042)"))
}

fn load(uri: &str) -> Ctx<'static> {
    let dylib = build_release_dylib(&Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"), "dbengine_cassandra", &[])
        .expect("build the driver");
    // `load_bare`: the tests make their own keyspaces; the conformance numbers table is not needed.
    Ctx::load_bare(&dylib, uri, &CassandraFixture).expect("load the driver")
}

fn ok<T>(result: Result<T, Failure>) -> T {
    match result {
        Ok(value) => value,
        Err(Failure::Fail(message) | Failure::Skip(message)) => panic!("{message}"),
    }
}

/// `(code, retryable, message)` of a rejected call.
fn rejected<T: std::fmt::Debug>(result: Result<T, engine_driver_host::LoaderError>) -> (String, bool, String) {
    match result {
        Err(engine_driver_host::LoaderError::DriverRejected {
            code,
            message,
            retryable,
        }) => (code, retryable, message),
        other => panic!("expected a rejection, got {other:?}"),
    }
}

/// A name no other test of this process (or another process) uses.
fn unique() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!("{}_{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))
}

/// A keyspace the test drops first and last.
struct Keyspace<'a> {
    ctx: &'a Ctx<'a>,
    name: String,
}

impl<'a> Keyspace<'a> {
    fn new(ctx: &'a Ctx<'a>) -> Self {
        let name = format!("tx_{}", unique());
        let mut conn = ok(ctx.connect());
        ok(conn.exec(&format!(
            "CREATE KEYSPACE {name} WITH replication = {{'class': 'NetworkTopologyStrategy', 'replication_factor': 1}}"
        )));
        Self { ctx, name }
    }

    fn table(&self, table: &str) -> String {
        format!("{}.{table}", self.name)
    }
}

impl Drop for Keyspace<'_> {
    fn drop(&mut self) {
        if let Ok(mut conn) = self.ctx.connect() {
            let _ = conn.exec(&format!("DROP KEYSPACE IF EXISTS {}", self.name));
        }
    }
}

/// A query in keyspace `database`, with extra payload keys.
fn page_in(
    conn: &mut Conn<'_>,
    database: Option<&str>,
    sql: &str,
    offset: u64,
    limit: u64,
    extra: Value,
) -> Result<engine_driver_api::QueryPage, engine_driver_host::LoaderError> {
    let operation = conn.session.begin_operation()?;
    let mut payload = json!({ "sql": sql });
    payload.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap_or_default());
    conn.session.open_query(
        &json!({
            "kind": "sql", "operation_id": operation.id(), "database": database, "object": null,
            "offset": offset, "limit": limit, "payload": payload
        })
        .to_string(),
    )
}

/// The first column of a page, as text.
fn page_cells(conn: &mut Conn<'_>, page: &engine_driver_api::QueryPage) -> Vec<String> {
    if page.row_count == 0 {
        return Vec::new();
    }
    let batch = conn
        .session
        .render_cell_batch(page.page_id, 0, page.row_count, 0, 1)
        .expect("render the page");
    (0..batch.cell_count()).filter_map(|index| batch.cell(index)).map(|cell| cell.text).collect()
}

/// The columns (name, type label) and the cells of a query, as text.
fn labelled(conn: &mut Conn<'_>, sql: &str) -> (Vec<(String, String)>, Vec<Vec<String>>) {
    let page = conn.open_page(sql, 0, 1000, false).unwrap_or_else(|e| panic!("`{sql}`: {e}"));
    let columns = page.columns.iter().map(|c| (c.name.clone(), c.data_type.clone())).collect();
    let rows = ok(conn.rows(sql));
    (columns, rows)
}

/// Inserts rows `1..=count` of partition `partition` into `table (k, c)` by unlogged batches.
fn fill(conn: &mut Conn<'_>, table: &str, partition: u32, count: u32) {
    for first in (1..=count).step_by(200) {
        let mut batch = String::from("BEGIN UNLOGGED BATCH ");
        for c in first..=(first + 199).min(count) {
            batch.push_str(&format!("INSERT INTO {table} (k, c) VALUES ({partition}, {c}); "));
        }
        batch.push_str("APPLY BATCH");
        ok(conn.exec(&batch));
    }
}

#[test]
#[ignore = "needs TABLEX_CASSANDRA_URL"]
fn types_arrive_as_displayable_values() {
    let ctx = load(&uri());
    let ks = Keyspace::new(&ctx);
    let mut conn = ok(ctx.connect());
    ok(conn.exec(&format!("CREATE TYPE {}.address (street text, zip int)", ks.name)));
    ok(conn.exec(&format!(
        "CREATE TABLE {} (id int PRIMARY KEY, a ascii, t text, b boolean, ti tinyint, si smallint, i int, bi bigint, \
         vi varint, f float, d double, dec decimal, bl blob, u uuid, tu timeuuid, ip inet, dt date, tm time, ts timestamp, \
         du duration, l list<int>, s set<text>, m map<text, int>, tp tuple<int, text>, ud frozen<address>, nul int)",
        ks.table("t")
    )));
    ok(conn.exec(&format!(
        "INSERT INTO {} (id, a, t, b, ti, si, i, bi, vi, f, d, dec, bl, u, tu, ip, dt, tm, ts, du, l, s, m, tp, ud) VALUES \
         (1, 'plain', 'h\u{e9}llo \u{65e5}\u{672c}', true, 1, -32768, 2147483647, 9223372036854775807, \
         123456789012345678901234567890123456789, 1.5, 3.141592653589793, 1234567890123456789012345678.0123456789, \
         0xdeadbeef, 12151fd2-7586-11e9-8f9e-2a86e4085a59, 12151fd2-7586-11e9-8f9e-2a86e4085a59, '2001:db8::1', \
         '2024-02-29', '23:59:59.123456789', '2024-02-29T23:59:59.123Z', 1y2mo3d4h5m6s, [1, 2, 3], {{'b', 'a'}}, \
         {{'k': 1}}, (1, 'x'), {{street: 'Main', zip: null}})",
        ks.table("t")
    )));
    ok(conn.exec(&format!(
        "INSERT INTO {} (id, f, d, dec, vi) VALUES (2, NaN, -Infinity, -0.05, -129)",
        ks.table("t")
    )));
    let (columns, rows) = labelled(&mut conn, &format!("SELECT * FROM {} WHERE id = 1", ks.table("t")));
    for ((name, label), text) in columns.iter().zip(&rows[0]) {
        eprintln!("{name:>4} {label:<28} {text}");
    }
    let cell = |name: &str| rows[0][columns.iter().position(|c| c.0 == name).unwrap_or_else(|| panic!("no {name}"))].clone();
    let label = |name: &str| columns.iter().find(|c| c.0 == name).unwrap().1.clone();
    assert_eq!(cell("a"), "plain");
    assert_eq!(cell("t"), "h\u{e9}llo \u{65e5}\u{672c}");
    assert_eq!(cell("b"), "true");
    assert_eq!(cell("ti"), "1");
    assert_eq!(cell("si"), "-32768");
    assert_eq!(cell("i"), "2147483647");
    assert_eq!(cell("bi"), "9223372036854775807");
    // Past any f64 or i128: the digits.
    assert_eq!(cell("vi"), "123456789012345678901234567890123456789");
    assert_eq!(cell("f"), "1.5");
    assert_eq!(cell("d"), "3.141592653589793");
    assert_eq!(cell("dec"), "1234567890123456789012345678.0123456789");
    assert_eq!(cell("bl"), "X'DEADBEEF'");
    assert_eq!(cell("u"), "12151fd2-7586-11e9-8f9e-2a86e4085a59");
    assert_eq!(cell("tu"), "12151fd2-7586-11e9-8f9e-2a86e4085a59");
    assert_eq!(cell("ip"), "2001:db8::1");
    assert_eq!(cell("dt"), "2024-02-29");
    assert_eq!(cell("tm"), "23:59:59.123456789");
    assert_eq!(cell("ts"), "2024-02-29T23:59:59.123");
    assert_eq!(cell("du"), "1y2mo3d4h5m6s");
    assert_eq!(cell("l"), "[1,2,3]");
    assert_eq!(cell("s"), "[\"a\",\"b\"]");
    assert_eq!(cell("m"), "{\"k\":1}");
    assert_eq!(cell("tp"), "[1,\"x\"]");
    assert_eq!(cell("ud"), "{\"street\":\"Main\",\"zip\":null}");
    assert_eq!(cell("nul"), "NULL");
    for (name, expected) in [
        ("ti", "tinyint"),
        ("vi", "varint"),
        ("dec", "decimal"),
        ("bl", "blob"),
        ("dt", "date"),
        ("tm", "time"),
        ("ts", "timestamp (utc)"),
        ("du", "duration (read-only)"),
        ("l", "list<int> (read-only)"),
        ("s", "set<text> (read-only)"),
        ("m", "map<text, int> (read-only)"),
        ("tp", "tuple<int, text> (read-only)"),
        ("ud", "address (read-only)"),
    ] {
        assert_eq!(label(name), expected, "{name}");
    }
    let (_, rows) = labelled(&mut conn, &format!("SELECT f, d, dec, vi FROM {} WHERE id = 2", ks.table("t")));
    assert_eq!(rows[0], ["NaN", "-inf", "-0.05", "-129"]);
    // A counter reads as a number and is labelled read-only.
    ok(conn.exec(&format!("CREATE TABLE {} (k int PRIMARY KEY, hits counter)", ks.table("c"))));
    ok(conn.exec(&format!("UPDATE {} SET hits = hits + 7 WHERE k = 1", ks.table("c"))));
    let (columns, rows) = labelled(&mut conn, &format!("SELECT hits FROM {}", ks.table("c")));
    assert_eq!((rows[0][0].as_str(), columns[0].1.as_str()), ("7", "counter (read-only)"));
}

#[test]
#[ignore = "needs TABLEX_CASSANDRA_URL"]
fn paging_continues_from_the_servers_state_and_jumps_without_repeats() {
    let ctx = load(&uri());
    let ks = Keyspace::new(&ctx);
    let mut conn = ok(ctx.connect());
    let table = ks.table("p");
    ok(conn.exec(&format!("CREATE TABLE {table} (k int, c int, PRIMARY KEY (k, c))")));
    fill(&mut conn, &table, 1, 1000);
    fill(&mut conn, &table, 2, 300);
    let one = format!("SELECT c FROM {table} WHERE k = 1");
    let expected = |from: u32, to: u32| (from..=to).map(|c| c.to_string()).collect::<Vec<_>>();
    // `(offset, limit, rows, truncated)`: the shapes the contract names, over 1000 rows.
    for (offset, limit, rows, truncated) in [
        (0, 10, 10, true),
        (0, 999, 999, true),
        (0, 1000, 1000, false),
        (0, 5000, 1000, false),
        (990, 10, 10, false),
        (990, 5, 5, true),
        (1000, 5, 0, false),
        (5000, 5, 0, false),
    ] {
        let page = conn.open_page(&one, offset, limit, false).unwrap_or_else(|e| panic!("{offset}/{limit}: {e}"));
        assert_eq!((page.row_count, page.flags.truncated), (rows, truncated), "offset {offset} limit {limit}");
        assert!(page.total_count.is_none());
        assert_eq!(page.columns.len(), 1, "the columns of an empty page are still there");
        let cells = page_cells(&mut conn, &page);
        assert_eq!(cells, expected(offset as u32 + 1, offset as u32 + rows as u32), "offset {offset} limit {limit}");
    }
    // Sequential pages, then jumps back and forward, and the same page twice.
    let mut seen = Vec::new();
    for page_number in 0..8 {
        let page = conn.open_page(&one, page_number * 130, 130, false).unwrap();
        assert_eq!(page.row_count, if page_number == 7 { 90 } else { 130 });
        assert_eq!(page.flags.truncated, page_number < 7);
        seen.extend(page_cells(&mut conn, &page));
    }
    assert_eq!(seen, expected(1, 1000));
    for offset in [600, 100, 100, 230, 999, 0, 370] {
        let page = conn.open_page(&one, offset, 130, false).unwrap();
        let cells = page_cells(&mut conn, &page);
        let last = (offset as u32 + 130).min(1000);
        assert_eq!(cells, expected(offset as u32 + 1, last), "offset {offset}");
    }
    // The statement's own LIMIT is the end of the result.
    let limited = format!("{one} LIMIT 120");
    let page = conn.open_page(&limited, 100, 50, false).unwrap();
    assert_eq!((page.row_count, page.flags.truncated), (20, false));
    // Across partitions every row comes exactly once, whatever the page size.
    let all = format!("SELECT k, c FROM {table}");
    let page = page_in(&mut conn, None, &all, 0, 5000, json!({"run_to_end": true})).unwrap();
    assert_eq!(page.row_count, 1300);
    let batch = conn.session.render_cell_batch(page.page_id, 0, page.row_count, 0, 2).unwrap();
    let whole: Vec<Vec<String>> = (0..batch.cell_count()).filter_map(|i| batch.cell(i)).map(|c| c.text).collect::<Vec<_>>().chunks(2).map(|pair| pair.to_vec()).collect();
    let mut paged = Vec::new();
    let mut offset = 0;
    loop {
        let page = conn.open_page(&all, offset, 77, false).unwrap();
        let batch = conn.session.render_cell_batch(page.page_id, 0, page.row_count, 0, 2).unwrap();
        let cells: Vec<String> = (0..batch.cell_count()).filter_map(|i| batch.cell(i)).map(|c| c.text).collect();
        paged.extend(cells.chunks(2).map(|pair| pair.to_vec()));
        offset += page.row_count;
        if !page.flags.truncated {
            break;
        }
    }
    let mut sorted_whole = whole.clone();
    sorted_whole.sort();
    paged.sort();
    assert_eq!(paged, sorted_whole);
    // `run_to_end` reads the whole result and keeps `limit` rows, never offering a next page.
    let page = page_in(&mut conn, None, &one, 0, 50, json!({"run_to_end": true})).unwrap();
    assert_eq!((page.row_count, page.flags.truncated), (50, false));
    // A count over all of it is one row.
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {table}"))), "1300");
    // Anything but a single SELECT runs once.
    for (sql, offset) in [("SELECT key FROM system.local; SELECT key FROM system.local", 1), ("DESCRIBE KEYSPACES", 2)] {
        let (code, retryable, _) = rejected(conn.open_page(sql, offset, 10, false));
        assert_eq!((code.as_str(), retryable), ("query.not_pageable", false), "{sql}");
    }
}

#[test]
#[ignore = "needs TABLEX_CASSANDRA_URL"]
fn a_statement_runs_in_the_keyspace_of_its_request_and_a_script_returns_its_last_result() {
    let ctx = load(&uri());
    let (one, two) = (Keyspace::new(&ctx), Keyspace::new(&ctx));
    let mut conn = ok(ctx.connect());
    for ks in [&one, &two] {
        ok(conn.exec(&format!("CREATE TABLE {} (k int PRIMARY KEY, v text)", ks.table("t"))));
        ok(conn.exec(&format!("INSERT INTO {} (k, v) VALUES (1, '{}')", ks.table("t"), ks.name)));
    }
    for ks in [&one, &two, &one] {
        let page = page_in(&mut conn, Some(&ks.name), "SELECT v FROM t", 0, 10, json!({})).unwrap();
        assert_eq!(page_cells(&mut conn, &page), std::slice::from_ref(&ks.name));
    }
    // `USE` in a script moves the rest of it, and the connection's later statements.
    let script = format!("USE {}; SELECT v FROM t; INSERT INTO t (k, v) VALUES (2, 'x')", two.name);
    let page = conn.open_page(&script, 0, 10, true).unwrap();
    assert_eq!(page_cells(&mut conn, &page), std::slice::from_ref(&two.name));
    assert_eq!(ok(conn.scalar("SELECT COUNT(*) FROM t")), "2");
    // A trailing write has no result: the SELECT before it is the page; only writes: no columns.
    let page = conn
        .open_page(&format!("SELECT k FROM {} ; INSERT INTO {} (k, v) VALUES (3, 'y')", one.table("t"), one.table("t")), 0, 10, true)
        .unwrap();
    assert_eq!((page.columns.len(), page.row_count), (1, 1));
    let page = conn
        .open_page(&format!("INSERT INTO {t} (k, v) VALUES (4, 'a'); INSERT INTO {t} (k, v) VALUES (5, 'b')", t = one.table("t")), 0, 10, true)
        .unwrap();
    assert_eq!(page.columns.len(), 0);
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {}", one.table("t")))), "4");
    // Comments, a `$$` string and a quoted name do not end a statement.
    let sql = format!(
        "-- one; two\\n // it's; here\n INSERT INTO {t} (k, v) VALUES (6, $$a;'b$$); /* ; */ SELECT v FROM {t} WHERE k = 6",
        t = one.table("t")
    )
    .replace("\\n", "");
    let page = conn.open_page(&sql, 0, 10, true).unwrap();
    assert_eq!(page_cells(&mut conn, &page), ["a;'b"]);
    // The request's keyspace must exist.
    let (code, _, message) = rejected(page_in(&mut conn, Some("tx_no_such_keyspace"), "SELECT key FROM system.local", 0, 10, json!({})));
    assert_eq!(code, "query.failed", "{message}");
}

#[test]
#[ignore = "needs TABLEX_CASSANDRA_URL"]
fn dangerous_statements_need_confirmation_and_read_only_refuses_writes() {
    let ctx = load(&uri());
    let ks = Keyspace::new(&ctx);
    let mut conn = ok(ctx.connect());
    let t = ks.table("dg");
    ok(conn.exec(&format!("CREATE TABLE {t} (a int, b int, c int, PRIMARY KEY ((a), b))")));
    let seed = |conn: &mut Conn<'_>| {
        ok(conn.exec(&format!("TRUNCATE TABLE {t}")));
        for b in 1..=3 {
            ok(conn.exec(&format!("INSERT INTO {t} (a, b, c) VALUES (1, {b}, {b})")));
        }
    };
    seed(&mut conn);
    let refused = [
        format!("DELETE FROM {t} WHERE a = 1"),
        format!("DELETE FROM {t} WHERE a = 1 AND b > 1"),
        format!("DELETE FROM {t} WHERE a = 1 AND b IN (1, 2)"),
        format!("DELETE c FROM {t} WHERE a = 1"),
        format!("-- harmless looking\nDELETE FROM {t} WHERE a = 1"),
        format!("BEGIN BATCH INSERT INTO {t} (a, b) VALUES (2, 1); DELETE FROM {t} WHERE a = 1; APPLY BATCH"),
        format!("BEGIN BATCH DELETE FROM {t} WHERE a = 1; APPLY BATCH"),
        format!("TRUNCATE TABLE {t}"),
        format!("TRUNCATE {t}"),
        format!("ALTER TABLE {t} ADD d int"),
        format!("ALTER TABLE {t} DROP c"),
        format!("SELECT key FROM system.local; DROP TABLE {t}"),
        format!("DROP TABLE {t}"),
        format!("CREATE KEYSPACE tx_never_{} WITH replication = {{'class': 'SimpleStrategy', 'replication_factor': 1}}", unique()),
        "CREATE ROLE tx_never_role WITH LOGIN = false".to_owned(),
        format!("GRANT SELECT ON TABLE {t} TO nobody"),
        format!("UPDATE {t} SET c = 0"),
    ];
    for sql in &refused {
        let (code, retryable, message) = rejected(conn.open_page(sql, 0, 10, false));
        assert_eq!((code.as_str(), retryable), ("query.confirmation_required", false), "{sql}");
        assert!(!message.trim().is_empty(), "{sql}: the refusal must explain why");
    }
    assert_eq!(ok(conn.count(&t)), 3, "nothing ran");
    // Statements that pin the whole key, and keywords in strings and comments, run unconfirmed. A
    // timestamp the cell cannot be older than: a minute from now, in microseconds.
    let future = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_micros() + 60_000_000;
    for sql in [
        format!("DELETE FROM {t} WHERE a = 1 AND b = 1"),
        format!("DELETE c FROM {t} WHERE b = 2 AND a = 1"),
        format!("DELETE FROM {t} USING TIMESTAMP {future} WHERE a = 1 AND b = 3"),
        format!("UPDATE {t} SET c = 5 WHERE a = 1 AND b = 2"),
        format!("INSERT INTO {t} (a, b, c) VALUES (7, 7, 7)"),
        format!("BEGIN BATCH INSERT INTO {t} (a, b, c) VALUES (8, 8, 8); DELETE FROM {t} WHERE a = 7 AND b = 7; APPLY BATCH"),
        "SELECT blobAsText(textAsBlob('DROP TABLE x; DELETE FROM y')) FROM system.local".to_owned(),
        "SELECT key FROM system.local /* DROP TABLE x */".to_owned(),
        "SELECT key FROM system.local // DROP TABLE x".to_owned(),
    ] {
        if let Err(error) = conn.run(&sql) {
            panic!("`{sql}` must run without confirmation: {error}");
        }
    }
    assert_eq!(ok(conn.count(&t)), 2, "b = 2 and the batch's row remain");
    // Read-only: reads and USE, nothing else, nothing sent.
    let read_only = json!({"read_only": true});
    let page = page_in(&mut conn, None, &format!("SELECT c FROM {t}"), 0, 10, read_only.clone()).unwrap();
    assert_eq!(page.row_count, 2);
    for sql in [
        format!("INSERT INTO {t} (a, b) VALUES (9, 9)"),
        format!("SELECT c FROM {t}; DELETE FROM {t} WHERE a = 8 AND b = 8"),
        format!("TRUNCATE {t}"),
        format!("BEGIN BATCH INSERT INTO {t} (a, b) VALUES (9, 9); APPLY BATCH"),
    ] {
        let (code, _, _) = rejected(page_in(&mut conn, None, &sql, 0, 10, read_only.clone()));
        assert_eq!(code, "query.read_only_violation", "{sql}");
    }
    assert_eq!(ok(conn.count(&t)), 2);
    // Confirmed: runs.
    conn.open_page(&format!("DELETE FROM {t} WHERE a = 8"), 0, 10, true).unwrap();
    assert_eq!(ok(conn.count(&t)), 1);
    conn.open_page(&format!("TRUNCATE TABLE {t}"), 0, 10, true).unwrap();
    assert_eq!(ok(conn.count(&t)), 0);
}

fn node_labels(page: &engine_driver_api::NavigatorPage) -> Vec<String> {
    page.nodes.iter().map(|node| node.label.clone()).collect()
}

/// Whether the server takes user-defined functions (off by default on both servers; Cassandra's
/// are Java, ScyllaDB's Lua).
fn has_routines(conn: &mut Conn<'_>, keyspace: &str) -> Option<&'static str> {
    [("java", "return a + b;"), ("lua", "return a + b")].into_iter().find_map(|(language, body)| {
        conn.exec(&format!(
            "CREATE FUNCTION {keyspace}.plus(a int, b int) CALLED ON NULL INPUT RETURNS int LANGUAGE {language} AS '{body}'"
        ))
        .ok()
        .map(|()| body)
    })
}

#[test]
#[ignore = "needs TABLEX_CASSANDRA_URL"]
fn the_navigator_and_describe_cover_every_kind_of_object() {
    let ctx = load(&uri());
    let ks = Keyspace::new(&ctx);
    let mut conn = ok(ctx.connect());
    ok(conn.exec(&format!("CREATE TYPE {}.address (street text, zip int)", ks.name)));
    ok(conn.exec(&format!(
        "CREATE TABLE {} (tenant int, region text, placed timestamp, id uuid, \"Note\" text, city text, total decimal static, \
         PRIMARY KEY ((tenant, region), placed, id)) WITH CLUSTERING ORDER BY (placed DESC, id ASC) AND comment = 'it''s'",
        ks.table("orders")
    )));
    ok(conn.exec(&format!("CREATE INDEX orders_note ON {} (\"Note\")", ks.table("orders"))));
    ok(conn.exec(&format!("CREATE TABLE {} (id int PRIMARY KEY, home frozen<address>)", ks.table("people"))));
    // Cassandra has materialized views off until cassandra.yaml says otherwise.
    let views = conn
        .exec(&format!(
            "CREATE MATERIALIZED VIEW {} AS SELECT * FROM {} WHERE city IS NOT NULL AND tenant IS NOT NULL AND region IS NOT NULL \
             AND placed IS NOT NULL AND id IS NOT NULL PRIMARY KEY ((city), tenant, region, placed, id)",
            ks.table("by_city"),
            ks.table("orders")
        ))
        .is_ok();
    let body = has_routines(&mut conn, &ks.name);
    let routines = body.is_some();
    if routines {
        ok(conn.exec(&format!(
            "CREATE AGGREGATE {}.total(int) SFUNC plus STYPE int INITCOND 0",
            ks.name
        )));
    }
    let nav = |conn: &mut Conn<'_>, request: Value| conn.nav(&request).unwrap_or_else(|e| panic!("{request}: {e}"));
    // Keyspaces: the system ones are marked, in pages.
    let page = nav(&mut conn, json!({"parent": null, "database": null, "payload": null, "cursor": null, "limit": 0}));
    let system = page.nodes.iter().find(|node| node.label == "system_schema").expect("system_schema");
    assert_eq!((system.kind.as_str(), system.subtitle.as_deref()), ("database", Some("system")));
    let ours = page.nodes.iter().find(|node| node.label == ks.name).expect("the keyspace");
    assert!(ours.subtitle.is_none() && ours.has_children);
    let mut cursor = Value::Null;
    let mut all = Vec::new();
    for _ in 0..100 {
        let page = nav(&mut conn, json!({"parent": null, "database": null, "payload": null, "cursor": cursor, "limit": 2}));
        assert!(page.nodes.len() <= 2);
        all.extend(node_labels(&page));
        match page.next_cursor {
            Some(next) => cursor = json!(next),
            None => break,
        }
    }
    assert!(all.len() > 3 && all.contains(&ks.name), "{all:?}");
    // Tables and views, with the contract's payloads.
    let objects = nav(&mut conn, json!({"parent": ours.id, "database": ks.name, "payload": ours.payload, "cursor": null, "limit": 0}));
    let kinds: Vec<(&str, &str)> = objects.nodes.iter().map(|n| (n.label.as_str(), n.kind.as_str())).collect();
    let mut expected_objects = vec![("orders", "table"), ("people", "table")];
    if views {
        expected_objects.insert(0, ("by_city", "materialized_view"));
    }
    assert_eq!(kinds, expected_objects);
    let orders = objects.nodes.iter().find(|n| n.label == "orders").unwrap();
    assert_eq!(orders.payload, json!({"database": ks.name, "object": "orders"}));
    assert!(orders.actions.iter().any(|a| a == "describe") && orders.has_children);
    let has_views = views;
    let views = nav(&mut conn, json!({"database": ks.name, "payload": {"database": ks.name, "kind": "materialized_view"}, "limit": 0}));
    assert_eq!(node_labels(&views), if has_views { vec!["by_city"] } else { vec![] });
    let types = nav(&mut conn, json!({"database": ks.name, "payload": {"database": ks.name, "kind": "type"}, "limit": 0}));
    assert_eq!(node_labels(&types), ["address"]);
    assert_eq!(types.nodes[0].payload, json!({"database": ks.name, "kind": "type", "name": "address"}));
    let filtered = nav(&mut conn, json!({"database": ks.name, "payload": {"database": ks.name, "filter": "PEO"}, "limit": 0}));
    assert_eq!(node_labels(&filtered), ["people"]);
    let none = nav(&mut conn, json!({"database": ks.name, "payload": {"database": ks.name, "kind": "sequence"}, "limit": 0}));
    assert!(none.nodes.is_empty());
    // Columns: the key first, with its roles.
    let columns = nav(&mut conn, json!({"parent": orders.id, "database": ks.name, "payload": orders.payload, "cursor": null, "limit": 0}));
    let described: Vec<(String, String, bool)> = columns
        .nodes
        .iter()
        .map(|n| (n.label.clone(), n.subtitle.clone().unwrap_or_default(), n.payload["primary_key"].as_bool().unwrap()))
        .collect();
    assert_eq!(
        described,
        [
            ("tenant".to_owned(), "int, partition key".to_owned(), true),
            ("region".to_owned(), "text, partition key".to_owned(), true),
            ("placed".to_owned(), "timestamp, clustering key DESC".to_owned(), true),
            ("id".to_owned(), "uuid, clustering key ASC".to_owned(), true),
            ("Note".to_owned(), "text".to_owned(), false),
            ("city".to_owned(), "text".to_owned(), false),
            ("total".to_owned(), "decimal, static".to_owned(), false),
        ]
    );
    // Every column of the keyspace, paged by keyset.
    let mut paged = Vec::new();
    let mut cursor = Value::Null;
    for _ in 0..50 {
        let page = nav(&mut conn, json!({"database": ks.name, "payload": {"database": ks.name, "columns": true}, "cursor": cursor, "limit": 4}));
        assert!(page.nodes.len() <= 4);
        paged.extend(page.nodes.iter().map(|n| format!("{}.{}", n.payload["object"].as_str().unwrap(), n.label)));
        match page.next_cursor {
            Some(next) => cursor = json!(next),
            None => break,
        }
    }
    let unique_columns: std::collections::BTreeSet<_> = paged.iter().cloned().collect();
    assert_eq!(unique_columns.len(), paged.len(), "{paged:?}");
    assert_eq!(paged.len(), 7 + 2 + if has_views { 7 } else { 0 }, "orders, people and the view's own columns: {paged:?}");
    if routines {
        let functions = nav(&mut conn, json!({"database": ks.name, "payload": {"database": ks.name, "kind": "function"}, "limit": 0}));
        assert_eq!(node_labels(&functions), ["plus", "total"]);
        assert_eq!(functions.nodes[0].payload["arguments"], "int, int");
        assert_eq!(functions.nodes[1].subtitle.as_deref(), Some("aggregate(int)"));
    }
    // describe_object of a table.
    let properties: engine_driver_api::sql::TableProperties =
        serde_json::from_value(ok(conn.describe(&orders.payload).map_err(|e| Failure::Fail(e.to_string())))).unwrap();
    let names: Vec<&str> = properties.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["tenant", "region", "placed", "id", "Note", "city", "total"]);
    assert!(properties.columns[0].primary_key && !properties.columns[0].nullable && properties.columns[4].nullable);
    let keys = properties.keys.unwrap();
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].columns, ["tenant", "region", "placed", "id"]);
    assert_eq!(keys[0].definition.as_deref(), Some("PRIMARY KEY ((tenant, region), placed, id)"));
    let indexes = properties.indexes.unwrap();
    assert_eq!((indexes.len(), indexes[0].name.as_str(), indexes[0].columns.clone()), (1, "orders_note", vec!["Note".to_owned()]));
    let ddl = properties.ddl.expect("ddl");
    eprintln!("{ddl}");
    // The server's own DESCRIBE spells keywords its way (`STATIC`): compare without case.
    let lower = ddl.to_lowercase();
    for part in ["create table", "orders", "\"note\" text", "total decimal static", "primary key ((tenant, region), placed, id)", "clustering order by (placed desc, id asc)", "it''s", "create index orders_note"] {
        assert!(lower.contains(part), "`{part}` is not in\n{ddl}");
    }
    // A view, by object and by kind; a type; an unknown object.
    if has_views {
        let view: engine_driver_api::sql::TableProperties =
            serde_json::from_value(ok(conn.describe(&json!({"database": ks.name, "object": "by_city"})).map_err(|e| Failure::Fail(e.to_string())))).unwrap();
        assert_eq!(view.columns[0].name, "city");
        assert!(view.ddl.unwrap().contains("CREATE MATERIALIZED VIEW"));
    }
    let source = |conn: &mut Conn<'_>, kind: &str, name: &str, extra: Value| -> String {
        let mut request = json!({"database": ks.name, "kind": kind, "name": name});
        request.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap());
        conn.describe(&request).unwrap_or_else(|e| panic!("{request}: {e}"))["source"].as_str().unwrap().to_owned()
    };
    if has_views {
        assert!(source(&mut conn, "materialized_view", "by_city", json!({})).contains("by_city"));
    }
    let ty = source(&mut conn, "type", "address", json!({}));
    assert!(ty.contains("CREATE TYPE") && ty.contains("street text") && ty.contains("zip int"), "{ty}");
    if routines {
        assert!(source(&mut conn, "function", "plus", json!({"arguments": "int, int"})).contains(body.unwrap()));
        assert!(source(&mut conn, "function", "total", json!({"identity": "aggregate"})).contains("SFUNC plus"));
    }
    let (code, _, _) = rejected(conn.describe(&json!({"database": ks.name, "object": "no_such_table_zz"})));
    assert_eq!(code, "describe.not_found");
    let (code, _, _) = rejected(conn.describe(&json!({"database": ks.name, "kind": "type", "name": "no_such_type"})));
    assert_eq!(code, "describe.not_found");
    let (code, _, _) = rejected(conn.describe(&json!({"database": ks.name, "kind": "trigger", "name": "x"})));
    assert_eq!(code, "describe.bad_request");
}

fn mutate(conn: &mut Conn<'_>, keyspace: &str, table: &str, kind: &str, payload: Value) -> Result<engine_driver_api::MutationResult, engine_driver_host::LoaderError> {
    let operation = conn.session.begin_operation()?;
    conn.session.mutate(&engine_driver_api::MutationRequest {
        operation_id: operation.id(),
        kind: kind.into(),
        database: Some(keyspace.into()),
        object: Some(table.into()),
        identity: Value::Null,
        payload,
    })
}

#[test]
#[ignore = "needs TABLEX_CASSANDRA_URL"]
fn edits_go_through_the_primary_key_and_never_overwrite_or_create_a_row() {
    let ctx = load(&uri());
    let ks = Keyspace::new(&ctx);
    let mut conn = ok(ctx.connect());
    ok(conn.exec(&format!(
        "CREATE TABLE {} (tenant int, \"Item Id\" bigint, name text, qty int, price decimal, at timestamp, tags set<text>, \
         PRIMARY KEY (tenant, \"Item Id\"))",
        ks.table("\"Items\"")
    )));
    ok(conn.exec(&format!("CREATE TABLE {} (k int PRIMARY KEY, hits counter)", ks.table("counts"))));
    let items = ks.table("\"Items\"");
    let m = |conn: &mut Conn<'_>, kind: &str, payload: Value| mutate(conn, &ks.name, "Items", kind, payload);
    let inserted = m(&mut conn, "insert", json!({"op": "insert", "values": {"tenant": 1, "Item Id": "9007199254740993", "name": "it's \"a\"", "qty": 5, "price": "12.50", "at": "2024-02-29 23:59:59.123 +01:00"}})).unwrap();
    assert_eq!(inserted.affected_rows, 1);
    assert_eq!(ok(conn.rows(&format!("SELECT \"Item Id\", name, qty, price, at FROM {items} WHERE tenant = 1"))), [["9007199254740993", "it's \"a\"", "5", "12.50", "2024-02-29T22:59:59.123"]]);
    // The key is the whole primary key: the same key again is not an overwrite.
    let (code, _, message) = rejected(m(&mut conn, "insert", json!({"op": "insert", "values": {"tenant": 1, "Item Id": 9007199254740993_i64, "name": "other"}})));
    assert_eq!(code, "mutation.failed", "{message}");
    assert_eq!(ok(conn.scalar(&format!("SELECT name FROM {items} WHERE tenant = 1"))), "it's \"a\"");
    // An update changes the named columns; null deletes a cell; the key cannot change.
    let key = json!({"tenant": 1, "Item Id": "9007199254740993"});
    m(&mut conn, "update", json!({"op": "update", "key": key, "values": {"qty": 6, "price": null, "name": "b"}})).unwrap();
    assert_eq!(ok(conn.rows(&format!("SELECT name, qty, price FROM {items} WHERE tenant = 1"))), [["b", "6", "NULL"]]);
    let (code, _, _) = rejected(m(&mut conn, "update", json!({"op": "update", "key": key, "values": {"Item Id": 1}})));
    assert_eq!(code, "mutation.invalid_value");
    // An update or a delete of a missing row does not create or touch anything.
    for kind_payload in [
        ("update", json!({"op": "update", "key": {"tenant": 1, "Item Id": 2}, "values": {"qty": 1}})),
        ("delete", json!({"op": "delete", "key": {"tenant": 2, "Item Id": 9007199254740993_i64}})),
    ] {
        let (code, _, _) = rejected(m(&mut conn, kind_payload.0, kind_payload.1));
        assert_eq!(code, "mutation.no_rows_affected");
    }
    assert_eq!(ok(conn.count(&items)), 1);
    // The key must be the whole key and only the key.
    for key in [json!({"tenant": 1}), json!({"tenant": 1, "Item Id": 1, "name": "x"})] {
        let (code, _, _) = rejected(m(&mut conn, "delete", json!({"op": "delete", "key": key})));
        assert_eq!(code, "mutation.bad_request");
    }
    // Values the column cannot hold, and types text cannot write.
    for (column, value, expected) in [
        ("qty", json!("many"), "mutation.invalid_value"),
        ("qty", json!(2_147_483_648_i64), "mutation.invalid_value"),
        ("at", json!("yesterday"), "mutation.invalid_value"),
        ("price", json!("1,5"), "mutation.invalid_value"),
        ("tags", json!(["a"]), "mutation.value_not_editable"),
        ("no_such_column", json!(1), "mutation.bad_request"),
    ] {
        let (code, _, _) = rejected(m(&mut conn, "update", json!({"op": "update", "key": key, "values": {column: value}})));
        assert_eq!(code, expected, "{column}");
    }
    let (code, _, _) = mutate(&mut conn, &ks.name, "counts", "insert", json!({"op": "insert", "values": {"k": 1, "hits": 5}})).map_or_else(
        |e| rejected::<()>(Err(e)),
        |_| panic!("a counter is not written"),
    );
    assert_eq!(code, "mutation.value_not_editable");
    let (code, _, _) = rejected(mutate(&mut conn, &ks.name, "no_such_table", "delete", json!({"op": "delete", "key": {"k": 1}})));
    assert_eq!(code, "mutation.bad_request");
    // A batch is checked as a whole first, in order: a row the batch inserts can be updated by it.
    let batch = |conn: &mut Conn<'_>, changes: Value| m(conn, "batch", json!({"changes": changes}));
    let applied = batch(&mut conn, json!([
        {"op": "insert", "values": {"tenant": 2, "Item Id": 1, "name": "a", "qty": 1}},
        {"op": "insert", "values": {"tenant": 2, "Item Id": 2, "name": "b", "qty": 2}},
        {"op": "update", "key": {"tenant": 2, "Item Id": 1}, "values": {"qty": 10}},
        {"op": "delete", "key": {"tenant": 2, "Item Id": 2}},
    ]))
    .unwrap();
    assert_eq!(applied.affected_rows, 4);
    assert_eq!(ok(conn.rows(&format!("SELECT \"Item Id\", qty FROM {items} WHERE tenant = 2"))), [["1", "10"]]);
    // A bad change anywhere writes nothing at all.
    let (code, _, message) = rejected(batch(&mut conn, json!([
        {"op": "insert", "values": {"tenant": 3, "Item Id": 1, "name": "x"}},
        {"op": "update", "key": {"tenant": 3, "Item Id": 99}, "values": {"qty": 2}},
    ])));
    assert_eq!(code, "mutation.no_rows_affected");
    assert!(message.starts_with("change 1: "), "{message}");
    assert_eq!(ok(conn.count(&format!("{items} WHERE tenant = 3"))), 0);
    // The server's own refusal of a key (past 64 KiB) comes with the key's check, before any write:
    // a batch holding it writes nothing, and a single change gets the server's message.
    ok(conn.exec(&format!("CREATE TABLE {} (k text PRIMARY KEY, v int)", ks.table("texts"))));
    let (code, _, message) = rejected(mutate(&mut conn, &ks.name, "texts", "batch", json!({"changes": [
        {"op": "insert", "values": {"k": "fine", "v": 1}},
        {"op": "insert", "values": {"k": "x".repeat(70_000), "v": 2}},
    ]})));
    assert_eq!(code, "mutation.failed", "{message}");
    assert!(message.contains("65535"), "{message}");
    assert_eq!(ok(conn.count(&ks.table("texts"))), 0);
    // A single change the server refuses is the plain error.
    let (code, _, _) = rejected(mutate(&mut conn, &ks.name, "texts", "insert", json!({"op": "insert", "values": {"k": "x".repeat(70_000)}})));
    assert_ne!(code, "mutation.partially_applied");
    // A view is read-only; the keyspace and table come from the request.
    ok(conn.exec(&format!(
        "CREATE MATERIALIZED VIEW {} AS SELECT * FROM {} WHERE v IS NOT NULL AND k IS NOT NULL PRIMARY KEY (v, k)",
        ks.table("by_v"),
        ks.table("texts")
    )));
    let (code, _, _) = rejected(mutate(&mut conn, &ks.name, "by_v", "delete", json!({"op": "delete", "key": {"v": 1, "k": "fine"}})));
    assert_eq!(code, "mutation.unsupported");
}

// ------------------------------------------------------------------ a node that stops answering

/// A TCP proxy to the server that can hold the replies back, like a node that stopped answering.
struct Proxy {
    port: u16,
    hold: Arc<AtomicBool>,
    /// A statement text that, once seen going to the server, makes the proxy hold the replies back.
    hold_after: Arc<Mutex<Option<Vec<u8>>>>,
}

impl Proxy {
    fn new(target: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hold = Arc::new(AtomicBool::new(false));
        let hold_after: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
        let target = target.to_owned();
        let (hold_for_thread, after_for_thread) = (Arc::clone(&hold), Arc::clone(&hold_after));
        std::thread::spawn(move || {
            for client in listener.incoming().flatten() {
                let Ok(server) = TcpStream::connect(&target) else { continue };
                let (mut client_read, mut client_write) = (client.try_clone().unwrap(), client);
                let (mut server_read, mut server_write) = (server.try_clone().unwrap(), server);
                let (hold, after) = (Arc::clone(&hold_for_thread), Arc::clone(&after_for_thread));
                std::thread::spawn(move || {
                    let mut buffer = [0_u8; 16384];
                    while let Ok(read) = client_read.read(&mut buffer) {
                        if read == 0 || server_write.write_all(&buffer[..read]).is_err() {
                            break;
                        }
                        let pattern = after.lock().unwrap().clone();
                        if let Some(pattern) = pattern {
                            if buffer[..read].windows(pattern.len()).any(|window| window == pattern.as_slice()) {
                                hold.store(true, Ordering::SeqCst);
                            }
                        }
                    }
                });
                let hold = Arc::clone(&hold_for_thread);
                std::thread::spawn(move || {
                    let mut buffer = [0_u8; 16384];
                    while let Ok(read) = server_read.read(&mut buffer) {
                        if read == 0 {
                            break;
                        }
                        // Replies wait while the node "does not answer".
                        while hold.load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(20));
                        }
                        if client_write.write_all(&buffer[..read]).is_err() {
                            break;
                        }
                    }
                });
            }
        });
        Self { port, hold, hold_after }
    }

    fn uri(&self, query: &str) -> String {
        format!("cassandra://127.0.0.1:{}{query}", self.port)
    }
}

fn target() -> String {
    uri().trim_start_matches("cassandra://").split(['/', '?']).next().unwrap().to_owned()
}

#[test]
#[ignore = "needs TABLEX_CASSANDRA_URL"]
fn a_cancel_ends_the_wait_for_a_node_that_does_not_answer_and_keeps_the_connection() {
    let ctx = load(&uri());
    let proxy = Proxy::new(&target());
    let mut conn = ok(ctx.connect_to(&proxy.uri("")));
    assert_eq!(ok(conn.scalar("SELECT key FROM system.local")), "local");
    proxy.hold.store(true, Ordering::SeqCst);
    let running = ok(conn.spawn_query("SELECT * FROM system.local"));
    std::thread::sleep(Duration::from_millis(500));
    let started = Instant::now();
    conn.cancel(running.operation.id()).unwrap();
    let (code, retryable, _) = rejected(conn.join(running, Duration::from_secs(10)));
    assert_eq!((code.as_str(), retryable), ("query.cancelled", false));
    assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
    // The node answers again: the same connection works.
    proxy.hold.store(false, Ordering::SeqCst);
    assert_eq!(ok(conn.scalar("SELECT key FROM system.local")), "local");
}

#[test]
#[ignore = "needs TABLEX_CASSANDRA_URL"]
fn a_request_to_a_dead_node_ends_at_its_timeout_and_a_lost_write_is_not_called_failed() {
    let ctx = load(&uri());
    let ks = Keyspace::new(&ctx);
    let mut setup = ok(ctx.connect());
    ok(setup.exec(&format!("CREATE TABLE {} (k int PRIMARY KEY, v int)", ks.table("t"))));
    let proxy = Proxy::new(&target());
    let mut conn = ok(ctx.connect_to(&proxy.uri("?request_timeout=2")));
    assert_eq!(ok(conn.scalar("SELECT key FROM system.local")), "local");
    // A read of a node that does not answer: the timeout, retryable, nothing waits for ever.
    proxy.hold.store(true, Ordering::SeqCst);
    let started = Instant::now();
    let (code, retryable, _) = rejected(conn.open_page("SELECT * FROM system.local", 0, 10, false));
    assert_eq!((code.as_str(), retryable), ("query.timeout", true));
    assert!(started.elapsed() >= Duration::from_secs(2) && started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
    // Its check of the key never answered: nothing was written, and it says so.
    let started = Instant::now();
    let (code, retryable, message) = rejected(mutate(&mut conn, &ks.name, "t", "insert", json!({"op": "insert", "values": {"k": 1, "v": 1}})));
    assert_eq!((code.as_str(), retryable), ("mutation.timeout", true));
    assert!(message.contains("nothing was written"), "{message}");
    assert!(started.elapsed() < Duration::from_secs(12), "{:?}", started.elapsed());
    proxy.hold.store(false, Ordering::SeqCst);
    // The write goes out and its reply is held back: it may be applied, and the driver says so.
    *proxy.hold_after.lock().unwrap() = Some(b"INSERT INTO".to_vec());
    let (code, _, message) = rejected(mutate(&mut conn, &ks.name, "t", "insert", json!({"op": "insert", "values": {"k": 2, "v": 2}})));
    assert_eq!(code, "mutation.commit_unknown", "{message}");
    // In a batch the change goes under `unknown`.
    proxy.hold.store(false, Ordering::SeqCst);
    *proxy.hold_after.lock().unwrap() = None;
    let mut fresh = ok(ctx.connect_to(&proxy.uri("?request_timeout=2")));
    *proxy.hold_after.lock().unwrap() = Some(b"INSERT INTO".to_vec());
    let (code, _, message) = rejected(mutate(&mut fresh, &ks.name, "t", "batch", json!({"changes": [
        {"op": "insert", "values": {"k": 3, "v": 3}},
        {"op": "insert", "values": {"k": 4, "v": 4}},
    ]})));
    assert_eq!(code, "mutation.partially_applied", "{message}");
    assert!(message.ends_with("applied: []; failed: []; unknown: [0]; not attempted: [1]"), "{message}");
    *proxy.hold_after.lock().unwrap() = None;
    proxy.hold.store(false, Ordering::SeqCst);
    // Both writes did reach the node.
    std::thread::sleep(Duration::from_millis(500));
    let mut check = ok(ctx.connect());
    assert_eq!(ok(check.rows(&format!("SELECT k FROM {} WHERE k IN (2, 3)", ks.table("t")))).len(), 2);
}

#[test]
#[ignore = "needs TABLEX_CASSANDRA_URL"]
fn connect_failures_are_prompt_and_name_no_password() {
    let ctx = load(&uri());
    let secret = "pa55-secret-w0rd";
    for (uri, bound) in [
        (format!("cassandra://reader:{secret}@127.0.0.1:1?connect_timeout=2"), 15),
        // TLS to a node that speaks plain CQL: the handshake fails, it does not hang.
        (format!("cassandra://reader:{secret}@{}?tls=true&tls_verify=none&connect_timeout=3", target()), 25),
        (format!("cassandra://reader:{secret}@{}/tx_no_such_keyspace_zz", target()), 20),
    ] {
        let started = Instant::now();
        let (code, _, message) = match ctx.connect_to(&uri) {
            Err(Failure::Fail(message)) => ("connect.failed".to_owned(), false, message),
            Err(Failure::Skip(message)) => panic!("{message}"),
            Ok(_) => panic!("connected through `{uri}`"),
        };
        assert!(started.elapsed() < Duration::from_secs(bound), "{:?} for {uri}", started.elapsed());
        assert!(!message.contains(secret), "{message}");
        assert!(message.contains("connect"), "{code}: {message}");
    }
}
