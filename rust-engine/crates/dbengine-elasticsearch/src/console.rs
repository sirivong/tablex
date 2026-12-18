//! Kibana-console-style requests: `GET index/_search {"query": {...}}`.
//!
//! A query text that starts with an HTTP method and a path (`GET`, `POST`, `PUT`, `DELETE`,
//! `HEAD`; the SQL statements of the two servers never start that way, except `DELETE FROM`,
//! which OpenSearch's legacy SQL has) is one request to the REST API: the method, the path with
//! an optional query string, and the rest of the text as the JSON body (`_msearch` takes
//! newline-delimited JSON). Lines that start with `#` or `//` before the request are comments.
//! One request per run.
//!
//! # Reads and writes
//!
//! The classification is strict and by an allow-list: a request is a **read** only when its path
//! is one of the read APIs below and its method is one that API reads with. Everything else is
//! a **write**: it needs `payload.confirmed`, and a read-only connection refuses it
//! (`query.read_only_violation`). Reads: `GET`/`HEAD` of an index, `_doc`, `_source`, `_mapping`,
//! `_settings`, `_alias`, `_aliases`, `_stats`, `_segments`, `_recovery`, `_shard_stores`,
//! `_resolve/index`, `_data_stream`, `_index_template`, `_template`, `_component_template`,
//! `_ingest/pipeline`, `_cat/*`, `_cluster/{health,stats,state,settings,pending_tasks}`,
//! `_nodes/*`, `_tasks`, `_license` and the root; `GET`/`POST` of `_search`, `_count`,
//! `_msearch`, `_mget`, `_mtermvectors`, `_termvectors`, `_field_caps`, `_validate/query`,
//! `_explain` and `_analyze`. A POST to `_mapping`, `_aliases` or `_settings` changes the
//! cluster; `_search/scroll`, `_pit`, `_async_search` and `_sql` create server-side state and are
//! not in the list either, and neither is a request with a `scroll` parameter (`_search?scroll=1m`
//! opens a scroll context). The path is compared after percent-decoding and is sent re-encoded
//! from the decoded segments, so what is classified is what the server routes.
//!
//! # The reply as rows
//!
//! A `_search` reply is one row per hit: `_id`, `_index`, then the fields of `_source` (or
//! `fields`) flattened to `a.b.c`; a reply of aggregations only is one `aggregations` cell. A reply
//! with hits and aggregations keeps both: the aggregations are the JSON of the `aggregations`
//! cell of the first row (one cell, not one copy per hit; `_aggregations` when a hit has a field
//! of that name), which the app shows read-only.
//! A JSON array of objects (`_cat/...?format=json`) is one row per object, any other object one
//! row of its top-level keys, and text (a `_cat` table without `format=json`) one row per line.

use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde_json::{Map, Value};

const METHODS: [&str; 5] = ["GET", "POST", "PUT", "DELETE", "HEAD"];

/// What an index or path segment keeps unescaped: the unreserved characters and the ones an
/// index expression uses (`,` `*` `:`).
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'_')
    .remove(b'-')
    .remove(b'.')
    .remove(b',')
    .remove(b'*')
    .remove(b':')
    .remove(b'~');
const PARAM: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'_')
    .remove(b'-')
    .remove(b'.')
    .remove(b',')
    .remove(b'*')
    .remove(b':')
    .remove(b'~')
    .remove(b'/');

pub(crate) const NOT_A_READ: &str =
    "this request is not one of the known read APIs: it may change data, settings or the cluster";

/// One request.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Console {
    pub method: String,
    /// The decoded path segments (`["my-index", "_search"]`).
    pub segments: Vec<String>,
    /// The decoded query-string parameters.
    pub params: Vec<(String, String)>,
    pub body: Option<String>,
    /// The body is newline-delimited JSON (`_msearch`, `_bulk`).
    pub ndjson: bool,
}

/// Whether `text` is a console request rather than SQL.
pub(crate) fn looks_like_console(text: &str) -> bool {
    let Some(line) = significant(text).lines().next() else {
        return false;
    };
    let mut words = line.split_whitespace();
    let (Some(method), Some(target)) = (words.next(), words.next()) else {
        return false;
    };
    METHODS.contains(&method)
        && !(method == "DELETE" && target.eq_ignore_ascii_case("from"))
        && !target.starts_with('(')
}

/// `text` without the comment and blank lines before the request.
fn significant(text: &str) -> &str {
    let mut rest = text;
    loop {
        let trimmed = rest.trim_start();
        let line_end = trimmed.find('\n').unwrap_or(trimmed.len());
        let line = &trimmed[..line_end];
        if line.starts_with('#') || line.starts_with("//") {
            rest = &trimmed[line_end..];
        } else {
            return trimmed;
        }
    }
}

impl Console {
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        let text = significant(text);
        let mut split = text.splitn(2, char::is_whitespace);
        let method = split.next().unwrap_or_default().to_owned();
        let after = split.next().unwrap_or_default().trim_start();
        let (target, body) = match after.find(char::is_whitespace) {
            Some(at) => (&after[..at], after[at..].trim()),
            None => (after, ""),
        };
        if !METHODS.contains(&method.as_str()) {
            return Err(format!("`{method}` is not an HTTP method of the REST API"));
        }
        if target.is_empty() {
            return Err("the request has no path".into());
        }
        let (path, query) = match target.split_once('?') {
            Some((path, query)) => (path, query),
            None => (target, ""),
        };
        let mut segments = Vec::new();
        for raw in path.trim_start_matches('/').split('/') {
            if raw.is_empty() {
                continue;
            }
            let decoded = percent_decode_str(raw).decode_utf8_lossy().into_owned();
            if decoded == "." || decoded == ".." || decoded.chars().any(char::is_control) {
                return Err(format!("`{decoded}` is not a valid path segment"));
            }
            segments.push(decoded);
        }
        let params = query
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| {
                let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
                // The server reads `+` as a space in a query string; `%2B` is a plus.
                let decode = |part: &str| {
                    percent_decode_str(&part.replace('+', " ")).decode_utf8_lossy().into_owned()
                };
                (decode(name), decode(value))
            })
            .collect();
        let ndjson = matches!(segments.last().map(String::as_str), Some("_msearch" | "_bulk"));
        let body = (!body.is_empty()).then(|| body.to_owned());
        if let (Some(body), false) = (&body, ndjson) {
            if let Err(error) = serde_json::from_str::<Value>(body) {
                return Err(format!(
                    "the body is not one JSON document ({error}); a run takes one request"
                ));
            }
        }
        Ok(Self {
            method,
            segments,
            params,
            body,
            ndjson,
        })
    }

    /// The path and query string to send, encoded from the decoded parts.
    pub(crate) fn target(&self) -> String {
        let mut target = String::new();
        for segment in &self.segments {
            target.push('/');
            target.extend(utf8_percent_encode(segment, SEGMENT));
        }
        if target.is_empty() {
            target.push('/');
        }
        for (index, (name, value)) in self.params.iter().enumerate() {
            target.push(if index == 0 { '?' } else { '&' });
            target.extend(utf8_percent_encode(name, PARAM));
            if !value.is_empty() {
                target.push('=');
                target.extend(utf8_percent_encode(value, PARAM));
            }
        }
        target
    }

    pub(crate) fn param(&self, name: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(candidate, _)| candidate == name)
            .map(|(_, value)| value.as_str())
    }

    /// The body to send: NDJSON ends with a newline.
    pub(crate) fn body_bytes(&self, replaced: Option<&Value>) -> Option<Vec<u8>> {
        match (replaced, &self.body) {
            (Some(body), _) => Some(body.to_string().into_bytes()),
            (None, Some(body)) if self.ndjson => Some(format!("{body}\n").into_bytes()),
            (None, Some(body)) => Some(body.clone().into_bytes()),
            (None, None) => None,
        }
    }

    /// Whether the request is one of the known reads (see the module docs).
    pub(crate) fn is_read(&self) -> bool {
        // `scroll` keeps a search context open on the server.
        if self.param("scroll").is_some() {
            return false;
        }
        let reads_with_get = matches!(self.method.as_str(), "GET" | "HEAD");
        let reads_with_post = self.method == "POST" || self.method == "GET";
        let segments: Vec<&str> = self.segments.iter().map(String::as_str).collect();
        // A leading segment that is not an API name is an index expression.
        let (scoped, rest) = match segments.split_first() {
            Some((first, rest)) if !first.starts_with('_') || *first == "_all" => (true, rest),
            _ => (false, segments.as_slice()),
        };
        match rest {
            [] => reads_with_get,
            ["_search" | "_count" | "_msearch" | "_mget" | "_mtermvectors" | "_field_caps" | "_analyze" | "_termvectors"] => {
                reads_with_post
            }
            ["_validate", "query"] | ["_explain", _] | ["_termvectors", _] => reads_with_post,
            ["_doc" | "_source", _] if scoped => reads_with_get,
            ["_mapping" | "_mappings" | "_settings" | "_alias" | "_aliases" | "_stats" | "_segments" | "_recovery"
            | "_shard_stores", ..] => reads_with_get,
            _ if scoped => false,
            ["_cat", ..] | ["_nodes", ..] | ["_tasks", ..] | ["_license"] => reads_with_get,
            ["_cluster", "health" | "stats" | "state" | "settings" | "pending_tasks", ..] => reads_with_get,
            ["_resolve", "index", ..] | ["_data_stream", ..] | ["_index_template", ..] | ["_template", ..]
            | ["_component_template", ..] | ["_ingest", "pipeline", ..] => reads_with_get,
            _ => false,
        }
    }

    /// Why the request needs confirmation, when it does: every request that is not a read.
    pub(crate) fn danger(&self) -> Option<&'static str> {
        if self.is_read() {
            None
        } else if self.method == "DELETE" {
            Some("this request deletes an index, a document or another cluster object")
        } else {
            Some(NOT_A_READ)
        }
    }

    /// The `_search` request the driver pages with `from` and `size` of its own: a read of
    /// `_search` whose body and query string say nothing about the window.
    pub(crate) fn server_pageable(&self) -> bool {
        if !self.is_read() || self.segments.last().map(String::as_str) != Some("_search") {
            return false;
        }
        if ["from", "size", "scroll", "search_type", "q", "source", "source_content_type"]
            .iter()
            .any(|name| self.param(name).is_some())
        {
            return false;
        }
        match &self.body {
            None => true,
            Some(body) => match serde_json::from_str::<Value>(body) {
                Ok(Value::Object(map)) => ["from", "size", "search_after", "pit", "scroll"]
                    .iter()
                    .all(|key| !map.contains_key(*key)),
                _ => false,
            },
        }
    }

    /// The body of a paged `_search`: the request's own with `from` and `size` added.
    pub(crate) fn paged_body(&self, from: u64, size: u64) -> Value {
        let mut map = match self.body.as_deref().map(serde_json::from_str::<Value>) {
            Some(Ok(Value::Object(map))) => map,
            _ => Map::new(),
        };
        map.insert("from".into(), from.into());
        map.insert("size".into(), size.into());
        Value::Object(map)
    }
}

/// A reply as a table: column names and rows.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Table {
    pub names: Vec<String>,
    pub rows: Vec<Vec<Value>>,
}

/// Adds `value` under `prefix` to `out`: an object's members one by one as `prefix.key`, anything
/// else (an array, a scalar) as one cell.
fn flatten(prefix: &str, value: &Value, out: &mut Vec<(String, Value)>) {
    match value {
        Value::Object(map) if !map.is_empty() => {
            for (key, member) in map {
                let name = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                flatten(&name, member, out);
            }
        }
        other => out.push((prefix.to_owned(), other.clone())),
    }
}

/// Rows of `entries`, one column per distinct key in the order keys first appear. `leading`
/// columns come first, in their order.
fn union(leading: &[&str], entries: Vec<Vec<(String, Value)>>) -> Table {
    let mut names: Vec<String> = leading.iter().map(|name| (*name).to_owned()).collect();
    let mut index: std::collections::HashMap<String, usize> = names
        .iter()
        .enumerate()
        .map(|(position, name)| (name.clone(), position))
        .collect();
    for entry in &entries {
        for (name, _) in entry {
            if !index.contains_key(name) {
                index.insert(name.clone(), names.len());
                names.push(name.clone());
            }
        }
    }
    let rows = entries
        .into_iter()
        .map(|entry| {
            let mut row = vec![Value::Null; names.len()];
            for (name, value) in entry {
                row[index[&name]] = value;
            }
            row
        })
        .collect();
    Table { names, rows }
}

/// The reply of `_search`: one row per hit.
fn hits_table(reply: &Value, hits: &[Value]) -> Table {
    if hits.is_empty() {
        if let Some(aggregations) = reply.get("aggregations") {
            return Table {
                names: vec!["aggregations".into()],
                rows: vec![vec![aggregations.clone()]],
            };
        }
    }
    let mut entries: Vec<Vec<(String, Value)>> = hits
        .iter()
        .map(|hit| {
            let mut entry = vec![
                ("_id".to_owned(), hit.get("_id").cloned().unwrap_or(Value::Null)),
                ("_index".to_owned(), hit.get("_index").cloned().unwrap_or(Value::Null)),
            ];
            if let Some(source) = hit.get("_source") {
                flatten("", source, &mut entry);
            }
            // Fields asked for with `fields` or `docvalue_fields`: each is an array of values.
            if let Some(Value::Object(fields)) = hit.get("fields") {
                for (name, values) in fields {
                    let value = match values {
                        Value::Array(list) if list.len() == 1 => list[0].clone(),
                        other => other.clone(),
                    };
                    if !entry.iter().any(|(existing, _)| existing == name) {
                        entry.push((name.clone(), value));
                    }
                }
            }
            entry
        })
        .collect();
    // Hits and aggregations: the aggregations ride on the first row.
    if let Some(aggregations) = reply.get("aggregations") {
        let name = if entries.iter().flatten().any(|(existing, _)| existing == "aggregations") {
            "_aggregations"
        } else {
            "aggregations"
        };
        if let Some(first) = entries.first_mut() {
            first.push((name.to_owned(), aggregations.clone()));
        }
    }
    union(&["_id", "_index"], entries)
}

/// The reply body as rows (see the module docs).
pub(crate) fn table_of(body: &str) -> Table {
    if body.trim().is_empty() {
        return Table {
            names: Vec::new(),
            rows: Vec::new(),
        };
    }
    let Ok(reply) = serde_json::from_str::<Value>(body) else {
        return Table {
            names: vec!["text".into()],
            rows: body
                .lines()
                .map(|line| vec![Value::String(line.to_owned())])
                .collect(),
        };
    };
    if let Some(Value::Array(hits)) = reply.get("hits").and_then(|hits| hits.get("hits")) {
        return hits_table(&reply, hits);
    }
    match &reply {
        Value::Array(items) if items.iter().all(Value::is_object) && !items.is_empty() => {
            let entries = items
                .iter()
                .map(|item| {
                    let mut entry = Vec::new();
                    flatten("", item, &mut entry);
                    entry
                })
                .collect();
            union(&[], entries)
        }
        Value::Array(items) => Table {
            names: vec!["value".into()],
            rows: items.iter().map(|item| vec![item.clone()]).collect(),
        },
        Value::Object(map) if !map.is_empty() => Table {
            names: map.keys().cloned().collect(),
            rows: vec![map.values().cloned().collect()],
        },
        Value::Null | Value::Object(_) => Table {
            names: Vec::new(),
            rows: Vec::new(),
        },
        scalar => Table {
            names: vec!["result".into()],
            rows: vec![vec![scalar.clone()]],
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(text: &str) -> Console {
        Console::parse(text).unwrap()
    }

    #[test]
    fn a_console_request_is_told_from_sql() {
        for text in [
            "GET idx/_search {\"query\":{\"match_all\":{}}}",
            "  # find them\n// again\nPOST /idx/_count",
            "DELETE /idx/_doc/1",
            "HEAD idx",
            "PUT idx\n{\"settings\":{}}",
        ] {
            assert!(looks_like_console(text), "{text}");
        }
        for text in [
            "SELECT * FROM idx",
            "DELETE FROM idx WHERE a = 1",
            "delete from idx",
            "SHOW TABLES",
            "GET",
            "get idx/_search",
            "-- GET idx\nSELECT 1",
            "",
        ] {
            assert!(!looks_like_console(text), "{text}");
        }
    }

    #[test]
    fn a_request_is_method_path_query_and_body() {
        let request = parse("# comment\nGET /my%20idx,other/_search?size=5&pretty\n{\n  \"query\": {\"match_all\": {}}\n}");
        assert_eq!(request.method, "GET");
        assert_eq!(request.segments, ["my idx,other", "_search"]);
        assert_eq!(request.params, [("size".to_owned(), "5".to_owned()), ("pretty".to_owned(), String::new())]);
        assert!(request.body.as_deref().unwrap().starts_with('{') && !request.ndjson);
        assert_eq!(request.target(), "/my%20idx,other/_search?size=5&pretty");
        let one_line = parse("GET idx/_search {\"size\": 1}");
        assert_eq!((one_line.segments.len(), one_line.body.as_deref()), (2, Some("{\"size\": 1}")));
        let root = parse("GET /");
        assert_eq!((root.segments.is_empty(), root.target().as_str()), (true, "/"));
        let ndjson = parse("POST _msearch\n{}\n{\"query\":{\"match_all\":{}}}");
        assert!(ndjson.ndjson);
        assert_eq!(ndjson.body_bytes(None).unwrap().last(), Some(&b'\n'));
    }

    #[test]
    fn what_cannot_be_one_request_is_refused() {
        assert!(Console::parse("GET idx/_search {not json").unwrap_err().contains("JSON"));
        assert!(Console::parse("GET idx/_search {} {}").is_err(), "two documents are not one body");
        assert!(Console::parse("GET ../_cluster/settings").is_err());
        assert!(Console::parse("GET idx/%0A_search").is_err());
        assert!(Console::parse("GET").is_err());
    }

    #[test]
    fn the_path_is_sent_as_it_was_classified() {
        // An escaped underscore is the same API after decoding, and is sent unescaped.
        let sneaky = parse("POST idx/%5Fdelete_by_query");
        assert_eq!(sneaky.segments, ["idx", "_delete_by_query"]);
        assert_eq!(sneaky.target(), "/idx/_delete_by_query");
        assert!(!sneaky.is_read());
        let slash = parse("GET %3Clogs-%7Bnow%2Fd%7D%3E/_search");
        assert_eq!(slash.segments, ["<logs-{now/d}>", "_search"]);
        assert_eq!(slash.target(), "/%3Clogs-%7Bnow%2Fd%7D%3E/_search");
    }

    #[test]
    fn only_the_known_reads_are_reads() {
        let read = |text: &str| parse(text).is_read();
        for text in [
            "GET /",
            "GET idx",
            "HEAD idx",
            "GET idx/_search",
            "POST idx/_search {}",
            "GET idx/_search {}",
            "POST _search",
            "POST logs-*,other/_count",
            "GET _all/_search",
            "GET idx/_doc/1",
            "HEAD idx/_doc/1",
            "GET idx/_source/1",
            "GET idx/_mapping",
            "GET idx/_mapping/field/name",
            "GET _mapping",
            "GET idx/_settings",
            "GET _aliases",
            "GET _alias/a",
            "GET idx/_stats",
            "GET _cat/indices?format=json",
            "GET _cat/health",
            "GET _cluster/health",
            "GET _cluster/health/idx",
            "GET _cluster/stats",
            "GET _cluster/state/metadata",
            "GET _nodes/stats",
            "GET _tasks",
            "GET _resolve/index/*",
            "GET _data_stream",
            "GET _index_template/t",
            "POST _msearch\n{}\n{}",
            "POST _mget {\"ids\":[\"1\"]}",
            "POST idx/_validate/query",
            "GET idx/_explain/1",
            "POST _analyze {\"text\":\"a\"}",
        ] {
            assert!(read(text), "{text} is a read");
        }
        for text in [
            "PUT idx",
            "DELETE idx",
            "DELETE idx/_doc/1",
            "POST idx/_doc {}",
            "PUT idx/_doc/1 {}",
            "POST idx/_update/1 {}",
            "POST idx/_delete_by_query {}",
            "POST idx/_update_by_query",
            "POST _reindex {}",
            "POST _bulk\n{}",
            "POST idx/_close",
            "POST idx/_forcemerge",
            "POST _aliases {}",
            "PUT idx/_mapping {}",
            "POST idx/_mapping {}",
            "PUT idx/_settings {}",
            "PUT _cluster/settings {}",
            "POST _cluster/reroute",
            "POST _tasks/x:1/_cancel",
            "POST _search/scroll {}",
            "DELETE _search/scroll",
            "POST idx/_pit?keep_alive=1m",
            "POST _async_search",
            "POST _sql?format=json {}",
            "GET _snapshot/repo",
            "GET _security/api_key",
            "POST idx/_cache/clear",
            "GET idx/_doc",
            "POST idx/_doc/1",
            "POST _cat/indices",
            "POST _nodes/stats",
            "GET _search/template",
            "GET idx/_unknown",
            "DELETE _search",
            "PUT _search",
        ] {
            assert!(!read(text), "{text} is not a read");
        }
    }

    #[test]
    fn a_write_needs_confirmation_and_a_delete_says_so() {
        assert_eq!(parse("GET idx/_search").danger(), None);
        assert_eq!(parse("POST idx/_doc {}").danger(), Some(NOT_A_READ));
        assert!(parse("DELETE idx").danger().unwrap().contains("deletes"));
    }

    #[test]
    fn only_an_unconstrained_search_is_paged_by_the_driver() {
        assert!(parse("GET idx/_search").server_pageable());
        assert!(parse("GET idx/_search {\"query\":{\"match_all\":{}}}").server_pageable());
        for text in [
            "GET idx/_search {\"size\": 3}",
            "GET idx/_search {\"from\": 3}",
            "GET idx/_search {\"search_after\": [1]}",
            "GET idx/_search?size=3",
            "GET idx/_search?q=a",
            "GET idx/_count",
            "GET _cat/indices",
            "POST idx/_delete_by_query",
        ] {
            assert!(!parse(text).server_pageable(), "{text}");
        }
        let paged = parse("GET idx/_search {\"query\":{\"match_all\":{}}}").paged_body(20, 11);
        assert_eq!(paged, json!({"query": {"match_all": {}}, "from": 20, "size": 11}));
        assert_eq!(parse("GET idx/_search").paged_body(0, 5), json!({"from": 0, "size": 5}));
    }

    #[test]
    fn a_search_reply_is_one_row_per_hit_with_flattened_fields() {
        let table = table_of(
            r#"{"hits":{"total":{"value":2},"hits":[
              {"_index":"i","_id":"a1","_source":{"name":"alpha","addr":{"city":"X","zip":5},"tags":["a","b"]}},
              {"_index":"i","_id":"a2","_source":{"name":"beta","qty":2}}]}}"#,
        );
        assert_eq!(table.names, ["_id", "_index", "name", "addr.city", "addr.zip", "tags", "qty"]);
        assert_eq!(table.rows[0], [json!("a1"), json!("i"), json!("alpha"), json!("X"), json!(5), json!(["a", "b"]), Value::Null]);
        assert_eq!(table.rows[1][6], json!(2));
        assert_eq!(table.rows[1][3], Value::Null);
        // `fields` come as one-element arrays.
        let fields = table_of(r#"{"hits":{"hits":[{"_id":"1","_index":"i","fields":{"qty":[3],"tag":["a","b"]}}]}}"#);
        assert_eq!(fields.rows[0][2], json!(3));
        assert_eq!(fields.rows[0][3], json!(["a", "b"]));
    }

    #[test]
    fn a_search_without_hits_is_its_aggregations_or_the_id_columns() {
        let aggs = table_of(r#"{"hits":{"hits":[]},"aggregations":{"n":{"value":3}}}"#);
        assert_eq!(aggs.names, ["aggregations"]);
        assert_eq!(aggs.rows[0][0], json!({"n": {"value": 3}}));
        let empty = table_of(r#"{"hits":{"hits":[]}}"#);
        assert_eq!((empty.names.as_slice(), empty.rows.len()), (["_id".to_owned(), "_index".to_owned()].as_slice(), 0));
    }

    #[test]
    fn a_search_with_hits_and_aggregations_keeps_both() {
        let table = table_of(
            r#"{"hits":{"hits":[{"_id":"1","_index":"i","_source":{"a":1}},{"_id":"2","_index":"i","_source":{"a":2}}]},
               "aggregations":{"n":{"value":3}}}"#,
        );
        assert_eq!(table.names, ["_id", "_index", "a", "aggregations"]);
        assert_eq!(table.rows[0][3], json!({"n": {"value": 3}}));
        assert_eq!(table.rows[1][3], Value::Null);
        // A hit's own `aggregations` field is not overwritten.
        let clash = table_of(
            r#"{"hits":{"hits":[{"_id":"1","_index":"i","_source":{"aggregations":"mine"}}]},"aggregations":{"n":1}}"#,
        );
        assert_eq!(clash.names, ["_id", "_index", "aggregations", "_aggregations"]);
        assert_eq!((&clash.rows[0][2], &clash.rows[0][3]), (&json!("mine"), &json!({"n": 1})));
    }

    #[test]
    fn a_plus_in_a_query_string_is_a_space_and_a_scroll_is_not_a_read() {
        let request = parse("GET idx/_search?q=a+b&x=1%2B2&y=p%20q");
        assert_eq!(request.param("q"), Some("a b"));
        assert_eq!(request.param("x"), Some("1+2"));
        assert_eq!(request.param("y"), Some("p q"));
        // Sent as the server reads it: a space is `%20`, a plus `%2B`.
        assert_eq!(request.target(), "/idx/_search?q=a%20b&x=1%2B2&y=p%20q");
        assert!(request.is_read());
        for text in [
            "GET idx/_search?scroll=1m",
            "POST idx/_search?scroll=1m&size=10",
            "GET idx/_search?scroll",
            "GET _search?q=a&scroll=30s",
        ] {
            let scroll = parse(text);
            assert!(!scroll.is_read(), "{text}");
            assert!(scroll.danger().is_some(), "{text}");
            assert!(!scroll.server_pageable(), "{text}");
        }
    }

    #[test]
    fn other_replies_are_rows_of_their_keys() {
        let cat = table_of(r#"[{"index":"a","docs.count":"3"},{"index":"b","health":"green"}]"#);
        assert_eq!(cat.names, ["index", "docs.count", "health"]);
        assert_eq!(cat.rows[1], [json!("b"), Value::Null, json!("green")]);
        let count = table_of(r#"{"count":3,"_shards":{"total":1}}"#);
        assert_eq!(count.names, ["count", "_shards"]);
        assert_eq!(count.rows[0][0], json!(3));
        let text = table_of("green open idx\ngreen open b\n");
        assert_eq!((text.names.as_slice(), text.rows.len()), (["text".to_owned()].as_slice(), 2));
        assert_eq!(table_of("").rows.len(), 0);
        assert_eq!(table_of("true").rows[0][0], json!(true));
        assert_eq!(table_of("[1,2]").rows.len(), 2);
        assert!(table_of("{}").names.is_empty());
    }
}
