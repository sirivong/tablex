//! Elasticsearch and OpenSearch: the Kibana-console requests (`GET idx/_search {...}`) an agent may send as a
//! statement. The SQL of both servers is read-only and is judged like any other SQL; a console request is judged
//! here, by the same allow-list the driver enforces (`dbengine-elasticsearch`, `console.rs`): a request is a **read**
//! only when its path is one of the read APIs and its method is one that API reads with, everything else is a write.
//! The path is compared after percent-decoding, as the driver sends it.

use crate::classify::{Classified, StatementClass};
use serde_json::Value;

const METHODS: [&str; 5] = ["GET", "POST", "PUT", "DELETE", "HEAD"];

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

/// Whether `text` is a console request rather than SQL (the driver's own test).
pub(crate) fn is_console(text: &str) -> bool {
    let Some(line) = significant(text).lines().next() else {
        return false;
    };
    let mut words = line.split_whitespace();
    let (Some(method), Some(target)) = (words.next(), words.next()) else {
        return false;
    };
    METHODS.contains(&method) && !(method == "DELETE" && target.eq_ignore_ascii_case("from")) && !target.starts_with('(')
}

fn decode(part: &str) -> String {
    let bytes = part.as_bytes();
    let hex = |at: usize| bytes.get(at).and_then(|byte| (*byte as char).to_digit(16));
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        match (bytes[at], hex(at + 1), hex(at + 2)) {
            (b'%', Some(high), Some(low)) => {
                out.push((high * 16 + low) as u8);
                at += 3;
            }
            (byte, _, _) => {
                out.push(byte);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// One request: the method, the decoded path segments and query-string parameters, and the rest as the body.
#[derive(Debug)]
pub(crate) struct Request {
    method: String,
    segments: Vec<String>,
    params: Vec<(String, String)>,
    body: String,
}

impl Request {
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        let text = significant(text);
        let mut split = text.splitn(2, char::is_whitespace);
        let method = split.next().unwrap_or_default().to_owned();
        let after = split.next().unwrap_or_default().trim_start();
        let (target, body) = match after.find(char::is_whitespace) {
            Some(at) => (&after[..at], after[at..].trim()),
            None => (after, ""),
        };
        if !METHODS.contains(&method.as_str()) || target.is_empty() {
            return Err("it has no method or no path".into());
        }
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let mut segments = Vec::new();
        for raw in path.trim_start_matches('/').split('/').filter(|raw| !raw.is_empty()) {
            let decoded = decode(raw);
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
                (decode(&name.replace('+', " ")), decode(&value.replace('+', " ")))
            })
            .collect();
        Ok(Self { method, segments, params, body: body.to_owned() })
    }

    fn param(&self, name: &str) -> Option<&str> {
        self.params.iter().find(|(candidate, _)| candidate == name).map(|(_, value)| value.as_str())
    }

    /// The index expression a path starts with (a leading segment that is not an API name), and the segments after it.
    fn split(&self) -> (Option<&str>, Vec<&str>) {
        let segments: Vec<&str> = self.segments.iter().map(String::as_str).collect();
        match segments.split_first() {
            Some((first, rest)) if !first.starts_with('_') || *first == "_all" => (Some(first), rest.to_vec()),
            _ => (None, segments),
        }
    }

    /// Whether the request is one of the known reads (the driver's allow-list).
    pub(crate) fn is_read(&self) -> bool {
        // `scroll` keeps a search context open on the server.
        if self.param("scroll").is_some() {
            return false;
        }
        let reads_with_get = matches!(self.method.as_str(), "GET" | "HEAD");
        let reads_with_post = self.method == "POST" || self.method == "GET";
        let (scoped, rest) = self.split();
        let scoped = scoped.is_some();
        match rest.as_slice() {
            [] => reads_with_get,
            ["_search" | "_count" | "_msearch" | "_mget" | "_mtermvectors" | "_field_caps" | "_analyze" | "_termvectors"] => {
                reads_with_post
            }
            ["_validate", "query"] | ["_explain", _] | ["_termvectors", _] => reads_with_post,
            ["_doc" | "_source", _] if scoped => reads_with_get,
            ["_mapping" | "_mappings" | "_settings" | "_alias" | "_aliases" | "_stats" | "_segments" | "_recovery" | "_shard_stores", ..] => {
                reads_with_get
            }
            _ if scoped => false,
            ["_cat", ..] | ["_nodes", ..] | ["_tasks", ..] | ["_license"] => reads_with_get,
            ["_cluster", "health" | "stats" | "state" | "settings" | "pending_tasks", ..] => reads_with_get,
            ["_resolve", "index", ..]
            | ["_data_stream", ..]
            | ["_index_template", ..]
            | ["_template", ..]
            | ["_component_template", ..]
            | ["_ingest", "pipeline", ..] => reads_with_get,
            _ => false,
        }
    }

    /// The JSON of the body, when it is one document.
    fn json(&self) -> Option<Value> {
        serde_json::from_str(&self.body).ok()
    }

    /// The action lines of a `_bulk` body (`None`: a line that is no JSON, a blank line (a server may skip it where the agent
    /// would take it for a source, and the other way round), an action that is not one of the four, or a missing source, so what it
    /// does cannot be told).
    fn bulk_actions(&self) -> Option<Vec<Value>> {
        let mut actions = Vec::new();
        let mut lines = self.body.lines().map(str::trim);
        while let Some(line) = lines.next() {
            let action: Value = serde_json::from_str(line).ok()?;
            let map = action.as_object().filter(|map| map.len() == 1)?;
            let kind = map.keys().next()?;
            if !matches!(kind.as_str(), "index" | "create" | "update" | "delete") {
                return None;
            }
            if kind != "delete" {
                // The line of the document or the update that follows.
                if lines.next()?.is_empty() {
                    return None;
                }
            }
            actions.push(action);
        }
        Some(actions)
    }

    fn api(&self) -> Option<&str> {
        self.split().1.first().copied()
    }

    /// Whether the path is one of the plain writes the agent reads for certain. Any other shape (a typed path of a 7.x server such as
    /// `idx/type/_delete_by_query`, an API the agent does not know) is dangerous: what it cannot read for certain it does not call plain.
    fn plain_shape(&self) -> bool {
        let (scoped, rest) = self.split();
        match (scoped.is_some(), rest.as_slice()) {
            (true, [] | ["_doc"] | ["_mapping" | "_mappings" | "_settings" | "_refresh" | "_flush" | "_open" | "_bulk" | "_update_by_query"]) => true,
            // The last segment is an id or a name; one that starts with `_` is an API (`idx/_doc/_bulk` is a bulk on a 7.x server).
            (true, ["_doc" | "_create" | "_update" | "_alias" | "_aliases", id])
            | (false, ["_index_template" | "_template" | "_component_template", id] | ["_ingest", "pipeline", id]) => !id.starts_with('_'),
            (false, ["_bulk" | "_aliases"]) => true,
            _ => false,
        }
    }

    /// Why an `_update_by_query` is dangerous, when it is: it changes every document unless its query is narrow, and a script can
    /// delete the match (`ctx.op = 'delete'`), which the agent cannot tell from an update.
    fn update_by_query_danger(&self) -> Option<&'static str> {
        let body = if self.body.is_empty() {
            None
        } else {
            match self.json() {
                Some(body) => Some(body),
                None => return Some("the body of _update_by_query cannot be read, so what it updates or deletes cannot be told"),
            }
        };
        if body.as_ref().is_some_and(|body| has_key(body, "script")) {
            return Some("a script in _update_by_query can delete the documents it matches, which the agent cannot tell from an update");
        }
        let q = self.param("q").map(str::trim);
        let query = body.as_ref().and_then(|body| body.get("query"));
        let broad = q.is_some_and(|q| matches!(q, "*" | "*:*")) || query.is_some_and(|query| has_key(query, "match_all"));
        (broad || (q.is_none() && query.is_none()))
            .then_some("_update_by_query without a narrow query (none, `*` or match_all) updates every document of the index")
    }

    /// Why the request needs a person's look beyond the question of a plain write, when it does.
    pub(crate) fn danger(&self) -> Option<String> {
        if self.is_read() {
            return None;
        }
        let (scoped, rest) = self.split();
        let api = rest.first().copied().unwrap_or_default();
        const SYSTEM_INDEX: &str = "it writes to a system index (a name that starts with a dot)";
        if scoped.is_some_and(|names| names.split(',').any(|name| name.trim().starts_with('.'))) {
            return Some(SYSTEM_INDEX.into());
        }
        if api == "_bulk" {
            let Some(actions) = self.bulk_actions() else {
                return Some("its _bulk body cannot be read to the end, so what it deletes cannot be told".into());
            };
            if actions.iter().any(|action| action.get("delete").is_some()) {
                return Some("the _bulk request deletes documents".into());
            }
            let indices = actions.iter().filter_map(|action| action.as_object()?.values().next()?.get("_index")?.as_str());
            if indices.into_iter().any(|index| index.starts_with('.')) {
                return Some(SYSTEM_INDEX.into());
            }
        }
        match api {
            "_delete_by_query" => return Some("_delete_by_query deletes every document that matches its query, which the agent cannot count".into()),
            "_update_by_query" => {
                if let Some(reason) = self.update_by_query_danger() {
                    return Some(reason.into());
                }
            }
            "_close" | "_shrink" | "_split" | "_clone" | "_reindex" | "_rollover" | "_freeze" | "_unfreeze" => {
                return Some(format!("{api} closes, copies or replaces indices"))
            }
            "_aliases" if scoped.is_none() => {
                // The action names are read from the parsed JSON: `"\u0072emove_index"` is `remove_index` to the server.
                let removes = self.json().and_then(|body| {
                    let actions = body.get("actions")?.as_array()?;
                    Some(actions.iter().any(|action| action.as_object().is_none_or(|map| map.contains_key("remove_index"))))
                });
                if removes != Some(false) {
                    return Some("its actions cannot be read, or remove_index deletes an index".into());
                }
            }
            _ => {}
        }
        let first = self.segments.first().map(String::as_str).unwrap_or_default();
        let second = self.segments.get(1).map(String::as_str).unwrap_or_default();
        if scoped.is_none() {
            if matches!(first, "_security" | "_xpack" | "_shutdown" | "_license" | "_opendistro") || (first == "_plugins" && second == "_security") {
                return Some("it administers the cluster's security, license or shutdown".into());
            }
            if first == "_cluster" || first == "_nodes" {
                return Some("it changes the settings, the routing or the nodes of the cluster".into());
            }
            if first == "_snapshot" && self.segments.last().is_some_and(|last| last == "_restore") {
                return Some("it restores a snapshot over the indices of the cluster".into());
            }
        }
        if self.method == "DELETE" {
            // One document is a plain write; everything else a DELETE names (an index, an alias, a data stream, a template, a
            // pipeline, a policy, a snapshot) is gone for good.
            let document = scoped.is_some() && matches!(rest.as_slice(), ["_doc", _]);
            if !document {
                return Some("DELETE removes an index, an alias, a data stream, a template or another object of the cluster".into());
            }
        }
        if !self.plain_shape() {
            return Some("its path is not one of the plain writes the agent knows, so what it changes cannot be told".into());
        }
        None
    }

    /// The request changes documents only (a write that is not a change of the structure).
    fn data_only(&self) -> bool {
        matches!(self.api(), Some("_doc" | "_create" | "_update" | "_bulk" | "_delete_by_query" | "_update_by_query"))
    }

    /// The indices the request writes to, as the text says them, and whether some target cannot be told (a pattern,
    /// date math, a body that cannot be read).
    pub(crate) fn targets(&self) -> (Vec<String>, bool) {
        let mut names = Vec::new();
        let mut unknown = false;
        let mut add = |expression: &str| {
            for name in expression.split(',').map(str::trim).filter(|name| !name.is_empty()) {
                if name.contains(['*', '<', '?']) || name == "_all" {
                    unknown = true;
                } else {
                    names.push(name.to_owned());
                }
            }
        };
        if let Some(expression) = self.split().0 {
            add(expression);
        }
        let strings = |value: Option<&Value>| -> Vec<String> {
            match value {
                Some(Value::String(text)) => vec![text.clone()],
                Some(Value::Array(items)) => items.iter().filter_map(|item| item.as_str().map(str::to_owned)).collect(),
                _ => Vec::new(),
            }
        };
        match self.api() {
            Some("_bulk") => match self.bulk_actions() {
                Some(actions) => {
                    for action in &actions {
                        let meta = action.as_object().and_then(|map| map.values().next());
                        if let Some(index) = meta.and_then(|meta| meta.get("_index")).and_then(Value::as_str) {
                            add(index);
                        }
                    }
                }
                None => add("*"),
            },
            Some("_reindex") => match self.json() {
                Some(body) => {
                    for expression in strings(body.get("source").and_then(|source| source.get("index"))) {
                        add(&expression);
                    }
                    for expression in strings(body.get("dest").and_then(|dest| dest.get("index"))) {
                        add(&expression);
                    }
                }
                None => add("*"),
            },
            Some("_aliases") => match self.json() {
                Some(body) => {
                    for action in body.get("actions").and_then(Value::as_array).into_iter().flatten() {
                        let meta = action.as_object().and_then(|map| map.values().next());
                        for key in ["index", "indices"] {
                            for expression in strings(meta.and_then(|meta| meta.get(key))) {
                                add(&expression);
                            }
                        }
                    }
                }
                None => add("*"),
            },
            _ => {}
        }
        (names, unknown)
    }
}

/// Whether `key` is a key of `value` or of any object inside it.
fn has_key(value: &Value, key: &str) -> bool {
    match value {
        Value::Object(map) => map.contains_key(key) || map.values().any(|member| has_key(member, key)),
        Value::Array(items) => items.iter().any(|item| has_key(item, key)),
        _ => false,
    }
}

/// The classification of a console request (one statement).
pub(crate) fn classify(text: &str) -> Classified {
    let (statements, class, danger, schema, verb) = match Request::parse(text) {
        Ok(request) => {
            let read = request.is_read();
            (
                1,
                if read { StatementClass::Read } else { StatementClass::Write },
                request.danger(),
                !read && !request.data_only(),
                request.method.clone(),
            )
        }
        Err(error) => (
            1,
            StatementClass::Write,
            Some(format!("the request cannot be understood ({error})")),
            true,
            significant(text).split_whitespace().next().unwrap_or_default().to_ascii_uppercase(),
        ),
    };
    Classified {
        statements,
        class,
        danger,
        schema,
        // The driver asks for `confirmed` on every request that is not a read; the approval is that confirmation.
        driver_confirms: true,
        verb,
        session_state: false,
        session_statement: None,
        unsupported_clause: None,
        blocked_function: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn judged(text: &str) -> Classified {
        classify(text)
    }

    #[test]
    fn a_console_request_is_told_from_sql() {
        for text in ["GET idx/_search {}", "  # note\nPOST /idx/_count", "DELETE /idx/_doc/1", "HEAD idx", "PUT idx\n{}"] {
            assert!(is_console(text), "{text}");
        }
        for text in ["SELECT * FROM idx", "DELETE FROM idx WHERE a = 1", "SHOW TABLES", "GET", "get idx/_search", "-- GET idx\nSELECT 1", ""] {
            assert!(!is_console(text), "{text}");
        }
    }

    #[test]
    fn the_reads_of_the_drivers_allow_list_are_reads() {
        for text in [
            "GET /",
            "GET idx",
            "HEAD idx",
            "GET idx/_search {\"query\":{\"match_all\":{}}}",
            "POST idx/_search {}",
            "POST idx/_count",
            "POST _msearch\n{}\n{}",
            "GET idx/_mapping",
            "GET idx/_doc/1",
            "GET idx/_source/1",
            "POST idx/_validate/query",
            "GET idx/_explain/1",
            "GET _cat/indices?format=json",
            "GET _cluster/health",
            "GET _cluster/stats",
            "GET _nodes/stats",
            "GET _tasks",
            "GET _resolve/index/logs-*",
            "GET _data_stream",
            "GET _index_template",
            "GET _alias",
            "GET _license",
            "GET %69dx/_search",
        ] {
            let class = judged(text);
            assert_eq!((class.class, class.danger.clone()), (StatementClass::Read, None), "{text}");
        }
    }

    #[test]
    fn everything_else_is_a_write() {
        for text in [
            "POST idx/_doc {\"a\":1}",
            "PUT idx/_doc/1 {\"a\":1}",
            "POST idx/_bulk\n{\"index\":{}}\n{\"a\":1}",
            "PUT idx {\"settings\":{}}",
            "POST idx/_mapping {}",
            "GET idx/_search?scroll=1m",
            "POST _search/scroll {}",
            "POST _sql {}",
            "POST %69dx/%5Fdelete_by_query {\"query\":{\"match_all\":{}}}",
            "GET _cluster/reroute",
            "POST _security/user/x {}",
            "GET _search/template",
            "PUT _cluster/settings {}",
            "POST idx/_update/1 {}",
        ] {
            assert_eq!(judged(text).class, StatementClass::Write, "{text}");
        }
        // Documents are data, the rest is schema.
        for text in ["POST idx/_doc {}", "PUT idx/_doc/1 {}", "POST idx/_update/1 {}", "DELETE idx/_doc/1", "POST idx/_delete_by_query {\"query\":{}}"] {
            assert!(!judged(text).schema, "{text}");
        }
        for text in ["PUT idx {}", "POST idx/_mapping {}", "PUT _index_template/t {}", "POST _aliases {}", "DELETE idx"] {
            assert!(judged(text).schema, "{text}");
        }
        // A text that is no request is a dangerous write.
        assert!(judged("GET").danger.is_some());
    }

    #[test]
    fn what_destroys_or_administers_is_dangerous() {
        for text in [
            "DELETE idx",
            "DELETE idx,other",
            "DELETE _data_stream/logs",
            "DELETE idx/_alias/a",
            "DELETE _index_template/t",
            "DELETE _ilm/policy/p",
            "DELETE _ingest/pipeline/p",
            "DELETE _snapshot/repo/snap",
            "POST idx/_delete_by_query {\"query\":{\"match_all\":{}}}",
            "POST idx/_update_by_query",
            "POST idx/_update_by_query {\"script\":\"ctx._source.a=1\"}",
            "POST idx/_close",
            "POST idx/_shrink/small",
            "POST idx/_split/big",
            "POST idx/_clone/copy",
            "POST _reindex {\"source\":{\"index\":\"a\"},\"dest\":{\"index\":\"b\"}}",
            "PUT _cluster/settings {\"persistent\":{}}",
            "POST _cluster/reroute {}",
            "PUT _security/user/x {}",
            "POST _plugins/_security/api/internalusers/x {}",
            "POST _snapshot/repo/snap/_restore",
            "POST idx/_bulk\n{\"index\":{}}\n{\"a\":1}\n{\"delete\":{\"_id\":\"1\"}}",
            "POST idx/_bulk\n{not json",
            "POST _aliases {\"actions\":[{\"remove_index\":{\"index\":\"x\"}}]}",
            "PUT .kibana/_doc/1 {}",
            "POST .tasks/_doc {}",
            "POST _bulk\n{\"index\":{\"_index\":\".security\"}}\n{\"a\":1}",
            "POST idx,.hidden/_doc {}",
            // Typed paths of a 7.x server, and a `_bulk` under one: an API name in any segment counts.
            "POST shop/orders/_delete_by_query {\"query\":{\"term\":{\"a\":1}}}",
            "POST x/_doc/_bulk\n{\"delete\":{\"_index\":\"shop\",\"_id\":\"1\"}}",
            "PUT shop/orders/1 {}",
            "POST idx/_refresh/x {}",
            "POST _sql {\"query\":\"DELETE FROM shop\"}",
            // An action name written with an escape is the name the server reads.
            "POST _aliases {\"actions\":[{\"\\u0072emove_index\":{\"index\":\"x\"}}]}",
            "POST _aliases {not json",
            "POST _aliases {\"actions\":[\"x\"]}",
            // A blank line inside a `_bulk` body is no line the agent can pair with the server's reading of it.
            "POST _bulk\n{\"index\":{}}\n\n{\"delete\":{\"_index\":\"shop\",\"_id\":\"1\"}}\n{\"index\":{}}\n{\"a\":1}",
            "POST _bulk\n{\"index\":{}}\n{\"a\":1}\n\n{\"index\":{}}\n{\"a\":2}",
            "POST _bulk\n{\"frobnicate\":{}}\n{}",
            // An update by query that matches everything, or whose script may delete.
            "POST idx/_update_by_query {\"query\":{\"match_all\":{}}}",
            "POST idx/_update_by_query {\"query\":{\"bool\":{\"must\":[{\"match_all\":{}}]}}}",
            "POST idx/_update_by_query?q=*",
            "POST idx/_update_by_query?q=*:*",
            "POST idx/_update_by_query {\"query\":{\"term\":{\"a\":1}},\"script\":{\"source\":\"ctx.op='delete'\"}}",
            "POST idx/_update_by_query {not json",
        ] {
            assert!(judged(text).danger.is_some(), "{text}");
        }
        for text in [
            "POST idx/_doc {}",
            "PUT idx/_doc/1 {}",
            "DELETE idx/_doc/1",
            "POST idx/_update_by_query {\"query\":{\"term\":{\"a\":1}}}",
            "POST idx/_update_by_query?q=a:1",
            "PUT idx {}",
            "PUT _index_template/t {}",
            "POST idx/_bulk\n{\"index\":{}}\n{\"a\":1}\n{\"update\":{\"_id\":\"1\"}}\n{\"doc\":{\"a\":2}}",
            "POST idx/_mapping {}",
        ] {
            assert_eq!(judged(text).danger, None, "{text}");
        }
    }

    #[test]
    fn the_targets_are_the_indices_of_the_path_and_the_body() {
        let targets = |text: &str| Request::parse(text).unwrap().targets();
        assert_eq!(targets("POST shop-orders/_doc {}"), (vec!["shop-orders".to_owned()], false));
        assert_eq!(targets("DELETE a,b"), (vec!["a".to_owned(), "b".to_owned()], false));
        assert_eq!(targets("POST _bulk\n{\"index\":{\"_index\":\"x\"}}\n{}"), (vec!["x".to_owned()], false));
        assert_eq!(targets("POST _reindex {\"source\":{\"index\":[\"a\",\"b\"]},\"dest\":{\"index\":\"c\"}}").0, ["a", "b", "c"]);
        assert_eq!(targets("POST _aliases {\"actions\":[{\"add\":{\"index\":\"i\",\"alias\":\"a\"}}]}").0, ["i"]);
        for text in ["DELETE logs-*", "POST _all/_delete_by_query {}", "DELETE <logs-{now/d}>", "POST _bulk\n{broken"] {
            assert!(targets(text).1, "{text}");
        }
        assert_eq!(targets("PUT _cluster/settings {}"), (Vec::<String>::new(), false));
    }

    /// An ordinary write reaches the driver confirmed: it asks for `confirmed` on every request that is not a read.
    #[test]
    fn the_driver_confirms_every_write_it_is_sent() {
        for text in ["POST idx/_doc {}", "PUT idx {}", "DELETE idx", "GET idx/_search"] {
            assert!(judged(text).driver_confirms, "{text}");
        }
    }
}
