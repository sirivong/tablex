//! Live tests against dedicated Elasticsearch and OpenSearch clusters (never real ones: the tests
//! create and delete indices and run deliberately slow searches). Each test runs against every
//! cluster whose variable is set (`TABLEX_ELASTICSEARCH_URL`, `TABLEX_OPENSEARCH_URL`), and
//! fails if neither is:
//!
//! ```text
//! docker run -d --name tablex-elasticsearch-dev -p 127.0.0.1:19200:9200 -m 1536m \
//!   -e discovery.type=single-node -e ELASTIC_PASSWORD=<password> \
//!   -e ES_JAVA_OPTS='-Xms512m -Xmx512m' -e xpack.ml.enabled=false \
//!   docker.elastic.co/elasticsearch/elasticsearch:8.19.26
//! docker cp tablex-elasticsearch-dev:/usr/share/elasticsearch/config/certs/http_ca.crt ./es-ca.crt
//! docker run -d --name tablex-opensearch-dev -p 127.0.0.1:19201:9200 -m 1536m \
//!   -e discovery.type=single-node -e OPENSEARCH_INITIAL_ADMIN_PASSWORD=<password> \
//!   -e OPENSEARCH_JAVA_OPTS='-Xms512m -Xmx512m' opensearchproject/opensearch:2.19.9
//! docker cp tablex-opensearch-dev:/usr/share/opensearch/config/root-ca.pem ./os-ca.pem
//! TABLEX_ELASTICSEARCH_URL='elasticsearch://elastic:<password>@127.0.0.1:19200?secure=true&ca_cert=./es-ca.crt' \
//! TABLEX_OPENSEARCH_URL='opensearch://admin:<password>@127.0.0.1:19201?secure=true&ca_cert=./os-ca.pem' \
//!   cargo test -p dbengine-elasticsearch --test live -- --ignored --nocapture --test-threads=1
//! ```
//!
//! The SQL contract itself is covered by `engine-driver-conformance`'s `elasticsearch` and
//! `opensearch` tests; these cover what is specific to a search engine: authentication and TLS,
//! the type mapping, paging in both languages, the read-only guarantee, cancel, the navigator and
//! `describe_object` over indices, aliases and data streams, and edits by `_id`.

use engine_driver_conformance::fixtures::ElasticsearchFixture;
use engine_driver_conformance::harness::{Conn, Ctx, Failure};
use engine_driver_conformance::build_release_dylib;
use engine_driver_host::LoaderError;
use engine_driver_api::{MutationRequest, MutationResult, NavigatorPage};
use serde_json::{json, Value};
use std::path::Path;
use std::time::{Duration, Instant};

fn uris() -> Vec<(&'static str, String)> {
    let found: Vec<_> = [
        ("elasticsearch", "TABLEX_ELASTICSEARCH_URL"),
        ("opensearch", "TABLEX_OPENSEARCH_URL"),
    ]
    .into_iter()
    .filter_map(|(label, variable)| Some((label, std::env::var(variable).ok()?)))
    .collect();
    assert!(
        !found.is_empty(),
        "set TABLEX_ELASTICSEARCH_URL and/or TABLEX_OPENSEARCH_URL (see the top of this file)"
    );
    found
}

fn load(uri: &str) -> Ctx<'static> {
    let dylib = build_release_dylib(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"),
        "dbengine_elasticsearch",
        &[],
    )
    .expect("build the driver");
    Ctx::load_bare(&dylib, uri, &ElasticsearchFixture).expect("load the driver")
}

/// Runs `test` once per configured cluster.
fn each(test: impl Fn(&str, &Ctx<'static>)) {
    for (label, uri) in uris() {
        eprintln!("--- {label}");
        test(label, &load(&uri));
    }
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

/// An index the test deletes first and last.
struct Index<'a> {
    ctx: &'a Ctx<'a>,
    name: String,
}

impl<'a> Index<'a> {
    fn new(ctx: &'a Ctx<'a>, conn: &mut Conn<'_>, mappings: Value) -> Self {
        let name = format!("txlive_{}", unique());
        ok(conn.exec(&format!("PUT {name} {}", json!({"mappings": mappings}))));
        Self { ctx, name }
    }

    /// Indexes `docs` (`(id, source)`) and refreshes.
    fn fill(&self, conn: &mut Conn<'_>, docs: &[(&str, Value)]) {
        let mut text = format!("POST {}/_bulk?refresh=true\n", self.name);
        for (id, source) in docs {
            text.push_str(&format!("{}\n{source}\n", json!({"index": {"_id": id}})));
        }
        ok(conn.exec(&text));
    }
}

impl Drop for Index<'_> {
    fn drop(&mut self) {
        if let Ok(mut conn) = self.ctx.connect() {
            let _ = conn.exec(&format!("DELETE {}?ignore_unavailable=true", self.name));
        }
    }
}

/// Rows of a confirmed request (writes and reads alike) as text.
fn confirmed_rows(conn: &mut Conn<'_>, text: &str) -> Vec<Vec<String>> {
    let page = conn
        .open_page(text, 0, 1000, true)
        .unwrap_or_else(|error| panic!("`{text}`: {error}"));
    cells(conn, &page)
}

fn cells(conn: &mut Conn<'_>, page: &engine_driver_api::QueryPage) -> Vec<Vec<String>> {
    let columns = page.columns.len() as u64;
    let mut rows = vec![vec![String::new(); page.columns.len()]; page.row_count as usize];
    if page.row_count > 0 && columns > 0 {
        let batch = conn
            .session
            .render_cell_batch(page.page_id, 0, page.row_count, 0, columns)
            .expect("render");
        for index in 0..batch.cell_count() {
            if let Some(cell) = batch.cell(index) {
                rows[cell.row as usize][cell.column as usize] = cell.text;
            }
        }
    }
    rows
}

/// The columns (name, label) and the cells of a query run with `extra` payload keys.
fn labelled(conn: &mut Conn<'_>, text: &str, offset: u64, limit: u64, extra: Value) -> (Vec<(String, String)>, Vec<Vec<String>>, bool) {
    let page = conn
        .open_page_with(text, offset, limit, extra)
        .unwrap_or_else(|error| panic!("`{text}`: {error}"));
    let columns = page.columns.iter().map(|c| (c.name.clone(), c.data_type.clone())).collect();
    let rows = cells(conn, &page);
    (columns, rows, page.flags.truncated)
}

/// The first row as `column -> text`.
fn first_row(conn: &mut Conn<'_>, text: &str) -> std::collections::BTreeMap<String, String> {
    let (columns, rows, _) = labelled(conn, text, 0, 10, json!({}));
    columns
        .into_iter()
        .map(|(name, _)| name)
        .zip(rows.into_iter().next().unwrap_or_else(|| panic!("`{text}` returned no row")))
        .collect()
}

fn cluster(conn: &mut Conn<'_>) -> String {
    ok(conn.scalar("GET /_cluster/health?filter_path=cluster_name"))
}

fn mutate(conn: &mut Conn<'_>, index: &str, kind: &str, payload: Value) -> Result<MutationResult, LoaderError> {
    let database = cluster(conn);
    let operation = conn.session.begin_operation().expect("operation");
    conn.session.mutate(&MutationRequest {
        operation_id: operation.id(),
        kind: kind.into(),
        database: Some(database),
        object: Some(index.into()),
        identity: json!({}),
        payload,
    })
}

fn nav(conn: &mut Conn<'_>, payload: Value, limit: u64) -> NavigatorPage {
    let database = cluster(conn);
    let mut payload = payload;
    payload["database"] = json!(database);
    conn.nav(&json!({"parent": null, "database": database, "payload": payload, "cursor": null, "limit": limit}))
        .unwrap_or_else(|error| panic!("navigator: {error}"))
}

fn count(conn: &mut Conn<'_>, index: &str) -> i64 {
    ok(conn.scalar(&format!("GET {index}/_count"))).parse().expect("a count")
}

/// `uri` without its `ca_cert` option.
fn without_ca(uri: &str) -> String {
    let at = uri.find("ca_cert=").expect("the URI names a CA");
    let end = uri[at..].find('&').map_or(uri.len(), |end| at + end);
    let mut text = uri[..at].to_owned();
    text.push_str(uri[end..].trim_start_matches('&'));
    text.trim_end_matches(['&', '?']).to_owned()
}

fn with_password(uri: &str, password: &str) -> String {
    let (scheme, rest) = uri.split_once("://").unwrap();
    let (credentials, rest) = rest.split_once('@').unwrap();
    let user = credentials.split(':').next().unwrap();
    format!("{scheme}://{user}:{password}@{rest}")
}

fn password_of(uri: &str) -> String {
    let rest = uri.split_once("://").unwrap().1;
    let credentials = rest.split_once('@').unwrap().0;
    credentials.split_once(':').unwrap().1.to_owned()
}

#[test]
#[ignore = "needs a live cluster (see the top of this file)"]
fn a_connection_never_shows_its_secrets_and_tls_is_checked() {
    each(|label, ctx| {
        // A cluster with no security (plain HTTP, no credentials) has nothing to check here.
        if !ctx.uri.contains('@') {
            return;
        }
        let secret = password_of(&ctx.uri);
        // Wrong password: refused, naming the user and never a password.
        let wrong = with_password(&ctx.uri, "definitely-wrong-pw");
        let Err(Failure::Fail(message)) = ctx.connect_to(&wrong).map(|_| ()) else { panic!("{label}: wrong password connected") };
        assert!(message.contains("authentication failed"), "{label}: {message}");
        assert!(!message.contains("definitely-wrong-pw") && !message.contains(&secret), "{label}: {message}");
        // Without the CA the certificate is not trusted, and the error says so, not what was sent.
        let untrusted = without_ca(&ctx.uri);
        let Err(Failure::Fail(message)) = ctx.connect_to(&untrusted).map(|_| ()) else { panic!("{label}: connected without the CA") };
        assert!(message.contains("connect"), "{label}: {message}");
        assert!(!message.contains(&secret), "{label}: {message}");
        // Verification can be switched off on purpose.
        let unverified = format!("{}&tls_verify=false", without_ca(&ctx.uri));
        let mut conn = ok(ctx.connect_to(&unverified));
        assert_eq!(ok(conn.scalar("SELECT 1")), "1");
        // The CA of another cluster is not trusted.
        let (other_label, other_uri) = if label == "elasticsearch" { ("opensearch", "TABLEX_OPENSEARCH_URL") } else { ("elasticsearch", "TABLEX_ELASTICSEARCH_URL") };
        if let Ok(other) = std::env::var(other_uri) {
            let ca = other.split("ca_cert=").nth(1).unwrap().split('&').next().unwrap().to_owned();
            let swapped = format!("{}&ca_cert={ca}", without_ca(&ctx.uri));
            let result = ctx.connect_to(&swapped).map(|_| ());
            assert!(result.is_err(), "{label} trusted the CA of {other_label}");
        }
        // A password with TLS off is refused before anything is sent.
        let (scheme, rest) = ctx.uri.split_once("://").unwrap();
        let plain = format!("{scheme}://{}", rest.split('?').next().unwrap());
        let Err(Failure::Fail(message)) = ctx.connect_to(&plain).map(|_| ()) else { panic!("{label}: a password went over plain HTTP") };
        assert!(message.contains("only over TLS") && !message.contains(&secret), "{label}: {message}");
    });
}

#[test]
#[ignore = "needs a live cluster (see the top of this file)"]
fn an_api_key_authenticates_on_elasticsearch() {
    each(|label, ctx| {
        if label != "elasticsearch" {
            return;
        }
        let mut conn = ok(ctx.connect());
        let name = format!("tablex-live-{}", unique());
        let made = first_confirmed(&mut conn, &format!("POST _security/api_key {{\"name\":\"{name}\"}}"));
        let (id, encoded) = (made["id"].clone(), made["encoded"].clone());
        let host = ctx.uri.split('@').nth(1).unwrap().split('?').next().unwrap().to_owned();
        let ca = ctx.uri.split("ca_cert=").nth(1).unwrap().split('&').next().unwrap().to_owned();
        let keyed = format!("elasticsearch://{host}?secure=true&ca_cert={ca}&api_key={encoded}");
        let mut keyed_conn = ok(ctx.connect_to(&keyed));
        assert_eq!(ok(keyed_conn.scalar("SELECT 1")), "1");
        // The same key as `id:key` is encoded by the driver.
        let wrong = format!("elasticsearch://{host}?secure=true&ca_cert={ca}&api_key=bm90OmFrZXk");
        let Err(Failure::Fail(message)) = ctx.connect_to(&wrong).map(|_| ()) else { panic!("a made-up key connected") };
        assert!(message.contains("refused the credentials") && !message.contains("bm90OmFrZXk"), "{message}");
        ok(conn.exec(&format!("DELETE _security/api_key {{\"ids\":[\"{id}\"]}}")));
        let Err(Failure::Fail(message)) = ctx.connect_to(&keyed).map(|_| ()) else { panic!("an invalidated key connected") };
        assert!(!message.contains(&encoded.to_string().trim_matches('"').to_owned()), "{message}");
    });
}

/// The first row of a confirmed request, `column -> text`.
fn first_confirmed(conn: &mut Conn<'_>, text: &str) -> std::collections::BTreeMap<String, String> {
    let page = conn.open_page(text, 0, 10, true).unwrap_or_else(|e| panic!("`{text}`: {e}"));
    let names: Vec<_> = page.columns.iter().map(|c| c.name.clone()).collect();
    let row = cells(conn, &page).into_iter().next().expect("a row");
    names.into_iter().zip(row).collect()
}

#[test]
#[ignore = "needs a live cluster (see the top of this file)"]
fn sql_columns_carry_their_types_and_values() {
    each(|label, ctx| {
        let mut conn = ok(ctx.connect());
        let index = Index::new(ctx, &mut conn, json!({"properties": {
            "name": {"type": "keyword"}, "qty": {"type": "integer"}, "big": {"type": "long"},
            "ratio": {"type": "double"}, "ok": {"type": "boolean"}, "at": {"type": "date"},
            "ip": {"type": "ip"}, "loc": {"type": "geo_point"}, "note": {"type": "text"}
        }}));
        index.fill(&mut conn, &[
            ("a", json!({"name": "alpha", "qty": 1, "big": 9_000_000_000_i64, "ratio": 1.5, "ok": true,
                         "at": "2020-01-02T03:04:05.123Z", "ip": "10.0.0.1", "loc": {"lat": 1, "lon": 2}, "note": "hello world"})),
            ("b", json!({"name": "beta", "qty": 2})),
        ]);
        let (columns, rows, _) = labelled(
            &mut conn,
            &format!("SELECT name, qty, big, ratio, ok, at, ip, loc, note FROM {} ORDER BY qty", index.name),
            0, 10, json!({}),
        );
        let labels: Vec<_> = columns.iter().map(|(_, label)| label.as_str()).collect();
        let timestamp = if label == "elasticsearch" { "datetime (utc)" } else { "timestamp (utc)" };
        assert_eq!(labels, ["keyword", "integer", "long", "double", "boolean", timestamp, "ip", "geo_point (read-only)", "text"], "{label}");
        assert_eq!(&rows[0][..5], ["alpha", "1", "9000000000", "1.5", "true"], "{label}");
        assert!(rows[0][5].contains("2020-01-02") && rows[0][5].contains("03:04:05.123"), "{label}: {}", rows[0][5]);
        assert_eq!(rows[0][6], "10.0.0.1");
        assert_eq!(rows[0][8], "hello world");
        // A missing value is NULL, not an empty text.
        assert!(rows[1][2..].iter().all(|cell| cell.is_empty() || cell.eq_ignore_ascii_case("null")), "{label}: {:?}", rows[1]);
        // The error of a bad statement is the server's own and is not retried.
        let (code, retryable, message) = rejected(conn.open_page("SELECT * FROM txlive_nope_zz", 0, 10, false));
        assert_eq!((code.as_str(), retryable), ("query.failed", false));
        assert!(message.contains("txlive_nope_zz"), "{label}: {message}");
        // Two statements are not a script here.
        let (code, ..) = rejected(conn.open_page("SELECT 1; SELECT 2", 0, 10, false));
        assert_eq!(code, "query.unsupported", "{label}");
    });
}

#[test]
#[ignore = "needs a live cluster (see the top of this file)"]
fn sql_pages_skip_the_rows_before_the_offset() {
    each(|label, ctx| {
        let mut conn = ok(ctx.connect());
        let index = Index::new(ctx, &mut conn, json!({"properties": {"n": {"type": "integer"}}}));
        let docs: Vec<(String, Value)> = (1..=25).map(|n| (n.to_string(), json!({"n": n}))).collect();
        let docs: Vec<(&str, Value)> = docs.iter().map(|(id, doc)| (id.as_str(), doc.clone())).collect();
        index.fill(&mut conn, &docs);
        let sql = format!("SELECT n FROM {} ORDER BY n", index.name);
        for (offset, limit, first, rows, truncated) in [
            (0, 10, "1", 10, true),
            (10, 10, "11", 10, true),
            (20, 10, "21", 5, false),
            (25, 10, "", 0, false),
            (0, 25, "1", 25, false),
            (0, 24, "1", 24, true),
        ] {
            let (_, got, cut) = labelled(&mut conn, &sql, offset, limit, json!({}));
            assert_eq!((got.len(), cut), (rows, truncated), "{label}: offset {offset} limit {limit}");
            assert_eq!(got.first().map_or("", |row| row[0].as_str()), first, "{label}: offset {offset}");
        }
        if label == "elasticsearch" {
            // SHOW and DESCRIBE are reads too.
            let (_, described, _) = labelled(&mut conn, &format!("DESCRIBE {}", index.name), 0, 10, json!({}));
            assert_eq!(described.len(), 1);
        }
        // `run_to_end` keeps `limit` rows, never reports more, and refuses an offset.
        let (_, rows, truncated) = labelled(&mut conn, &sql, 0, 7, json!({"run_to_end": true}));
        assert_eq!((rows.len(), truncated), (7, false), "{label}");
        let (code, ..) = rejected(conn.open_page_with(&sql, 3, 7, json!({"run_to_end": true})));
        assert_eq!(code, "query.bad_request");
    });
}

#[test]
#[ignore = "needs a live cluster (see the top of this file)"]
fn console_requests_page_flatten_and_classify() {
    each(|label, ctx| {
        let mut conn = ok(ctx.connect());
        let index = Index::new(ctx, &mut conn, json!({"properties": {
            "n": {"type": "integer"}, "addr": {"properties": {"city": {"type": "keyword"}}}, "tags": {"type": "keyword"}
        }}));
        let docs: Vec<(String, Value)> = (1..=25)
            .map(|n| (format!("d{n:02}"), json!({"n": n, "addr": {"city": format!("c{n}")}, "tags": ["a", "b"]})))
            .collect();
        let docs: Vec<(&str, Value)> = docs.iter().map(|(id, doc)| (id.as_str(), doc.clone())).collect();
        index.fill(&mut conn, &docs);
        let search = format!("GET {}/_search {{\"sort\":[{{\"n\":\"asc\"}}]}}", index.name);
        let (columns, rows, truncated) = labelled(&mut conn, &search, 0, 10, json!({}));
        let names: Vec<_> = columns.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["_id", "_index", "n", "addr.city", "tags"], "{label}");
        assert_eq!(columns[2].1, "long");
        assert_eq!(columns[4].1, "json (read-only)");
        assert_eq!((rows.len(), truncated, rows[0][0].as_str(), rows[0][3].as_str()), (10, true, "d01", "c1"), "{label}");
        assert_eq!(rows[0][4], r#"["a","b"]"#);
        let (_, rows, truncated) = labelled(&mut conn, &search, 20, 10, json!({}));
        assert_eq!((rows.len(), truncated, rows[0][0].as_str()), (5, false, "d21"), "{label}");
        // A search with a window of its own is the user's: read as written, never re-paged.
        let (_, rows, truncated) = labelled(&mut conn, &format!("GET {}/_search {{\"size\":3}}", index.name), 0, 10, json!({}));
        assert_eq!((rows.len(), truncated), (3, false), "{label}");
        // Aggregations only: one cell.
        let (columns, rows, _) = labelled(
            &mut conn,
            &format!("POST {}/_search {{\"size\":0,\"aggs\":{{\"m\":{{\"max\":{{\"field\":\"n\"}}}}}}}}", index.name),
            0, 10, json!({}),
        );
        assert_eq!(columns[0].0, "aggregations");
        assert!(rows[0][0].contains("25"), "{label}: {}", rows[0][0]);
        // Hits and aggregations: the aggregations are one read-only cell on the first row.
        let (columns, rows, _) = labelled(
            &mut conn,
            &format!("POST {}/_search {{\"size\":2,\"sort\":[{{\"n\":\"asc\"}}],\"aggs\":{{\"m\":{{\"max\":{{\"field\":\"n\"}}}}}}}}", index.name),
            0, 10, json!({}),
        );
        let names: Vec<_> = columns.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["_id", "_index", "n", "addr.city", "tags", "aggregations"], "{label}");
        assert_eq!(columns[5].1, "json (read-only)");
        assert_eq!(rows.len(), 2, "{label}");
        assert!(rows[0][5].contains("25") && rows[1][5] == "NULL", "{label}: {:?}", rows);
        // A `+` in the query string is a space for the server.
        let (_, rows, _) = labelled(&mut conn, &format!("GET {}/_search?q=n:1+OR+n:2", index.name), 0, 10, json!({}));
        assert_eq!(rows.len(), 2, "{label}");
        // A search that opens a scroll is not a read.
        let (code, ..) = rejected(conn.open_page(&format!("GET {}/_search?scroll=1m", index.name), 0, 10, false));
        assert_eq!(code, "query.confirmation_required", "{label}");
        // Counts, cat tables and a HEAD all come back as pages.
        assert_eq!(ok(conn.scalar(&format!("GET {}/_count", index.name))), "25");
        let (columns, rows, _) = labelled(&mut conn, "GET _cat/indices?format=json", 0, 100, json!({}));
        let at = columns.iter().position(|(name, _)| name == "index").expect("an index column");
        assert!(rows.iter().any(|row| row[at] == index.name), "{label}");
        let (columns, ..) = labelled(&mut conn, &format!("HEAD {}", index.name), 0, 10, json!({}));
        assert!(columns.is_empty(), "{label}");
        // What cannot be one request is a bad request, not a guess.
        let (code, ..) = rejected(conn.open_page(&format!("GET {}/_search {{oops", index.name), 0, 10, false));
        assert_eq!(code, "query.bad_request");
        // A server error is the server's own words.
        let (code, _, message) = rejected(conn.open_page("GET txlive_nope_zz/_search", 0, 10, false));
        assert_eq!(code, "query.failed");
        assert!(message.contains("txlive_nope_zz"), "{label}: {message}");
        // `GET _search` with `from + size` past the window says why.
        let (_, _, message) = rejected(conn.open_page(&search, 10_000, 10, false));
        assert!(message.contains("10000") || message.contains("window"), "{label}: {message}");
    });
}

#[test]
#[ignore = "needs a live cluster (see the top of this file)"]
fn a_reply_cut_at_the_size_limit_of_opensearch_is_reported() {
    each(|label, ctx| {
        let mut conn = ok(ctx.connect());
        let index = Index::new(ctx, &mut conn, json!({"properties": {"n": {"type": "integer"}}}));
        let docs: Vec<(String, Value)> = (1..=300).map(|n| (n.to_string(), json!({"n": n}))).collect();
        let docs: Vec<(&str, Value)> = docs.iter().map(|(id, doc)| (id.as_str(), doc.clone())).collect();
        index.fill(&mut conn, &docs);
        let grouped = format!("SELECT n, COUNT(*) FROM {} GROUP BY n", index.name);
        let (_, rows, truncated) = labelled(&mut conn, &grouped, 0, 1000, json!({}));
        if label == "opensearch" {
            // The plugin answers 200 of the 300 groups, with no cursor: the page says it is cut.
            assert_eq!((rows.len(), truncated), (200, true), "{label}");
            // Past the cut there is nothing the server can give.
            let (_, rows, truncated) = labelled(&mut conn, &grouped, 1000, 1000, json!({}));
            assert_eq!((rows.len(), truncated), (0, false), "{label}");
            // A result under the limit is whole.
            let (_, rows, truncated) = labelled(&mut conn, &format!("SELECT n, COUNT(*) FROM {} WHERE n <= 5 GROUP BY n", index.name), 0, 1000, json!({}));
            assert_eq!((rows.len(), truncated), (5, false), "{label}");
        } else {
            // Elasticsearch pages the same statement with a cursor: all of it, never a cut.
            assert_eq!((rows.len(), truncated), (300, false), "{label}");
        }
    });
}

#[test]
#[ignore = "needs a live cluster (see the top of this file)"]
fn a_read_only_connection_writes_nothing() {
    each(|label, ctx| {
        let mut conn = ok(ctx.connect());
        let index = Index::new(ctx, &mut conn, json!({"properties": {"n": {"type": "integer"}}}));
        index.fill(&mut conn, &[("1", json!({"n": 1}))]);
        let name = &index.name;
        let read_only = json!({"read_only": true, "confirmed": true});
        // Reads run.
        for read in [
            format!("GET {name}/_search"),
            format!("POST {name}/_search {{}}"),
            format!("GET {name}/_count"),
            format!("GET {name}/_mapping"),
            "GET _cat/indices?format=json".to_owned(),
            "GET _cluster/health".to_owned(),
            format!("SELECT n FROM {name}"),
            "SHOW TABLES".to_owned(),
        ] {
            if label == "opensearch" && read == "SHOW TABLES" {
                continue;
            }
            let page = conn.open_page_with(&read, 0, 10, read_only.clone());
            assert!(page.is_ok(), "{label}: `{read}` is a read: {:?}", page.err());
        }
        // Everything else is refused, even confirmed, and nothing is written.
        for write in [
            format!("POST {name}/_doc {{\"n\":2}}"),
            format!("PUT {name}/_doc/9 {{\"n\":9}}"),
            format!("POST {name}/_update/1 {{\"doc\":{{\"n\":5}}}}"),
            format!("DELETE {name}/_doc/1"),
            format!("POST {name}/_delete_by_query {{\"query\":{{\"match_all\":{{}}}}}}"),
            format!("POST {name}/_update_by_query"),
            format!("POST _bulk\n{{\"index\":{{\"_index\":\"{name}\"}}}}\n{{\"n\":3}}"),
            format!("POST {name}/_bulk\n{{\"index\":{{}}}}\n{{\"n\":3}}"),
            format!("PUT {name}2"),
            format!("PUT {name}/_settings {{\"index\":{{\"number_of_replicas\":0}}}}"),
            format!("POST {name}/_close"),
            format!("DELETE {name}"),
            format!("DELETE {name}*"),
            "POST _aliases {\"actions\":[]}".to_owned(),
            "POST %5Fsearch/scroll {}".to_owned(),
            format!("POST {name}/%5Fdelete_by_query"),
            "POST _sql?format=json {\"query\":\"SELECT 1\"}".to_owned(),
            format!("DELETE FROM {name}"),
            format!("DELETE FROM {name} WHERE n = 1"),
        ] {
            let (code, _, message) = rejected(conn.open_page_with(&write, 0, 10, read_only.clone()));
            assert_eq!(code, "query.read_only_violation", "{label}: `{write}`: {message}");
        }
        assert_eq!(count(&mut conn, name), 1, "{label}: a read-only run wrote");
        assert_eq!(ok(conn.scalar(&format!("SELECT n FROM {name}"))), "1");
        // Not read-only, not confirmed: the write waits for the user's word and then runs.
        let (code, _, message) = rejected(conn.open_page(&format!("POST {name}/_doc?refresh=true {{\"n\":2}}"), 0, 10, false));
        assert_eq!(code, "query.confirmation_required", "{label}");
        assert!(!message.is_empty());
        let (code, ..) = rejected(conn.open_page(&format!("DELETE {name}/_doc/1"), 0, 10, false));
        assert_eq!(code, "query.confirmation_required", "{label}");
        assert_eq!(count(&mut conn, name), 1);
        confirmed_rows(&mut conn, &format!("POST {name}/_doc?refresh=true {{\"n\":2}}"));
        assert_eq!(count(&mut conn, name), 2, "{label}");
        // A write is never paged: `offset > 0` is refused and does not run it again.
        let (code, ..) = rejected(conn.open_page_with(&format!("POST {name}/_doc?refresh=true {{\"n\":3}}"), 5, 10, json!({"confirmed": true})));
        assert_eq!(code, "query.not_pageable", "{label}");
        assert_eq!(count(&mut conn, name), 2, "{label}");
    });
}

#[test]
#[ignore = "needs a live cluster (see the top of this file)"]
fn a_cancel_stops_the_search_on_the_server() {
    each(|label, ctx| {
        let mut conn = ok(ctx.connect());
        let slow = engine_driver_conformance::SqlFixture::slow_query(&ElasticsearchFixture, 30);
        // Cancelled once the search runs.
        let running = ok(conn.spawn_query(&slow));
        std::thread::sleep(Duration::from_millis(1000));
        let started = Instant::now();
        conn.cancel(running.operation.id()).expect("cancel");
        let (code, retryable, _) = rejected(conn.join(running, Duration::from_secs(10)));
        assert_eq!((code.as_str(), retryable), ("query.cancelled", false), "{label}");
        assert!(started.elapsed() < Duration::from_secs(8), "{label}: {:?}", started.elapsed());
        // The task is gone from the server: nothing of ours is still searching.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let tasks = format!("{:?}", ok(conn.rows("GET _tasks?actions=indices:data/read/search*&filter_path=nodes.*.tasks.*.headers")));
            if !tasks.contains("tablex-") || Instant::now() > deadline {
                assert!(!tasks.contains("tablex-"), "{label}: the search keeps running: {tasks}");
                break;
            }
            std::thread::sleep(Duration::from_millis(300));
        }
        // A cancel that arrives before the server has started the search finds it a moment later.
        let running = ok(conn.spawn_query(&slow));
        conn.cancel(running.operation.id()).expect("cancel");
        let (code, ..) = rejected(conn.join(running, Duration::from_secs(12)));
        assert_eq!(code, "query.cancelled", "{label}");
        // The connection survives both.
        assert_eq!(ok(conn.scalar("SELECT 1")), "1", "{label}");
    });
}

#[test]
#[ignore = "needs a live cluster (see the top of this file)"]
fn the_navigator_lists_tables_views_and_flattened_columns() {
    each(|label, ctx| {
        let mut conn = ok(ctx.connect());
        let index = Index::new(ctx, &mut conn, json!({"properties": {
            "name": {"type": "text", "fields": {"keyword": {"type": "keyword"}}},
            "addr": {"properties": {"city": {"type": "keyword"}, "geo": {"properties": {"lat": {"type": "double"}}}}},
            "items": {"type": "nested", "properties": {"sku": {"type": "keyword"}}},
            "loc": {"type": "geo_point"}, "qty": {"type": "integer"}
        }}));
        let alias = format!("{}_alias", index.name);
        ok(conn.exec(&format!("POST _aliases {{\"actions\":[{{\"add\":{{\"index\":\"{}\",\"alias\":\"{alias}\"}}}}]}}", index.name)));
        let hidden = format!(".txlive_{}", unique());
        ok(conn.exec(&format!("PUT {hidden}")));
        // The root is the cluster.
        let root = conn
            .nav(&json!({"parent": null, "database": null, "payload": null, "cursor": null, "limit": 0}))
            .expect("root");
        assert_eq!(root.nodes.len(), 1);
        assert_eq!(root.nodes[0].kind, "database");
        assert_eq!(root.nodes[0].label, cluster(&mut conn));
        // Tables and aliases; the dot index is hidden unless asked for.
        let page = nav(&mut conn, json!({"filter": "txlive_"}), 0);
        let listed = |page: &NavigatorPage, name: &str| page.nodes.iter().find(|n| n.label == name).map(|n| (n.kind.clone(), n.subtitle.clone()));
        assert_eq!(listed(&page, &index.name), Some(("table".into(), None)), "{label}");
        assert_eq!(listed(&page, &alias), Some(("view".into(), Some("alias".into()))), "{label}");
        assert_eq!(listed(&page, &hidden), None, "{label}");
        let page = nav(&mut conn, json!({"filter": "txlive_", "system": true}), 0);
        assert!(listed(&page, &hidden).is_some(), "{label}");
        let page = nav(&mut conn, json!({"filter": hidden}), 0);
        assert!(listed(&page, &hidden).is_some(), "{label}: a filter that starts with `.` shows system indices");
        ok(conn.exec(&format!("DELETE {hidden}")));
        // The filter is a case-insensitive literal substring: `_` is not a wildcard.
        let upper = index.name.to_uppercase();
        assert!(listed(&nav(&mut conn, json!({"filter": upper}), 0), &index.name).is_some(), "{label}");
        assert!(nav(&mut conn, json!({"filter": "txlive%"}), 0).nodes.is_empty(), "{label}");
        // Paging by cursor sees every object once.
        let mut seen = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let database = cluster(&mut conn);
            let page = conn
                .nav(&json!({"parent": null, "database": database, "payload": {"database": database, "filter": "txlive_"}, "cursor": cursor, "limit": 1}))
                .expect("page");
            seen.extend(page.nodes.iter().map(|n| n.label.clone()));
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        assert!(seen.contains(&index.name) && seen.contains(&alias), "{label}: {seen:?}");
        assert_eq!(seen.len(), seen.iter().collect::<std::collections::BTreeSet<_>>().len(), "{label}");
        // The columns of the table node, from its echoed payload.
        let table = nav(&mut conn, json!({"filter": index.name}), 0).nodes.into_iter().find(|n| n.label == index.name).unwrap();
        assert!(table.actions.iter().any(|a| a == "describe"));
        let columns = nav_columns(&mut conn, &table.payload);
        let names: Vec<_> = columns.iter().map(|(name, _, _)| name.as_str()).collect();
        assert_eq!(names, ["addr.city", "addr.geo.lat", "items", "loc", "name", "name.keyword", "qty"], "{label}");
        let types: Vec<_> = columns.iter().map(|(_, ty, _)| ty.as_str()).collect();
        assert_eq!(types, ["keyword", "double", "nested", "geo_point", "text", "keyword", "integer"], "{label}");
        assert_eq!(columns.iter().filter(|(.., generated)| *generated).count(), 1, "{label}: only the multi-field is generated");
        let database = cluster(&mut conn);
        assert_eq!(nav_columns(&mut conn, &json!({"database": database, "object": alias})).len(), 7, "{label}");
    });
}

fn nav_columns(conn: &mut Conn<'_>, payload: &Value) -> Vec<(String, String, bool)> {
    let database = cluster(conn);
    let page = conn
        .nav(&json!({"parent": null, "database": database, "payload": payload, "cursor": null, "limit": 0}))
        .expect("columns");
    page.nodes
        .iter()
        .map(|node| {
            assert_eq!(node.kind, "column");
            (
                node.label.clone(),
                node.payload["data_type"].as_str().unwrap().to_owned(),
                node.payload["is_generated"] == json!(true),
            )
        })
        .collect()
}

#[test]
#[ignore = "needs a live cluster (see the top of this file)"]
fn describe_object_gives_columns_the_id_key_and_the_creating_request() {
    each(|label, ctx| {
        let mut conn = ok(ctx.connect());
        let index = Index::new(ctx, &mut conn, json!({"properties": {"qty": {"type": "integer"}, "addr": {"properties": {"city": {"type": "keyword"}}}}}));
        let database = cluster(&mut conn);
        let described = ok(conn.describe(&json!({"database": database, "object": index.name})).map_err(|e| Failure::Fail(e.to_string())));
        let columns: Vec<_> = described["columns"].as_array().unwrap().iter().map(|c| (c["name"].as_str().unwrap(), c["data_type"].as_str().unwrap())).collect();
        assert_eq!(columns, [("addr.city", "keyword"), ("qty", "integer")], "{label}");
        assert_eq!(described["keys"][0]["name"], "_id");
        assert_eq!(described["keys"][0]["kind"], "primary_key");
        assert_eq!(described["keys"][0]["columns"], json!(["_id"]));
        let ddl = described["ddl"].as_str().expect("a ddl");
        assert!(ddl.starts_with(&format!("PUT /{}\n", index.name)) && ddl.contains("\"number_of_shards\""), "{label}: {ddl}");
        // The `PUT` is a console request: it runs, and makes an index like this one.
        let copy = format!("{}_copy", index.name);
        confirmed_rows(&mut conn, &ddl.replacen(&index.name, &copy, 1));
        let copied = ok(conn.describe(&json!({"database": database, "object": copy})).map_err(|e| Failure::Fail(e.to_string())));
        assert_eq!(copied["columns"], described["columns"], "{label}");
        ok(conn.exec(&format!("DELETE {copy}")));
        // An alias describes its target, without a `PUT`.
        let alias = format!("{}_alias", index.name);
        ok(conn.exec(&format!("POST _aliases {{\"actions\":[{{\"add\":{{\"index\":\"{}\",\"alias\":\"{alias}\"}}}}]}}", index.name)));
        let described = ok(conn.describe(&json!({"database": database, "object": alias})).map_err(|e| Failure::Fail(e.to_string())));
        assert_eq!(described["columns"].as_array().unwrap().len(), 2, "{label}");
        assert!(described.get("ddl").is_none() || described["ddl"].is_null(), "{label}");
        // Not found, a name that is an expression, and objects the server does not have.
        let (code, ..) = rejected(conn.describe(&json!({"database": database, "object": "txlive_nope_zz"})));
        assert_eq!(code, "describe.not_found", "{label}");
        let (code, ..) = rejected(conn.describe(&json!({"database": database, "object": "txlive_*"})));
        assert_eq!(code, "describe.bad_request", "{label}");
        let (code, ..) = rejected(conn.describe(&json!({"database": database, "kind": "function", "name": "f"})));
        assert_eq!(code, "describe.bad_request", "{label}");
    });
}

fn source_of(conn: &mut Conn<'_>, index: &str, id: &str) -> std::collections::BTreeMap<String, String> {
    first_row(conn, &format!("GET {index}/_search {{\"query\":{{\"ids\":{{\"values\":[\"{id}\"]}}}}}}"))
}

#[test]
#[ignore = "needs a live cluster (see the top of this file)"]
fn documents_are_inserted_updated_and_deleted_by_id() {
    each(|label, ctx| {
        let mut conn = ok(ctx.connect());
        let index = Index::new(ctx, &mut conn, json!({"properties": {
            "name": {"type": "keyword"}, "qty": {"type": "integer"}, "price": {"type": "double"},
            "ok": {"type": "boolean"}, "at": {"type": "date"}, "blob": {"type": "binary"},
            "addr": {"properties": {"city": {"type": "keyword"}, "zip": {"type": "long"}}},
            "loc": {"type": "geo_point"}, "note": {"type": "text", "fields": {"raw": {"type": "keyword"}}}
        }}));
        let name = index.name.clone();
        // Insert with an id, typed from the mapping (numbers and booleans may arrive as text).
        let inserted = mutate(&mut conn, &name, "insert", json!({"op": "insert", "values": {
            "_id": "a1", "name": "alpha", "qty": "5", "price": 2.5, "ok": "true",
            "at": "2024-01-31 10:20:30.123", "blob": "0x0102ff", "addr.city": "X", "addr.zip": 5
        }})).expect("insert");
        assert_eq!(inserted.affected_rows, 1, "{label}");
        let row = source_of(&mut conn, &name, "a1");
        assert_eq!((row["name"].as_str(), row["qty"].as_str(), row["ok"].as_str()), ("alpha", "5", "true"), "{label}");
        assert_eq!((row["addr.city"].as_str(), row["addr.zip"].as_str()), ("X", "5"), "{label}");
        assert_eq!(row["blob"], "AQL/", "{label}: hex is stored as base64");
        assert!(row["at"].starts_with("2024-01-31T10:20:30.123"), "{label}: {}", row["at"]);
        // The same id is not replaced.
        let (code, ..) = rejected(mutate(&mut conn, &name, "insert", json!({"op": "insert", "values": {"_id": "a1", "name": "again"}})));
        assert_eq!(code, "mutation.failed", "{label}");
        assert_eq!(source_of(&mut conn, &name, "a1")["name"], "alpha");
        // Update merges: the fields not named stay, a nested path changes one member.
        let updated = mutate(&mut conn, &name, "update", json!({"op": "update", "key": {"_id": "a1"}, "values": {"qty": 6, "addr.city": "Y", "note": "n"}})).expect("update");
        assert_eq!(updated.affected_rows, 1);
        let row = source_of(&mut conn, &name, "a1");
        assert_eq!((row["qty"].as_str(), row["addr.city"].as_str(), row["addr.zip"].as_str(), row["name"].as_str()), ("6", "Y", "5", "alpha"), "{label}");
        // An update that changes nothing still found its document; a missing one is `no_rows_affected`.
        assert!(mutate(&mut conn, &name, "update", json!({"op": "update", "key": {"_id": "a1"}, "values": {"qty": 6}})).is_ok());
        let (code, ..) = rejected(mutate(&mut conn, &name, "update", json!({"op": "update", "key": {"_id": "zz"}, "values": {"qty": 1}})));
        assert_eq!(code, "mutation.no_rows_affected", "{label}");
        let (code, ..) = rejected(mutate(&mut conn, &name, "delete", json!({"op": "delete", "key": {"_id": "zz"}})));
        assert_eq!(code, "mutation.no_rows_affected", "{label}");
        // Refused before anything is sent: the key, the fields, the values.
        for (kind, payload, expected) in [
            ("update", json!({"op": "update", "key": {"tenant": 1}, "values": {"qty": 1}}), "mutation.bad_request"),
            ("update", json!({"op": "update", "key": {"_id": null}, "values": {"qty": 1}}), "mutation.bad_request"),
            ("update", json!({"op": "update", "key": {"_id": "a1"}, "values": {"nope": 1}}), "mutation.bad_request"),
            ("update", json!({"op": "update", "key": {"_id": "a1"}, "values": {"loc": "1,2"}}), "mutation.value_not_editable"),
            ("update", json!({"op": "update", "key": {"_id": "a1"}, "values": {"addr": "x"}}), "mutation.bad_request"),
            ("update", json!({"op": "update", "key": {"_id": "a1"}, "values": {"note.raw": "x"}}), "mutation.value_not_editable"),
            ("update", json!({"op": "update", "key": {"_id": "a1"}, "values": {"qty": "many"}}), "mutation.invalid_value"),
            ("update", json!({"op": "update", "key": {"_id": "a1"}, "values": {"at": "soon"}}), "mutation.invalid_value"),
            ("update", json!({"op": "update", "key": {"_id": "a1"}, "values": {"blob": "0xabc"}}), "mutation.invalid_value"),
            ("update", json!({"op": "update", "key": {"_id": "a1"}, "values": {"ok": "maybe"}}), "mutation.invalid_value"),
            ("delete", json!({"op": "delete", "key": {}}), "mutation.bad_request"),
        ] {
            let (code, ..) = rejected(mutate(&mut conn, &name, kind, payload.clone()));
            assert_eq!(code, expected, "{label}: {payload}");
        }
        assert_eq!(source_of(&mut conn, &name, "a1")["qty"], "6", "{label}: a refused change wrote");
        // A name that is an expression cannot reach more than one index.
        let (code, ..) = rejected(mutate(&mut conn, "txlive_*", "delete", json!({"op": "delete", "key": {"_id": "a1"}})));
        assert_eq!(code, "mutation.bad_request", "{label}");
        // Auto ids are reported when a batch asks.
        let inserted = mutate(&mut conn, &name, "batch", json!({"changes": [{"op": "insert", "values": {"name": "auto"}}], "report_inserted_keys": true})).expect("batch");
        assert_eq!(inserted.inserted_keys.len(), 1, "{label}");
        let id = inserted.inserted_keys[0]["_id"].as_str().expect("an id").to_owned();
        assert_eq!(source_of(&mut conn, &name, &id)["name"], "auto");
        // Delete.
        let deleted = mutate(&mut conn, &name, "delete", json!({"op": "delete", "key": {"_id": id}})).expect("delete");
        assert_eq!(deleted.affected_rows, 1);
        assert_eq!(count(&mut conn, &name), 1, "{label}");
    });
}

#[test]
#[ignore = "needs a live cluster (see the top of this file)"]
fn a_batch_is_validated_first_and_reports_what_was_applied() {
    each(|label, ctx| {
        let mut conn = ok(ctx.connect());
        let index = Index::new(ctx, &mut conn, json!({"properties": {"n": {"type": "integer"}, "name": {"type": "keyword"}}}));
        let name = index.name.clone();
        index.fill(&mut conn, &[("1", json!({"n": 1})), ("2", json!({"n": 2}))]);
        // Applied together, in order: a key may name a document an earlier change creates.
        let applied = mutate(&mut conn, &name, "batch", json!({"changes": [
            {"op": "insert", "values": {"_id": "3", "n": 3}},
            {"op": "update", "key": {"_id": "3"}, "values": {"n": 30}},
            {"op": "update", "key": {"_id": "1"}, "values": {"n": 10}},
            {"op": "delete", "key": {"_id": "2"}},
        ]})).expect("batch");
        assert_eq!(applied.affected_rows, 4, "{label}");
        assert_eq!(source_of(&mut conn, &name, "3")["n"], "30", "{label}");
        assert_eq!(count(&mut conn, &name), 2, "{label}");
        // A change on a missing document stops the batch before anything is written.
        let (code, ..) = rejected(mutate(&mut conn, &name, "batch", json!({"changes": [
            {"op": "insert", "values": {"_id": "4", "n": 4}},
            {"op": "update", "key": {"_id": "missing"}, "values": {"n": 1}},
        ]})));
        assert_eq!(code, "mutation.no_rows_affected", "{label}");
        assert_eq!(count(&mut conn, &name), 2, "{label}: a validated batch wrote");
        // A bad value too.
        let (code, ..) = rejected(mutate(&mut conn, &name, "batch", json!({"changes": [
            {"op": "insert", "values": {"_id": "4", "n": 4}},
            {"op": "insert", "values": {"_id": "5", "n": "x"}},
        ]})));
        assert_eq!(code, "mutation.invalid_value", "{label}");
        assert_eq!(count(&mut conn, &name), 2, "{label}");
        // The server refuses an item (the id exists): the rest IS applied, and the error says which.
        let (code, _, message) = rejected(mutate(&mut conn, &name, "batch", json!({"changes": [
            {"op": "insert", "values": {"_id": "6", "n": 6}},
            {"op": "insert", "values": {"_id": "1", "n": 99}},
            {"op": "insert", "values": {"_id": "7", "n": 7}},
        ]})));
        assert_eq!(code, "mutation.partially_applied", "{label}");
        assert!(message.contains("applied: [0, 2]") && message.contains("failed: [1]"), "{label}: {message}");
        assert_eq!(count(&mut conn, &name), 4, "{label}");
        assert_eq!(source_of(&mut conn, &name, "1")["n"], "10", "{label}: the refused insert changed the document");
        // Every item refused: nothing applied, the plain error.
        let (code, ..) = rejected(mutate(&mut conn, &name, "batch", json!({"changes": [{"op": "insert", "values": {"_id": "1", "n": 1}}, {"op": "insert", "values": {"_id": "6", "n": 1}}]})));
        assert_eq!(code, "mutation.failed", "{label}");
        // An empty batch and a kind that is not one.
        let (code, ..) = rejected(mutate(&mut conn, &name, "batch", json!({"changes": []})));
        assert_eq!(code, "mutation.bad_request", "{label}");
    });
}

#[test]
#[ignore = "needs a live cluster (see the top of this file)"]
fn a_data_stream_is_append_only() {
    each(|label, ctx| {
        if label != "elasticsearch" {
            return;
        }
        let mut conn = ok(ctx.connect());
        let stream = format!("txlive-ds-{}", unique().replace('_', "-"));
        ok(conn.exec(&format!(
            "PUT _index_template/{stream} {{\"index_patterns\":[\"{stream}\"],\"data_stream\":{{}},\"priority\":500,\"template\":{{\"mappings\":{{\"properties\":{{\"@timestamp\":{{\"type\":\"date\"}},\"msg\":{{\"type\":\"keyword\"}}}}}}}}}}"
        )));
        let cleanup = || {
            if let Ok(mut conn) = ctx.connect() {
                let _ = conn.exec(&format!("DELETE _data_stream/{stream}"));
                let _ = conn.exec(&format!("DELETE _index_template/{stream}"));
            }
        };
        struct Cleanup<'a>(&'a dyn Fn());
        impl Drop for Cleanup<'_> {
            fn drop(&mut self) {
                (self.0)();
            }
        }
        let _guard = Cleanup(&cleanup);
        ok(conn.exec(&format!("PUT _data_stream/{stream}")));
        // An insert appends.
        let inserted = mutate(&mut conn, &stream, "insert", json!({"op": "insert", "values": {"@timestamp": "2024-01-31 10:20:30", "msg": "hello"}}));
        match inserted {
            Ok(result) => assert_eq!(result.affected_rows, 1),
            Err(error) => panic!("insert into a data stream: {error}"),
        }
        // Updates and deletes are refused, whatever the id.
        for payload in [json!({"op": "update", "key": {"_id": "x"}, "values": {"msg": "no"}}), json!({"op": "delete", "key": {"_id": "x"}})] {
            let kind = payload["op"].as_str().unwrap().to_owned();
            let (code, _, message) = rejected(mutate(&mut conn, &stream, &kind, payload));
            assert_eq!(code, "mutation.unsupported", "{label}");
            assert!(message.contains("append-only"), "{label}: {message}");
        }
        // The navigator lists it as a table, and its backing indices are not listed.
        let page = nav(&mut conn, json!({"filter": stream}), 0);
        assert_eq!(page.nodes.len(), 1, "{label}: {:?}", page.nodes.iter().map(|n| &n.label).collect::<Vec<_>>());
        assert_eq!((page.nodes[0].kind.as_str(), page.nodes[0].subtitle.as_deref()), ("table", Some("data stream")));
        let columns = nav_columns(&mut conn, &page.nodes[0].payload);
        assert_eq!(columns.iter().map(|(name, ..)| name.as_str()).collect::<Vec<_>>(), ["@timestamp", "msg"], "{label}");
        // SQL reads it like an index.
        assert_eq!(ok(conn.scalar(&format!("SELECT msg FROM \"{stream}\""))), "hello", "{label}");
    });
}

#[test]
#[ignore = "needs a live cluster (see the top of this file)"]
fn a_search_row_knows_its_document() {
    each(|label, ctx| {
        let mut conn = ok(ctx.connect());
        let index = Index::new(ctx, &mut conn, json!({"properties": {"name": {"type": "keyword"}, "loc": {"type": "geo_point"}, "n": {"type": "integer"}}}));
        index.fill(&mut conn, &[("a1", json!({"name": "alpha", "n": 1, "loc": {"lat": 1, "lon": 2}}))]);
        let page = conn.open_page(&format!("GET {}/_search", index.name), 0, 10, false).expect("search");
        let fields = conn.session.inspect_row(page.page_id, 0).expect("inspect");
        assert_eq!(fields.mutation_identity, json!({"_id": "a1", "_index": index.name}), "{label}");
        let editable: Vec<_> = fields.fields.iter().filter(|f| f.editable).map(|f| f.name.as_str()).collect();
        // Scalar fields of the mapping; the geo point's members and the identity are not.
        assert_eq!(editable, ["name", "n"], "{label}");
        // A SQL page has no identity: nothing in it is editable.
        let page = conn.open_page(&format!("SELECT name FROM {}", index.name), 0, 10, false).expect("sql");
        let fields = conn.session.inspect_row(page.page_id, 0).expect("inspect");
        assert!(fields.fields.iter().all(|f| !f.editable), "{label}");
    });
}
