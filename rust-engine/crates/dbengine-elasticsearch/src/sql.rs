//! SQL over the two servers' own endpoints.
//!
//! * Elasticsearch: `POST /_sql?format=json` with `{"query", "fetch_size"}`; the reply has
//!   `columns` (first page only), `rows` and a `cursor` while there is more. `POST /_sql/close`
//!   frees a cursor.
//! * OpenSearch: `POST /_plugins/_sql?format=jdbc` with the same body; the reply has `schema`,
//!   `datarows` and a `cursor`. `POST /_plugins/_sql/close` frees it. A query the plugin's
//!   cursor does not cover (an aggregation, a join) answers in one reply capped by the plugin's
//!   own size limit (`plugins.query.size_limit`, or `opendistro.query.size_limit`, 200 by
//!   default, for the legacy engine), with no cursor and no sign that rows are missing. The limits
//!   are read when the connection opens ([`row_caps`]); a reply without a cursor that holds exactly
//!   that many rows is reported as cut (`capped`: the page is `truncated`), since the server
//!   cannot be asked for the rest: there is no cursor and no `OFFSET`. A statement that really has
//!   that many rows is reported the same way.
//!
//! Neither has `OFFSET`, so a page past the first is read by skipping rows as they arrive (the
//! caller's window), and a cursor is closed as soon as the rows that are needed are in.

use crate::http::{Client, Flavor, HttpError, Plane, Req};
use crate::types::Column;
use serde_json::{json, Value};

/// The most rows one reply may hold: Elasticsearch fails a `fetch_size` above its result window.
const MAX_FETCH: usize = 10_000;
/// The server's own timeouts for a statement and for each page, aligned with the client's.
const SERVER_TIMEOUT: &str = "15m";

fn endpoint(flavor: Flavor) -> &'static str {
    match flavor {
        Flavor::Elasticsearch => "/_sql?format=json",
        Flavor::OpenSearch => "/_plugins/_sql?format=jdbc",
    }
}

fn close_endpoint(flavor: Flavor) -> &'static str {
    match flavor {
        Flavor::Elasticsearch => "/_sql/close",
        Flavor::OpenSearch => "/_plugins/_sql/close",
    }
}

fn first_body(flavor: Flavor, query: &str, fetch: usize) -> Value {
    match flavor {
        Flavor::Elasticsearch => json!({
            "query": query,
            "fetch_size": fetch,
            "time_zone": "UTC",
            // A multi-valued field shows its first value instead of failing the statement.
            "field_multi_value_leniency": true,
            "request_timeout": SERVER_TIMEOUT,
            "page_timeout": SERVER_TIMEOUT,
        }),
        Flavor::OpenSearch => json!({"query": query, "fetch_size": fetch}),
    }
}

/// One reply: the columns (first reply only), the rows and the cursor of the next reply.
struct Reply {
    columns: Option<Vec<Column>>,
    rows: Vec<Vec<Value>>,
    cursor: Option<String>,
}

fn parse_reply(flavor: Flavor, reply: &Value) -> Result<Reply, HttpError> {
    let (columns_key, rows_key) = match flavor {
        Flavor::Elasticsearch => ("columns", "rows"),
        Flavor::OpenSearch => ("schema", "datarows"),
    };
    let columns = match reply.get(columns_key).and_then(Value::as_array) {
        Some(list) => Some(
            list.iter()
                .map(|column| {
                    // OpenSearch names a column by its expression and keeps the `AS` label apart.
                    let name = column
                        .get("alias")
                        .and_then(Value::as_str)
                        .or_else(|| column.get("name").and_then(Value::as_str));
                    let ty = column.get("type").and_then(Value::as_str);
                    match (name, ty) {
                        (Some(name), Some(ty)) => Ok(Column::new(name, ty)),
                        _ => Err(HttpError::Protocol("a column of the reply has no name or type".into())),
                    }
                })
                .collect::<Result<Vec<_>, _>>()?,
        ),
        None => None,
    };
    let rows = match reply.get(rows_key) {
        Some(Value::Array(rows)) => rows
            .iter()
            .map(|row| match row {
                Value::Array(cells) => Ok(cells.clone()),
                _ => Err(HttpError::Protocol("a row of the reply is not a list of cells".into())),
            })
            .collect::<Result<Vec<_>, _>>()?,
        None if columns.is_some() => Vec::new(),
        None => return Err(HttpError::Protocol("the reply is not an SQL result".into())),
        Some(_) => return Err(HttpError::Protocol("the reply's rows are not a list".into())),
    };
    let cursor = reply
        .get("cursor")
        .and_then(Value::as_str)
        .filter(|cursor| !cursor.is_empty())
        .map(str::to_owned);
    Ok(Reply { columns, rows, cursor })
}

fn post(client: &Client, path: &str, body: &Value, opaque: &str) -> Result<Value, HttpError> {
    let bytes = body.to_string();
    client.json(
        Plane::Query,
        "POST",
        path,
        Req {
            body: Some(bytes.as_bytes()),
            opaque: Some(opaque),
            ..Req::default()
        },
    )
}

/// The default of both size limits.
const DEFAULT_ROW_CAP: u64 = 200;

/// The row counts at which OpenSearch's SQL plugin cuts a reply without a cursor: its size limit
/// settings (`plugins.query.size_limit` of the new engine, `opendistro.query.size_limit` of the
/// legacy one; which one a statement meets depends on the statement). Empty for Elasticsearch.
/// A cluster that does not tell (no permission, an older plugin) is taken to have the default.
pub(crate) fn row_caps(client: &Client) -> Vec<u64> {
    if client.info.flavor != Flavor::OpenSearch {
        return Vec::new();
    }
    let settings = client
        .meta(
            "GET",
            "/_cluster/settings?include_defaults=true&filter_path=**.plugins.query.size_limit,**.opendistro.query.size_limit",
            None,
        )
        .unwrap_or(Value::Null);
    let caps = caps_in(&settings);
    if caps.is_empty() {
        vec![DEFAULT_ROW_CAP]
    } else {
        caps
    }
}

/// The size limits a `_cluster/settings?include_defaults` reply holds: per setting the value of
/// the narrowest scope that sets it (`transient`, `persistent`, `defaults`).
fn caps_in(settings: &Value) -> Vec<u64> {
    let mut caps = Vec::new();
    for path in [["plugins", "query", "size_limit"], ["opendistro", "query", "size_limit"]] {
        let value = ["transient", "persistent", "defaults"].iter().find_map(|scope| {
            let mut node = settings.get(*scope)?;
            for key in path {
                node = node.get(key)?;
            }
            match node {
                Value::String(text) => text.trim().parse::<u64>().ok(),
                Value::Number(number) => number.as_u64(),
                _ => None,
            }
        });
        if let Some(cap) = value.filter(|cap| *cap > 0) {
            if !caps.contains(&cap) {
                caps.push(cap);
            }
        }
    }
    caps
}

/// Frees a cursor (a best effort: it expires on its own).
fn close(client: &Client, cursor: &str) {
    let _ = client.meta("POST", close_endpoint(client.info.flavor), Some(&json!({"cursor": cursor})));
}

/// The rows `skip..skip + keep` of those that have arrived.
struct Window {
    skip: usize,
    keep: usize,
    seen: usize,
    kept: Vec<Vec<Value>>,
}

impl Window {
    fn absorb(&mut self, rows: Vec<Vec<Value>>) {
        for row in rows {
            if self.seen >= self.skip && self.kept.len() < self.keep {
                self.kept.push(row);
            }
            self.seen += 1;
        }
    }
}

/// The columns, the rows kept, whether the statement has more, and whether the server cut the
/// reply at one of its size limits (see [`row_caps`]) with rows in the window.
pub(crate) type Rows = (Vec<Column>, Vec<Vec<Value>>, bool, bool);

/// The rows `skip..skip + keep` of `query` (`keep` rows after the first `skip`; fewer when the
/// statement ends first) and whether the statement has more. A row before `skip` is dropped as it
/// arrives, so a deep page holds one page of rows, however far it reaches.
pub(crate) fn rows(
    client: &Client,
    opaque: &str,
    query: &str,
    skip: usize,
    keep: usize,
    cancelled: &dyn Fn() -> bool,
) -> Result<Rows, HttpError> {
    let flavor = client.info.flavor;
    let need = skip.saturating_add(keep);
    let fetch = need.clamp(1, MAX_FETCH);
    let first = parse_reply(flavor, &post(client, endpoint(flavor), &first_body(flavor, query, fetch), opaque)?)?;
    let columns = first
        .columns
        .ok_or_else(|| HttpError::Protocol("the reply names no columns".into()))?;
    let mut window = Window { skip, keep, seen: 0, kept: Vec::new() };
    window.absorb(first.rows);
    let one_reply = first.cursor.is_none();
    let mut cursor = first.cursor;
    let result = loop {
        let Some(next) = cursor.clone() else {
            break Ok(());
        };
        if window.seen >= need {
            break Ok(());
        }
        if cancelled() {
            break Err(HttpError::Cancelled);
        }
        match post(client, endpoint(flavor), &json!({"cursor": next}), opaque)
            .and_then(|reply| parse_reply(flavor, &reply))
        {
            Ok(page) => {
                cursor = page.cursor;
                window.absorb(page.rows);
            }
            Err(error) => break Err(error),
        }
    };
    let more = cursor.is_some() || window.seen > need;
    // A request that broke (or was abandoned) leaves a server that does not answer: a close on the
    // catalog pool would wait for it as well, with the connection held. The cursor expires alone.
    let reachable = !matches!(&result, Err(HttpError::Connect(_) | HttpError::Stream(_) | HttpError::TooLarge));
    if let (Some(cursor), true) = (&cursor, reachable) {
        close(client, cursor);
    }
    result?;
    let capped = one_reply
        && !window.kept.is_empty()
        && client.info.sql_row_caps.contains(&(window.seen as u64));
    Ok((columns, window.kept, more, capped))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::{serve, test_client_at};
    use std::time::Duration;

    fn es(replies: Vec<&str>) -> (Client, std::thread::JoinHandle<Vec<String>>) {
        let (base, server) = serve(replies);
        (test_client_at(&base), server)
    }

    #[test]
    fn a_page_is_read_with_the_fetch_size_of_the_rows_needed() {
        let (client, server) = es(vec![r#"{"columns":[{"name":"n","type":"integer"}],"rows":[[1],[2],[3]]}"#]);
        let (columns, rows, more, _) = rows(&client, "tablex-0-1", "SELECT n FROM t", 0, 3, &|| false).unwrap();
        assert_eq!((columns[0].name.as_str(), columns[0].ty.as_str(), rows.len(), more), ("n", "integer", 3, false));
        let requests = server.join().unwrap();
        assert!(requests[0].starts_with("POST /_sql?format=json"), "{}", requests[0]);
        let body: Value = serde_json::from_str(requests[0].split("\n\n").nth(1).unwrap_or_default().trim()).unwrap_or(Value::Null);
        assert_eq!(body["fetch_size"], 3);
        assert_eq!(body["time_zone"], "UTC");
        assert_eq!(body["field_multi_value_leniency"], true);
        assert_eq!(body["query"], "SELECT n FROM t");
        assert!(requests[0].to_lowercase().contains("x-opaque-id: tablex-0-1"));
    }

    #[test]
    fn cursors_are_followed_until_enough_rows_and_then_closed() {
        let (client, server) = es(vec![
            r#"{"columns":[{"name":"n","type":"long"}],"rows":[[1],[2]],"cursor":"c1"}"#,
            r#"{"rows":[[3],[4]],"cursor":"c2"}"#,
            r#"{"succeeded":true}"#,
        ]);
        let (_, rows, more, _) = rows(&client, "o", "SELECT n FROM t", 0, 4, &|| false).unwrap();
        assert_eq!((rows.len(), more), (4, true));
        let requests = server.join().unwrap();
        assert!(requests[1].ends_with(r#"{"cursor":"c1"}"#), "{}", requests[1]);
        assert!(requests[2].starts_with("POST /_sql/close") && requests[2].ends_with(r#"{"cursor":"c2"}"#), "{}", requests[2]);
    }

    #[test]
    fn the_rows_before_the_offset_are_dropped_as_they_arrive() {
        let (client, server) = es(vec![
            r#"{"columns":[{"name":"n","type":"long"}],"rows":[[1],[2],[3]],"cursor":"c1"}"#,
            r#"{"rows":[[4],[5],[6]],"cursor":"c2"}"#,
            r#"{"succeeded":true}"#,
        ]);
        let (_, kept, more, _) = rows(&client, "o", "SELECT n FROM t", 4, 2, &|| false).unwrap();
        assert_eq!((kept, more), (vec![vec![serde_json::json!(5)], vec![serde_json::json!(6)]], true));
        assert!(server.join().unwrap()[2].starts_with("POST /_sql/close"));
    }

    #[test]
    fn a_cancel_between_pages_stops_and_frees_the_cursor() {
        let (client, server) = es(vec![
            r#"{"columns":[{"name":"n","type":"long"}],"rows":[[1]],"cursor":"c1"}"#,
            r#"{"succeeded":true}"#,
        ]);
        let error = rows(&client, "o", "SELECT n FROM t", 0, 100, &|| true).unwrap_err();
        assert!(matches!(error, HttpError::Cancelled));
        assert!(server.join().unwrap()[1].starts_with("POST /_sql/close"));
    }

    #[test]
    fn opensearch_has_its_own_endpoint_and_reply_shape() {
        let (mut client, server) = es(vec![
            r#"{"schema":[{"name":"qty","type":"integer"}],"datarows":[[1],[2]],"total":2,"size":2,"status":200}"#,
        ]);
        client.info.flavor = Flavor::OpenSearch;
        let (columns, rows, more, _) = rows(&client, "o", "SELECT qty FROM t", 0, 10, &|| false).unwrap();
        assert_eq!((columns[0].ty.as_str(), rows.len(), more), ("integer", 2, false));
        let requests = server.join().unwrap();
        assert!(requests[0].starts_with("POST /_plugins/_sql?format=jdbc"), "{}", requests[0]);
        assert!(!requests[0].contains("time_zone"));
    }

    #[test]
    fn an_opensearch_column_is_named_by_its_alias() {
        let reply = serde_json::json!({"schema":[{"name":"1","alias":"a","type":"integer"},{"name":"qty","type":"integer"}],"datarows":[[1,2]]});
        let parsed = parse_reply(Flavor::OpenSearch, &reply).unwrap();
        let names: Vec<_> = parsed.columns.unwrap().into_iter().map(|c| c.name).collect();
        assert_eq!(names, ["a", "qty"]);
    }

    fn opensearch(replies: Vec<&str>, caps: &[u64]) -> (Client, std::thread::JoinHandle<Vec<String>>) {
        let (mut client, server) = es(replies);
        client.info.flavor = Flavor::OpenSearch;
        client.info.sql_row_caps = caps.to_vec();
        (client, server)
    }

    #[test]
    fn the_size_limits_are_read_from_the_cluster_settings() {
        let both = json!({"defaults": {"plugins": {"query": {"size_limit": "10000"}}, "opendistro": {"query": {"size_limit": "200"}}}});
        assert_eq!(caps_in(&both), [10_000, 200]);
        // The narrowest scope wins, a number is as good as a text, one value is listed once.
        let set = json!({
            "persistent": {"plugins": {"query": {"size_limit": 500}}},
            "transient": {"plugins": {"query": {"size_limit": "300"}}},
            "defaults": {"plugins": {"query": {"size_limit": "10000"}}, "opendistro": {"query": {"size_limit": "300"}}},
        });
        assert_eq!(caps_in(&set), [300]);
        assert!(caps_in(&json!({})).is_empty() && caps_in(&Value::Null).is_empty());
        assert!(caps_in(&json!({"defaults": {"plugins": {"query": {"size_limit": "0"}}}})).is_empty());
    }

    #[test]
    fn opensearch_is_asked_for_its_limits_and_falls_back_to_the_default() {
        let reply = r#"{"defaults":{"plugins":{"query":{"size_limit":"10000"}},"opendistro":{"query":{"size_limit":"200"}}}}"#;
        let (client, server) = opensearch(vec![reply], &[]);
        assert_eq!(row_caps(&client), [10_000, 200]);
        let requests = server.join().unwrap();
        assert!(
            requests[0].starts_with("GET /_cluster/settings?include_defaults=true&filter_path="),
            "{}",
            requests[0]
        );
        // A cluster that refuses the question has the default.
        let (client, server) = opensearch(vec!["403:{}"], &[]);
        assert_eq!(row_caps(&client), [200]);
        server.join().unwrap();
        // Elasticsearch has no such cap, and nothing is asked.
        let (client, server) = es(vec![]);
        assert!(row_caps(&client).is_empty());
        server.join().unwrap();
    }

    #[test]
    fn a_reply_without_a_cursor_that_holds_exactly_the_limit_is_reported_as_cut() {
        let three = r#"{"schema":[{"name":"n","type":"long"}],"datarows":[[1],[2],[3]]}"#;
        let (client, server) = opensearch(vec![three], &[3]);
        let (_, kept, more, capped) = rows(&client, "o", "SELECT n, COUNT(*) FROM t GROUP BY n", 0, 11, &|| false).unwrap();
        assert_eq!((kept.len(), more, capped), (3, false, true));
        server.join().unwrap();
        // Fewer rows than the limit: the statement ended by itself.
        let (client, server) = opensearch(vec![three], &[200]);
        assert!(!rows(&client, "o", "SELECT n FROM t", 0, 11, &|| false).unwrap().3);
        server.join().unwrap();
        // Past the cut there is nothing to show, and nothing to page to.
        let (client, server) = opensearch(vec![three], &[3]);
        let (_, kept, _, capped) = rows(&client, "o", "SELECT n FROM t", 3, 11, &|| false).unwrap();
        assert_eq!((kept.len(), capped), (0, false));
        server.join().unwrap();
        // Elasticsearch never reports it.
        let (client, server) = es(vec![r#"{"columns":[{"name":"n","type":"long"}],"rows":[[1],[2],[3]]}"#]);
        assert!(!rows(&client, "o", "SELECT n FROM t", 0, 11, &|| false).unwrap().3);
        server.join().unwrap();
        // A cursor is the server's own paging: the last page is not a cut.
        let (client, server) = opensearch(
            vec![
                r#"{"schema":[{"name":"n","type":"long"}],"datarows":[[1],[2]],"cursor":"c1"}"#,
                r#"{"datarows":[[3]]}"#,
            ],
            &[3],
        );
        let (_, kept, more, capped) = rows(&client, "o", "SELECT n FROM t", 0, 11, &|| false).unwrap();
        assert_eq!((kept.len(), more, capped), (3, false, false));
        server.join().unwrap();
    }

    #[test]
    fn a_cursor_is_not_closed_when_its_request_broke() {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            let mut heads = Vec::new();
            let started = std::time::Instant::now();
            while started.elapsed() < Duration::from_millis(1500) {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut head, mut length) = (String::new(), 0);
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                    head.push_str(&line);
                }
                reader.read_exact(&mut vec![0; length]).unwrap();
                heads.push(head.lines().next().unwrap_or_default().to_owned());
                // The first reply has a cursor; every later request is cut off without a reply.
                if heads.len() == 1 {
                    let body = r#"{"columns":[{"name":"n","type":"long"}],"rows":[[1]],"cursor":"c1"}"#;
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                }
            }
            heads
        });
        let client = test_client_at(&base);
        let error = rows(&client, "o", "SELECT n FROM t", 0, 100, &|| false).unwrap_err();
        assert!(matches!(error, HttpError::Connect(_) | HttpError::Stream(_)), "{error}");
        let heads = server.join().unwrap();
        // The statement and its follow-up were sent; no `_sql/close` after the failure.
        assert_eq!(heads.len(), 2, "{heads:?}");
        assert!(heads.iter().all(|head| !head.contains("/close")), "{heads:?}");
    }

    #[test]
    fn a_reply_that_is_no_result_is_a_protocol_error() {
        let (client, server) = es(vec![r#"{"hello":"world"}"#]);
        assert!(matches!(rows(&client, "o", "SELECT 1", 0, 1, &|| false), Err(HttpError::Protocol(_))));
        server.join().unwrap();
    }

    #[test]
    fn the_fetch_size_stays_within_the_result_window() {
        assert_eq!(first_body(Flavor::Elasticsearch, "q", 10_000)["fetch_size"], 10_000);
        let (client, server) = es(vec![r#"{"columns":[],"rows":[]}"#]);
        rows(&client, "o", "SELECT 1", 100_000, 1, &|| false).unwrap();
        let requests = server.join().unwrap();
        assert!(requests[0].contains(r#""fetch_size":10000"#), "{}", requests[0]);
    }
}
