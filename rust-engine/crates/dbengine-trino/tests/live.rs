//! Live tests against a dedicated Trino test server (never a real one: the tests create and drop
//! schemas and tables and run deliberately slow statements). The server needs the stock `tpch`
//! catalog (reads), a `memory` catalog (takes inserts, refuses updates and deletes) and an
//! `iceberg` catalog whose connector changes rows (the checks that need it are skipped without it):
//!
//! ```text
//! mkdir -p trino-test && cd trino-test
//! printf 'connector.name=memory\n' > memory.properties
//! printf 'connector.name=iceberg\niceberg.catalog.type=TESTING_FILE_METASTORE\nhive.metastore.catalog.dir=file:///tmp/iceberg-warehouse\nfs.hadoop.enabled=true\n' > iceberg.properties
//! docker run -d --name tablex-trino-dev -p 127.0.0.1:18080:8080 \
//!   -v $PWD/memory.properties:/etc/trino/catalog/memory.properties:ro \
//!   -v $PWD/iceberg.properties:/etc/trino/catalog/iceberg.properties:ro trinodb/trino:484
//! TABLEX_TRINO_URL='trino://tablex@127.0.0.1:18080/iceberg?query_max_run_time=120s' \
//!   cargo test -p dbengine-trino --test live -- --ignored --nocapture --test-threads=1
//! ```
//!
//! The SQL contract itself is covered by `engine-driver-conformance`'s `trino` test; these cover what
//! is specific to Trino: the type mapping, paging in both modes and the speed of a big fetch, the
//! session that `USE`, `SET SESSION`, `PREPARE` and `START TRANSACTION` change, cancel that keeps the
//! connection, a kill from the server's side, the navigator and `describe_object` over every kind of
//! object, the error mapping, and edits through typed literals on a connector that takes them and
//! one that refuses them.

use engine_driver_conformance::fixtures::TrinoFixture;
use engine_driver_conformance::harness::{Conn, Ctx, Failure};
use engine_driver_conformance::{build_release_dylib, SqlFixture};
use serde_json::{json, Value};
use std::path::Path;
use std::time::{Duration, Instant};

fn uri() -> String {
    std::env::var("TABLEX_TRINO_URL").unwrap_or_else(|_| {
        panic!("set TABLEX_TRINO_URL (for example trino://tablex@127.0.0.1:18080/iceberg?query_max_run_time=120s)")
    })
}

fn load(uri: &str) -> Ctx<'static> {
    let dylib = build_release_dylib(&Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"), "dbengine_trino", &[])
        .expect("build the driver");
    Ctx::load(&dylib, uri, &TrinoFixture).expect("load the driver")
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

fn first_row(conn: &mut Conn<'_>, sql: &str) -> Vec<String> {
    ok(conn.rows(sql)).remove(0)
}

/// Whether the server has the catalog (a test that needs a writable one is skipped without it).
fn has_catalog(conn: &mut Conn<'_>, name: &str) -> bool {
    ok(conn.rows("SHOW CATALOGS")).iter().any(|row| row[0] == name)
}

/// A name no other test of this process (or another process) uses: every test makes its own `Ctx`, whose own counter starts at 0, so
/// `ctx.unique()` repeats across tests that run on threads of one process.
fn unique() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!("{}_{}", std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

/// The slow statement, tagged with a comment no other statement carries, and the text to find it by in `system.runtime.queries`.
fn marked_slow_query() -> (String, String) {
    let marker = format!("tablex-live-{}", unique());
    (format!("/*{marker}*/ {}", TrinoFixture.slow_query(30)), marker)
}

/// A schema of the `iceberg` catalog the test drops first and last (a unique name, so a test never
/// meets another's).
struct Schema<'a> {
    ctx: &'a Ctx<'a>,
    catalog: &'static str,
    name: String,
}

impl<'a> Schema<'a> {
    fn new(ctx: &'a Ctx<'a>, catalog: &'static str) -> Self {
        let name = format!("tx_{}", unique());
        let mut conn = ok(ctx.connect());
        ok(conn.exec(&format!("CREATE SCHEMA {catalog}.{name}")));
        Self { ctx, catalog, name }
    }

    fn table(&self, table: &str) -> String {
        format!("{}.{}.{table}", self.catalog, self.name)
    }
}

impl Drop for Schema<'_> {
    fn drop(&mut self) {
        if let Ok(mut conn) = self.ctx.connect() {
            let _ = conn.exec(&format!("DROP SCHEMA IF EXISTS {}.{} CASCADE", self.catalog, self.name));
        }
    }
}

/// The columns (name, type label) and the cells of a query, as text.
fn labelled(conn: &mut Conn<'_>, sql: &str) -> (Vec<(String, String)>, Vec<Vec<String>>) {
    let page = conn.open_page(sql, 0, 1000, false).unwrap_or_else(|e| panic!("`{sql}`: {e}"));
    let columns = page.columns.iter().map(|c| (c.name.clone(), c.data_type.clone())).collect();
    let rows = ok(conn.rows(sql));
    (columns, rows)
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

#[test]
#[ignore = "needs TABLEX_TRINO_URL"]
fn types_arrive_as_displayable_values() {
    let ctx = load(&uri());
    let mut conn = ok(ctx.connect());
    let (columns, rows) = labelled(
        &mut conn,
        "SELECT CAST(1 AS tinyint) AS ti, CAST(-32768 AS smallint) AS si, 2147483647 AS i, 9223372036854775807 AS bi, \
         true AS bo, CAST(1.5 AS real) AS r, 3.141592653589793e0 AS d, nan() AS nn, infinity() AS inf, \
         DECIMAL '1234567890123456789012345678.0123456789' AS dec, DECIMAL '-0.05' AS small, \
         'h\u{e9}llo \u{65e5}\u{672c}' AS vc, CAST('ab' AS char(4)) AS ch, X'DEADBEEF' AS bin, JSON '{\"a\":[1,2]}' AS js, \
         DATE '2024-02-29' AS dt, DATE '-0001-01-01' AS old, TIME '23:59:59.123' AS tm, \
         CAST(TIMESTAMP '2024-02-29 23:59:59.123456' AS timestamp(6)) AS ts6, \
         CAST(TIMESTAMP '2024-02-29 23:59:59.123456789' AS timestamp(9)) AS ts9, \
         TIMESTAMP '2024-02-29 23:59:59.123 +02:00' AS tz, TIMESTAMP '2024-02-29 23:59:59.123 UTC' AS utc, \
         UUID '12151fd2-7586-11e9-8f9e-2a86e4085a59' AS id, IPADDRESS '2001:db8::1' AS ip, \
         ARRAY[1, 2, 3] AS arr, MAP(ARRAY['k'], ARRAY[1]) AS m, ROW(1, 'x') AS r2, INTERVAL '1' DAY AS iv, \
         TIME '12:00:00.5 +01:00' AS tmz, CAST(NULL AS integer) AS nul",
    );
    for ((name, label), text) in columns.iter().zip(&rows[0]) {
        eprintln!("{name:>5} {label:<32} {text}");
    }
    let cell = |name: &str| rows[0][columns.iter().position(|c| c.0 == name).unwrap_or_else(|| panic!("no {name}"))].clone();
    let label = |name: &str| columns.iter().find(|c| c.0 == name).unwrap().1.clone();
    assert_eq!(cell("ti"), "1");
    assert_eq!(cell("si"), "-32768");
    assert_eq!(cell("bi"), "9223372036854775807");
    assert_eq!(cell("bo"), "true");
    assert_eq!(cell("r"), "1.5");
    assert_eq!(cell("d"), "3.141592653589793");
    assert_eq!(cell("nn"), "NaN");
    assert_eq!(cell("inf"), "inf");
    // A decimal keeps every digit, wider than any float.
    assert_eq!(cell("dec"), "1234567890123456789012345678.0123456789");
    assert_eq!(cell("small"), "-0.05");
    assert_eq!(cell("vc"), "h\u{e9}llo \u{65e5}\u{672c}");
    assert_eq!(cell("ch"), "ab  ");
    assert_eq!(cell("dt"), "2024-02-29");
    assert_eq!(cell("tm"), "23:59:59.123");
    assert_eq!(cell("ts6"), "2024-02-29T23:59:59.123456");
    assert_eq!(cell("ts9"), "2024-02-29T23:59:59.123456789");
    // The instant in UTC, whatever zone the server wrote.
    assert_eq!(cell("tz"), "2024-02-29T21:59:59.123");
    assert_eq!(cell("utc"), "2024-02-29T23:59:59.123");
    assert_eq!(cell("id"), "12151fd2-7586-11e9-8f9e-2a86e4085a59");
    assert_eq!(cell("ip"), "2001:db8::1");
    assert_eq!(cell("arr"), "[1,2,3]");
    assert_eq!(cell("m"), "{\"k\":1}");
    assert_eq!(cell("r2"), "[1,\"x\"]");
    assert_eq!(cell("iv"), "1 00:00:00.000");
    assert_eq!(cell("tmz"), "12:00:00.5+01:00");
    assert_eq!(cell("nul"), "NULL");
    assert_eq!(label("ti"), "tinyint");
    assert_eq!(label("dec"), "decimal(38,10)");
    assert_eq!(label("ch"), "char(4)");
    assert_eq!(label("ts6"), "timestamp(6)");
    assert_eq!(label("tz"), "timestamp(3) with time zone (utc)");
    assert_eq!(label("arr"), "array(integer) (read-only)");
    assert_eq!(label("m"), "map(varchar(1), integer) (read-only)");
    assert_eq!(label("iv"), "interval day to second (read-only)");
    assert_eq!(label("tmz"), "time(1) with time zone (read-only)");
    assert_eq!(label("tm"), "time(3)");
    assert_eq!(label("id"), "uuid");
}

#[test]
#[ignore = "needs TABLEX_TRINO_URL"]
fn paging_walks_a_result_in_both_modes_without_repeats() {
    let ctx = load(&uri());
    let mut conn = ok(ctx.connect());
    // Server-paged: no LIMIT of its own, the server cuts it. Client-paged: a LIMIT, rows are skipped
    // on arrival. Both give the same pages.
    let ordered = TrinoFixture.numbers(2500);
    let limited = format!("{ordered} LIMIT 100000");
    for (label, sql) in [("server", ordered), ("client", limited)] {
        let mut seen = 0_u64;
        let mut offset = 0;
        loop {
            let page = conn.open_page(&sql, offset, 1000, false).unwrap();
            let cells = page_cells(&mut conn, &page);
            let expected: Vec<String> = (offset + 1..=offset + page.row_count).map(|n| n.to_string()).collect();
            assert_eq!(cells, expected, "{label} at offset {offset}");
            seen += page.row_count;
            offset += page.row_count;
            if !page.flags.truncated {
                break;
            }
        }
        assert_eq!(seen, 2500, "{label}");
    }
    // SHOW has no LIMIT clause: it is paged here.
    let page = conn.open_page("SHOW CATALOGS", 1, 2, false).unwrap();
    assert_eq!(page.row_count, 2);
}

#[test]
#[ignore = "needs TABLEX_TRINO_URL"]
fn a_big_result_arrives_fast_and_a_page_of_a_huge_one_is_not_read_to_its_end() {
    let ctx = load(&uri());
    let mut conn = ok(ctx.connect());
    // 1.5 million rows of eight columns: the page of 100 000 is read, the rest is cancelled.
    let started = Instant::now();
    let page = conn.open_page("SELECT * FROM tpch.sf1.orders", 0, 100_000, false).unwrap();
    let took = started.elapsed();
    eprintln!("100000 rows, 9 columns of 1500000: {took:?}");
    assert_eq!((page.row_count, page.flags.truncated), (100_000, true));
    assert!(took < Duration::from_secs(15), "{took:?}");
    // All the 60 175 rows of a table that is read to its end.
    let started = Instant::now();
    let page = conn.open_page("SELECT * FROM tpch.tiny.lineitem", 0, 100_000, false).unwrap();
    eprintln!("60175 rows, 16 columns: {:?}", started.elapsed());
    assert_eq!((page.row_count, page.flags.truncated), (60_175, false));
    // A second page of a client-paged read skips what came before without decoding it.
    let started = Instant::now();
    let page = conn.open_page("SELECT * FROM tpch.sf1.orders LIMIT 1000000", 900_000, 100_000, false).unwrap();
    eprintln!("rows 900000..1000000 of a client-paged read: {:?}", started.elapsed());
    assert_eq!((page.row_count, page.flags.truncated), (100_000, false));
    // A cross join of billions of rows: reading it to the end would never return.
    let started = Instant::now();
    let page = conn
        .open_page("SELECT a.orderkey, b.custkey FROM tpch.sf1.orders a CROSS JOIN tpch.sf1.orders b LIMIT 1000000000", 0, 200, false)
        .unwrap();
    assert_eq!((page.row_count, page.flags.truncated), (200, true));
    assert!(started.elapsed() < Duration::from_secs(20), "{:?}", started.elapsed());
    assert_eq!(ok(conn.scalar("SELECT 1")), "1");
}

#[test]
#[ignore = "needs TABLEX_TRINO_URL"]
fn run_to_end_keeps_a_page_of_rows_and_reads_the_rest() {
    let ctx = load(&uri());
    let mut conn = ok(ctx.connect());
    let page = conn
        .open_page_with("SELECT * FROM tpch.tiny.lineitem", 0, 10, json!({"run_to_end": true}))
        .unwrap();
    assert_eq!((page.row_count, page.flags.truncated), (10, false));
    // More than one statement, or an offset, is not a run to the end.
    let error = rejected(conn.open_page_with("SELECT 1; SELECT 2", 0, 10, json!({"run_to_end": true})));
    assert_eq!(error.0, "query.bad_request");
    let error = rejected(conn.open_page_with("SELECT 1", 5, 10, json!({"run_to_end": true})));
    assert_eq!(error.0, "query.bad_request");
}

#[test]
#[ignore = "needs TABLEX_TRINO_URL"]
fn read_only_is_refused_instead_of_promised() {
    let ctx = load(&uri());
    let mut conn = ok(ctx.connect());
    let error = rejected(conn.open_page_with("SELECT 1", 0, 10, json!({"read_only": true})));
    assert_eq!(error.0, "query.unsupported");
}

#[test]
#[ignore = "needs TABLEX_TRINO_URL"]
fn the_session_carries_use_set_session_and_prepare_across_statements_and_queries() {
    let ctx = load(&uri());
    let mut conn = ok(ctx.connect());
    // `USE` in a script moves the statements after it.
    let rows = ok(conn.rows("USE tpch.tiny; SELECT count(*) FROM nation"));
    assert_eq!(rows, [["25"]]);
    // ... and the connection: the next query is in the same place.
    assert_eq!(first_row(&mut conn, "SELECT current_catalog, current_schema"), ["tpch", "tiny"]);
    ok(conn.exec("SET SESSION query_max_run_time = '17m'"));
    let rows = ok(conn.rows("SHOW SESSION LIKE 'query_max_run_time'"));
    assert_eq!(rows[0][1], "17m", "{rows:?}");
    ok(conn.exec("PREPARE by_key FROM SELECT name FROM nation WHERE nationkey = ?"));
    // `EXECUTE` runs what the check cannot see: it is asked about.
    let error = rejected(conn.open_page("EXECUTE by_key USING 3", 0, 10, false));
    assert_eq!(error.0, "query.confirmation_required");
    let page = conn.open_page("EXECUTE by_key USING 3", 0, 10, true).unwrap();
    assert_eq!(page_cells(&mut conn, &page), ["CANADA"]);
    // A second connection does not see any of it.
    let mut other = ok(ctx.connect());
    assert_ne!(first_row(&mut other, "SELECT current_catalog")[0], "tpch");
    ok(conn.exec("RESET SESSION query_max_run_time"));
    ok(conn.exec("DEALLOCATE PREPARE by_key"));
    let error = rejected(conn.open_page("EXECUTE by_key USING 3", 0, 10, true));
    assert_eq!(error.0, "query.failed");
    assert!(error.2.contains("by_key"), "{}", error.2);
    // The request's catalog and schema are where its statement runs.
    let request = json!({
        "kind": "sql", "operation_id": 1, "database": "tpch", "object": null, "offset": 0, "limit": 10,
        "payload": {"sql": "SELECT count(*) FROM region", "schema": "sf1"}
    });
    let operation = conn.session.begin_operation().unwrap();
    let mut request = request;
    request["operation_id"] = json!(operation.id());
    let page = conn.session.open_query(&request.to_string()).unwrap();
    assert_eq!(page_cells(&mut conn, &page), ["5"]);
}

#[test]
#[ignore = "needs TABLEX_TRINO_URL"]
fn session_properties_and_the_time_zone_of_the_uri_apply() {
    let uri = format!("{}{}time_zone=Europe/Vienna&query_max_run_time=3h", uri(), if uri().contains('?') { '&' } else { '?' });
    let ctx = load(&uri);
    let mut conn = ok(ctx.connect());
    assert_eq!(ok(conn.scalar("SELECT current_timezone()")), "Europe/Vienna");
    let rows = ok(conn.rows("SHOW SESSION LIKE 'query_max_run_time'"));
    assert_eq!(rows[0][1], "3h", "{rows:?}");
    // The default session is UTC, so zone-aware values come as the instants they are.
    let ctx = load(&self::uri());
    let mut conn = ok(ctx.connect());
    assert_eq!(ok(conn.scalar("SELECT current_timezone()")), "UTC");
    let (columns, rows) = labelled(&mut conn, "SELECT TIMESTAMP '2024-06-01 12:00:00 +02:00', TIMESTAMP '2024-06-01 12:00:00 Europe/Vienna'");
    assert_eq!(rows[0][0], "2024-06-01T10:00:00");
    // A named region cannot be converted here: the column is the server's text, never a wrong instant.
    assert_eq!(rows[0][1], "2024-06-01 12:00:00 Europe/Vienna");
    assert_eq!(columns[0].1, "timestamp(0) with time zone (utc)");
    assert_eq!(columns[1].1, "timestamp(0) with time zone (read-only)");
}

#[test]
#[ignore = "needs TABLEX_TRINO_URL"]
fn a_user_transaction_spans_statements_and_ends_with_commit_or_rollback() {
    let ctx = load(&uri());
    let mut conn = ok(ctx.connect());
    if !has_catalog(&mut conn, "iceberg") {
        eprintln!("skipped: no iceberg catalog");
        return;
    }
    // A transaction that only reads: two statements and a COMMIT are one transaction.
    ok(conn.exec("START TRANSACTION"));
    assert_eq!(ok(conn.scalar("SELECT count(*) FROM tpch.tiny.nation")), "25");
    assert_eq!(ok(conn.scalar("SELECT count(*) FROM tpch.tiny.region")), "5");
    ok(conn.exec("COMMIT"));
    // The same statement, now outside any transaction, would be refused if the id were still sent.
    let error = rejected(conn.open_page("COMMIT", 0, 10, true));
    assert!(error.2.contains("No transaction in progress") || error.2.contains("transaction"), "{}", error.2);
    // A failed statement aborts the transaction (as the server says); ROLLBACK ends it and the
    // connection is as before.
    ok(conn.exec("START TRANSACTION"));
    let error = rejected(conn.open_page("SELECT * FROM tpch.tiny.nope", 0, 10, false));
    assert_eq!(error.0, "query.failed");
    let error = rejected(conn.open_page("SELECT 1", 0, 10, false));
    assert!(error.2.contains("aborted"), "{}", error.2);
    ok(conn.exec("ROLLBACK"));
    assert_eq!(ok(conn.scalar("SELECT 1")), "1");
}

#[test]
#[ignore = "needs TABLEX_TRINO_URL"]
fn errors_name_the_failure_and_pick_the_wire_code() {
    let ctx = load(&uri());
    let mut conn = ok(ctx.connect());
    let (code, retryable, message) = rejected(conn.open_page("SELEC 1", 0, 10, false));
    assert_eq!((code.as_str(), retryable), ("query.failed", false));
    assert!(message.contains("line 1:") && message.contains("(SYNTAX_ERROR)"), "{message}");
    let (code, _, message) = rejected(conn.open_page("SELECT * FROM tpch.tiny.nope", 0, 10, false));
    assert_eq!(code, "query.failed");
    assert!(message.contains("does not exist") && message.contains("TABLE_NOT_FOUND"), "{message}");
    let (code, _, message) = rejected(conn.open_page("SELECT 1/0", 0, 10, false));
    assert_eq!(code, "query.failed");
    assert!(message.contains("DIVISION_BY_ZERO"), "{message}");
    // Dangerous statements are refused up front, with their reason.
    let (code, _, message) = rejected(conn.open_page("DROP TABLE memory.default.nothing_here", 0, 10, false));
    assert_eq!(code, "query.confirmation_required");
    assert!(message.contains("DROP"), "{message}");
    let (code, ..) = rejected(conn.open_page("CALL system.runtime.kill_query('x', 'y')", 0, 10, false));
    assert_eq!(code, "query.confirmation_required");
    // The connection survived every one of them.
    assert_eq!(ok(conn.scalar("SELECT 1")), "1");
}

#[test]
#[ignore = "needs TABLEX_TRINO_URL"]
fn cancel_stops_a_running_query_and_keeps_the_connection() {
    let ctx = load(&uri());
    let mut conn = ok(ctx.connect());
    let (slow, marker) = marked_slow_query();
    let running = ok(conn.spawn_query(&slow));
    std::thread::sleep(Duration::from_millis(1500));
    let started = Instant::now();
    conn.cancel(running.operation.id()).expect("cancel");
    let (code, retryable, _) = rejected(conn.join(running, Duration::from_secs(20)));
    assert_eq!((code.as_str(), retryable), ("query.cancelled", false));
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
    // The connection is as before, and the server saw a cancelled query, not an abandoned one.
    assert_eq!(ok(conn.scalar("SELECT 1")), "1");
    let state = ok(conn.scalar(&format!(
        "SELECT state || ' ' || coalesce(error_code, '') FROM system.runtime.queries WHERE query LIKE '/*{marker}*/%' ORDER BY created DESC LIMIT 1"
    )));
    assert_eq!(state, "FAILED USER_CANCELED");
}

#[test]
#[ignore = "needs TABLEX_TRINO_URL"]
fn a_cancel_that_races_the_start_of_the_statement_is_not_lost() {
    let ctx = load(&uri());
    let mut conn = ok(ctx.connect());
    for round in 0..5 {
        let running = ok(conn.spawn_query(&TrinoFixture.slow_query(30)));
        // Right away: the first reply may not be in yet, so there is no uri to delete.
        std::thread::sleep(Duration::from_millis(round * 3));
        let started = Instant::now();
        conn.cancel(running.operation.id()).expect("cancel");
        let (code, ..) = rejected(conn.join(running, Duration::from_secs(20)));
        assert_eq!(code, "query.cancelled", "round {round}");
        assert!(started.elapsed() < Duration::from_secs(10), "round {round}: {:?}", started.elapsed());
    }
    assert_eq!(ok(conn.scalar("SELECT 1")), "1");
}

#[test]
#[ignore = "needs TABLEX_TRINO_URL"]
fn a_query_killed_on_the_server_is_interrupted_not_cancelled() {
    let ctx = load(&uri());
    let mut conn = ok(ctx.connect());
    let mut other = ok(ctx.connect());
    let (slow, marker) = marked_slow_query();
    let running = ok(conn.spawn_query(&slow));
    std::thread::sleep(Duration::from_millis(1500));
    let id = ok(other.scalar(&format!(
        "SELECT query_id FROM system.runtime.queries WHERE state = 'RUNNING' AND query LIKE '/*{marker}*/%' LIMIT 1"
    )));
    ok(other.exec(&format!("CALL system.runtime.kill_query(query_id => '{id}', message => 'killed by a test')")));
    let (code, retryable, message) = rejected(conn.join(running, Duration::from_secs(20)));
    assert_eq!((code.as_str(), retryable), ("query.interrupted", true), "{message}");
    assert!(message.contains("killed by a test"), "{message}");
    assert_eq!(ok(conn.scalar("SELECT 1")), "1");
}

#[test]
#[ignore = "needs TABLEX_TRINO_URL"]
fn the_navigator_lists_catalogs_schemas_tables_and_columns() {
    let ctx = load(&uri());
    let mut conn = ok(ctx.connect());
    let labels = |page: &engine_driver_api::NavigatorPage| page.nodes.iter().map(|n| n.label.clone()).collect::<Vec<_>>();
    let page = conn.nav(&json!({"parent": null, "database": null, "payload": null, "cursor": null, "limit": 0})).unwrap();
    let catalogs = labels(&page);
    for name in ["system", "tpch", "memory"] {
        assert!(catalogs.contains(&name.to_owned()), "{catalogs:?}");
    }
    assert!(page.nodes.iter().all(|n| n.kind == "database" && n.has_children));
    // Schemas of a catalog, paged.
    let schemas = conn.nav(&json!({"parent": "database:tpch", "database": "tpch", "payload": {"database": "tpch"}, "cursor": null, "limit": 2})).unwrap();
    assert_eq!(schemas.nodes.len(), 2);
    let cursor = schemas.next_cursor.clone().expect("more schemas");
    let more = conn.nav(&json!({"parent": "database:tpch", "database": "tpch", "payload": {"database": "tpch"}, "cursor": cursor, "limit": 100})).unwrap();
    let all: Vec<String> = labels(&schemas).into_iter().chain(labels(&more)).collect();
    assert!(all.contains(&"tiny".to_owned()) && all.contains(&"sf1".to_owned()) && all.contains(&"information_schema".to_owned()), "{all:?}");
    assert_eq!(schemas.nodes[0].payload["database"], "tpch");
    // Tables of a schema, filtered by a literal substring (`_` is not a wildcard).
    let request = |payload: Value| json!({"parent": null, "database": "tpch", "payload": payload, "cursor": null, "limit": 0});
    let tables = conn.nav(&request(json!({"database": "tpch", "schema": "tiny"}))).unwrap();
    assert_eq!(labels(&tables), ["customer", "lineitem", "nation", "orders", "part", "partsupp", "region", "supplier"]);
    assert!(tables.nodes.iter().all(|n| n.kind == "table" && n.actions.contains(&"describe".to_owned())));
    let filtered = conn.nav(&request(json!({"database": "tpch", "schema": "tiny", "filter": "PART"}))).unwrap();
    assert_eq!(labels(&filtered), ["part", "partsupp"]);
    assert!(conn.nav(&request(json!({"database": "tpch", "schema": "tiny", "filter": "_"}))).unwrap().nodes.is_empty());
    let paged = conn
        .nav(&json!({"parent": null, "database": "tpch", "payload": {"database": "tpch", "schema": "tiny"}, "cursor": "3", "limit": 2}))
        .unwrap();
    assert_eq!(labels(&paged), ["orders", "part"]);
    assert_eq!(paged.next_cursor.as_deref(), Some("5"));
    // Other kinds have no objects here; materialized views are listed apart.
    let none = conn.nav(&request(json!({"database": "tpch", "schema": "tiny", "kind": "function"}))).unwrap();
    assert!(none.nodes.is_empty());
    let views = conn.nav(&request(json!({"database": "tpch", "schema": "tiny", "kind": "materialized_view"})));
    assert!(views.map(|page| page.nodes.is_empty()).unwrap_or(true));
    // Columns of a table, with their types.
    let columns = conn.nav(&request(json!({"database": "tpch", "schema": "tiny", "object": "nation"}))).unwrap();
    assert_eq!(labels(&columns), ["nationkey", "name", "regionkey", "comment"]);
    assert_eq!(columns.nodes[0].subtitle.as_deref(), Some("bigint"));
    assert_eq!(columns.nodes[1].subtitle.as_deref(), Some("varchar(25)"));
    assert!(columns.nodes.iter().all(|n| n.kind == "column"));
    // The columns of every table of a schema, in keyset pages.
    let expected: i64 = ok(conn.scalar("SELECT count(*) FROM tpch.information_schema.columns WHERE table_schema = 'tiny'")).parse().unwrap();
    let mut seen = 0;
    let mut cursor = Value::Null;
    let mut last = String::new();
    loop {
        let page = conn
            .nav(&json!({"parent": null, "database": "tpch", "payload": {"database": "tpch", "schema": "tiny", "columns": true}, "cursor": cursor, "limit": 7}))
            .unwrap();
        for node in &page.nodes {
            let id = format!("{}.{}", node.payload["object"].as_str().unwrap(), node.label);
            assert_ne!(id, last, "a column twice");
            last = id;
        }
        seen += page.nodes.len() as i64;
        match page.next_cursor {
            Some(next) => cursor = json!(next),
            None => break,
        }
    }
    assert_eq!(seen, expected);
    // A catalog that does not exist is an error, not an empty tree.
    let (code, ..) = rejected(conn.nav(&json!({"parent": null, "database": "nope", "payload": {"database": "nope"}, "cursor": null, "limit": 0})));
    assert_eq!(code, "navigator.failed");
}

#[test]
#[ignore = "needs TABLEX_TRINO_URL"]
fn describe_object_gives_columns_and_the_create_statement_of_every_kind_of_object() {
    let ctx = load(&uri());
    let mut conn = ok(ctx.connect());
    let schema = Schema::new(&ctx, "memory");
    ok(conn.exec(&format!("CREATE TABLE {} (id integer NOT NULL, name varchar(10) COMMENT 'the name')", schema.table("t"))));
    ok(conn.exec(&format!("CREATE VIEW {} AS SELECT id FROM {}", schema.table("v"), schema.table("t"))));
    let describe = |conn: &mut Conn<'_>, catalog: &str, schema: &str, object: &str| {
        conn.describe(&json!({"database": catalog, "schema": schema, "object": object}))
    };
    let table: engine_driver_api::sql::TableProperties =
        serde_json::from_value(describe(&mut conn, "memory", &schema.name, "t").unwrap()).unwrap();
    assert_eq!(table.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["id", "name"]);
    assert_eq!(table.columns[0].data_type, "integer");
    assert!(!table.columns[0].nullable && table.columns[1].nullable);
    assert_eq!(table.columns[1].comment.as_deref(), Some("the name"));
    let ddl = table.ddl.unwrap();
    assert!(ddl.starts_with("CREATE TABLE memory.") && ddl.contains("varchar(10)"), "{ddl}");
    let view: engine_driver_api::sql::TableProperties =
        serde_json::from_value(describe(&mut conn, "memory", &schema.name, "v").unwrap()).unwrap();
    let view_ddl = view.ddl.clone().unwrap_or_default();
    assert!(view_ddl.starts_with("CREATE VIEW "), "{view_ddl:?}");
    let nation: engine_driver_api::sql::TableProperties =
        serde_json::from_value(describe(&mut conn, "tpch", "tiny", "nation").unwrap()).unwrap();
    assert_eq!(nation.columns.len(), 4);
    for missing in [("memory", schema.name.as_str(), "nope"), ("memory", "no_schema", "t"), ("no_catalog", "x", "t")] {
        let (code, ..) = rejected(describe(&mut conn, missing.0, missing.1, missing.2));
        assert_eq!(code, "describe.not_found", "{missing:?}");
    }
    // A view is listed as a view.
    let page = conn
        .nav(&json!({"parent": null, "database": "memory", "payload": {"database": "memory", "schema": schema.name}, "cursor": null, "limit": 0}))
        .unwrap();
    let kinds: Vec<(&str, &str)> = page.nodes.iter().map(|n| (n.label.as_str(), n.kind.as_str())).collect();
    assert_eq!(kinds, [("t", "table"), ("v", "view")]);
}

#[test]
#[ignore = "needs TABLEX_TRINO_URL"]
fn a_connector_that_cannot_update_says_so_and_a_half_applied_batch_is_reported() {
    let ctx = load(&uri());
    let mut conn = ok(ctx.connect());
    let schema = Schema::new(&ctx, "memory");
    ok(conn.exec(&format!("CREATE TABLE {} (id integer, name varchar(10))", schema.table("m"))));
    let mutate = |conn: &mut Conn<'_>, kind: &str, payload: Value| {
        let operation = conn.session.begin_operation().unwrap();
        conn.session.mutate(&engine_driver_api::MutationRequest {
            operation_id: operation.id(),
            kind: kind.into(),
            database: Some("memory".into()),
            object: Some("m".into()),
            identity: json!({"schema": schema.name}),
            payload,
        })
    };
    // Inserts go through, in one statement for a batch.
    let inserted = mutate(&mut conn, "batch", json!({"changes": [
        {"op": "insert", "values": {"id": 1, "name": "a"}},
        {"op": "insert", "values": {"id": 2, "name": "b"}},
    ]}))
    .unwrap();
    assert_eq!(inserted.affected_rows, 2);
    assert_eq!(ok(conn.scalar(&format!("SELECT count(*) FROM {}", schema.table("m")))), "2");
    // An update is the connector's refusal, with its words, and nothing changed.
    let (code, retryable, message) = rejected(mutate(&mut conn, "update", json!({"op": "update", "key": {"id": 1}, "values": {"name": "z"}})));
    assert_eq!((code.as_str(), retryable), ("mutation.unsupported", false));
    assert!(message.contains("does not support"), "{message}");
    let (code, ..) = rejected(mutate(&mut conn, "delete", json!({"op": "delete", "key": {"id": 1}})));
    assert_eq!(code, "mutation.unsupported");
    // A batch whose first write is accepted and second is refused is reported with its indexes.
    let (code, _, message) = rejected(mutate(&mut conn, "batch", json!({"changes": [
        {"op": "insert", "values": {"id": 3, "name": "c"}},
        {"op": "update", "key": {"id": 1}, "values": {"name": "z"}},
    ]})));
    assert_eq!(code, "mutation.partially_applied");
    assert!(message.ends_with("applied: [0]; failed: [1]; unknown: []; not attempted: []"), "{message}");
    assert_eq!(ok(conn.scalar(&format!("SELECT count(*) FROM {}", schema.table("m")))), "3");
    // A batch with a change the driver can see is bad changes nothing.
    let (code, ..) = rejected(mutate(&mut conn, "batch", json!({"changes": [
        {"op": "insert", "values": {"id": 4, "name": "d"}},
        {"op": "insert", "values": {"id": 5, "name": "far too long for varchar(10)"}},
    ]})));
    assert_eq!(code, "mutation.invalid_value");
    assert_eq!(ok(conn.scalar(&format!("SELECT count(*) FROM {}", schema.table("m")))), "3");
}

#[test]
#[ignore = "needs TABLEX_TRINO_URL"]
fn edits_go_through_typed_literals_and_read_back_exactly() {
    let ctx = load(&uri());
    let mut conn = ok(ctx.connect());
    if !has_catalog(&mut conn, "iceberg") {
        eprintln!("skipped: no iceberg catalog");
        return;
    }
    let schema = Schema::new(&ctx, "iceberg");
    let table = schema.table("e");
    ok(conn.exec(&format!(
        "CREATE TABLE {table} (id bigint, ti tinyint, d decimal(20,4), r double, name varchar(12), c char(4), flag boolean, \
         day date, ts timestamp(6), tz timestamp(6) with time zone, bin varbinary, u uuid, tm time(3))"
    )));
    let mutate = |conn: &mut Conn<'_>, kind: &str, payload: Value| {
        let operation = conn.session.begin_operation().unwrap();
        conn.session.mutate(&engine_driver_api::MutationRequest {
            operation_id: operation.id(),
            kind: kind.into(),
            database: Some("iceberg".into()),
            object: Some("e".into()),
            identity: json!({"schema": schema.name}),
            payload,
        })
    };
    let nasty = "x'); DROP TABLE e; -- \u{e9}\u{65e5} \\ \n";
    let inserted = mutate(&mut conn, "insert", json!({"op": "insert", "values": {
        "id": "9007199254740993", "ti": -128, "d": "1234567890123456.1234", "r": 0.1, "name": nasty.chars().take(12).collect::<String>(),
        "c": "ab", "flag": true, "day": "2024-02-29", "ts": "2024-02-29T23:59:59.123456",
        "tz": "2024-02-29T23:59:59.123456+02:00", "bin": "0xdeadbeef", "u": "12151FD2-7586-11E9-8F9E-2A86E4085A59", "tm": "23:59:59.5"
    }}))
    .unwrap();
    assert_eq!(inserted.affected_rows, 1);
    let row = first_row(
        &mut conn,
        &format!("SELECT CAST(id AS varchar), ti, d, r, name, c, flag, day, ts, tz, to_hex(bin), u, tm FROM {table}"),
    );
    assert_eq!(row[0], "9007199254740993");
    assert_eq!(row[1], "-128");
    assert_eq!(row[2], "1234567890123456.1234");
    assert_eq!(row[3], "0.1");
    assert_eq!(row[4], nasty.chars().take(12).collect::<String>());
    // Iceberg keeps a `char` as text without padding.
    assert!(row[5].starts_with("ab"), "{:?}", row[5]);
    assert_eq!(row[7], "2024-02-29");
    assert_eq!(row[8], "2024-02-29T23:59:59.123456");
    // The zone the value was written in is the instant, shown in UTC.
    assert_eq!(row[9], "2024-02-29T21:59:59.123456");
    assert_eq!(row[10], "DEADBEEF");
    assert_eq!(row[11], "12151fd2-7586-11e9-8f9e-2a86e4085a59");
    assert!(row[12].starts_with("23:59:59.5"), "{:?}", row[12]);
    // Update and delete by keys of several types; every one addresses exactly one row.
    mutate(&mut conn, "insert", json!({"op": "insert", "values": {"id": 2, "name": "second", "d": null}})).unwrap();
    let updated = mutate(&mut conn, "update", json!({"op": "update", "key": {"id": "9007199254740993", "ti": -128, "d": "1234567890123456.1234", "tz": "2024-02-29T21:59:59.123456Z", "bin": "0xdeadbeef", "ts": "2024-02-29 23:59:59.123456", "u": "12151fd2-7586-11e9-8f9e-2a86e4085a59"}, "values": {"name": "it's", "flag": false, "r": "NaN"}})).unwrap();
    assert_eq!(updated.affected_rows, 1);
    assert_eq!(
        first_row(&mut conn, &format!("SELECT name, flag, is_nan(r) FROM {table} WHERE id = 9007199254740993")),
        ["it's", "false", "true"]
    );
    // A NaN key finds the NaN, a null key finds the null, one row each.
    mutate(&mut conn, "update", json!({"op": "update", "key": {"r": "NaN"}, "values": {"name": "nan"}})).unwrap();
    mutate(&mut conn, "update", json!({"op": "update", "key": {"d": null}, "values": {"name": "null d"}})).unwrap();
    assert_eq!(ok(conn.scalar(&format!("SELECT name FROM {table} WHERE id = 2"))), "null d");
    assert_eq!(ok(conn.scalar(&format!("SELECT name FROM {table} WHERE id = 9007199254740993"))), "nan");
    // A key that matches no row or two rows changes nothing.
    ok(conn.exec(&format!("INSERT INTO {table} (id, name) VALUES (7, 'twin'), (7, 'twin')")));
    let (code, ..) = rejected(mutate(&mut conn, "update", json!({"op": "update", "key": {"id": 7}, "values": {"name": "x"}})));
    assert_eq!(code, "mutation.identity_not_unique");
    let (code, ..) = rejected(mutate(&mut conn, "delete", json!({"op": "delete", "key": {"id": 8}})));
    assert_eq!(code, "mutation.no_rows_affected");
    assert_eq!(ok(conn.scalar(&format!("SELECT count(*) FROM {table} WHERE name = 'twin'"))), "2");
    // Values the column cannot hold are refused before anything is written (Iceberg keeps `tinyint`
    // as `integer` and `varchar(n)` and `char(n)` as unbounded text, so the range and length checks
    // are the memory catalog's, above, and the unit tests').
    for (column, value) in [("d", json!("1.23456")), ("day", json!("2024-02-30")), ("bin", json!("hello")), ("u", json!("nope"))] {
        let result = mutate(&mut conn, "insert", json!({"op": "insert", "values": {"id": 100, column: value}}));
        assert!(result.is_err(), "{column} was accepted");
        let (code, ..) = rejected(result);
        assert_eq!(code, "mutation.invalid_value", "{column}");
    }
    assert_eq!(ok(conn.scalar(&format!("SELECT count(*) FROM {table} WHERE id = 100"))), "0");
    // Delete by key.
    let deleted = mutate(&mut conn, "delete", json!({"op": "delete", "key": {"id": 2}})).unwrap();
    assert_eq!(deleted.affected_rows, 1);
    assert_eq!(ok(conn.scalar(&format!("SELECT count(*) FROM {table} WHERE id = 2"))), "0");
    // A batch addresses rows it inserts itself, in order.
    mutate(&mut conn, "batch", json!({"changes": [
        {"op": "insert", "values": {"id": 50, "name": "b1"}},
        {"op": "update", "key": {"id": 50}, "values": {"name": "b2"}},
        {"op": "insert", "values": {"id": 51, "name": "b3"}},
        {"op": "delete", "key": {"id": 51}},
    ]})).unwrap();
    assert_eq!(ok(conn.rows(&format!("SELECT id, name FROM {table} WHERE id BETWEEN 50 AND 60 ORDER BY id"))), [["50", "b2"]]);
}

#[test]
#[ignore = "needs TABLEX_TRINO_URL"]
fn a_wrong_url_or_a_dead_server_fails_the_connect_with_a_reason() {
    let dylib = build_release_dylib(&Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"), "dbengine_trino", &[]).unwrap();
    let ctx = Ctx::load_bare(&dylib, &uri(), &TrinoFixture).expect("load the driver");
    let connect = |uri: &str| match ctx.connect_to(uri) {
        Ok(_) => panic!("{uri} connected"),
        Err(Failure::Fail(message) | Failure::Skip(message)) => message,
    };
    assert!(connect("trino://tablex@127.0.0.1:1/memory").contains("cannot reach Trino"), "dead port");
    assert!(connect("trino://tablex:secret@127.0.0.1:18080/memory").contains("password is sent only over TLS"));
    assert!(connect("trino://tablex@127.0.0.1:18080/a/b/c").contains("path must be"));
    assert!(connect("postgres://127.0.0.1").contains("unsupported URI scheme"));
}
