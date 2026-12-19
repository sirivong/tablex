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
pub fn is_console(text: &str) -> bool {
    let Some(line) = significant(text).lines().next() else {
        return false;
    };
    let mut words = line.split_whitespace();
    let (Some(method), Some(target)) = (words.next(), words.next()) else {
        return false;
    };
    METHODS.contains(&method) && !(method == "DELETE" && target.eq_ignore_ascii_case("from")) && !target.starts_with('(')
}

/// Whether the console request in `text` is one request whatever its body holds: the body is one JSON document, the NDJSON of a
/// `_bulk` or an `_msearch`, or there is none. A `;` or a `\"` inside it is then no end of a statement.
pub fn is_one_request(text: &str) -> bool {
    let Ok(request) = Request::parse(text) else { return false };
    request.body.is_empty() || request.json().is_some() || matches!(request.segments.last().map(String::as_str), Some("_bulk" | "_msearch"))
}

/// Whether a console request may change what a navigator lists (an index, an alias or a data stream appears or goes): the writes that
/// make or remove one, a document write among them (it makes the index when there is none). The ones that change content, mappings,
/// settings or the cluster do not.
pub fn may_change_listing(text: &str) -> bool {
    let Ok(request) = Request::parse(text) else { return false };
    if request.is_read() {
        return false;
    }
    let (scoped, rest) = request.split();
    match (scoped.is_some(), rest.first().copied()) {
        (true, None) => true,
        (true, Some("_doc" | "_create")) => request.method != "DELETE",
        (true, Some("_bulk" | "_alias" | "_aliases" | "_rollover" | "_clone" | "_shrink" | "_split" | "_freeze" | "_unfreeze")) => true,
        (false, _) => match request.segments.first().map(String::as_str) {
            Some("_bulk" | "_aliases" | "_reindex" | "_data_stream") => true,
            Some("_snapshot") => request.segments.last().is_some_and(|last| last == "_restore"),
            _ => false,
        },
        _ => false,
    }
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

    /// The body as one JSON object: `Ok(None)` when there is none, `Err` when it is something else (what it says cannot be told).
    fn body_map(&self) -> Result<Option<serde_json::Map<String, Value>>, ()> {
        if self.body.is_empty() {
            return Ok(None);
        }
        match serde_json::from_str::<Value>(&self.body) {
            Ok(Value::Object(map)) => Ok(Some(map)),
            _ => Err(()),
        }
    }

    /// The actions of a `_bulk` body (`None`: a line that is no JSON, a blank line (a server may skip it where the agent
    /// would take it for a source, and the other way round), an action that is not one of the four, a metadata that is no
    /// object, an update with no readable source, or a missing source, so what it does cannot be told).
    fn bulk_actions(&self) -> Option<Vec<BulkAction>> {
        let mut actions = Vec::new();
        let mut lines = self.body.lines().map(str::trim);
        while let Some(line) = lines.next() {
            let action: Value = serde_json::from_str(line).ok()?;
            let (kind, meta) = action.as_object().filter(|map| map.len() == 1)?.iter().next()?;
            if !matches!(kind.as_str(), "index" | "create" | "update" | "delete") || !meta.is_object() {
                return None;
            }
            let mut source = None;
            if kind != "delete" {
                // The line of the document or the update that follows.
                let line = lines.next().filter(|line| !line.is_empty())?;
                if kind == "update" {
                    source = Some(serde_json::from_str::<Value>(line).ok()?);
                }
            }
            actions.push(BulkAction { kind: kind.clone(), meta: meta.clone(), source });
        }
        Some(actions)
    }

    fn api(&self) -> Option<&str> {
        self.split().1.first().copied()
    }

    /// The shape of the path when it is one of the plain writes the agent reads for certain. Any other shape (a typed path of a 7.x
    /// server such as `idx/type/_delete_by_query`, a segment holding a `/`, an API the agent does not know) is not plain: what it
    /// cannot read for certain it does not call plain.
    fn shape(&self) -> Option<Shape> {
        let (scoped, rest) = self.split();
        // The last segment is an id or a name; one that starts with `_` is an API (`idx/_doc/_bulk` is a bulk on a 7.x server).
        let named = |name: &&str| !name.starts_with('_');
        let shape = match (scoped.is_some(), rest.as_slice()) {
            (true, []) => Shape::Index,
            (true, ["_doc"]) => Shape::Doc,
            (true, ["_doc" | "_create", id]) if named(id) => Shape::Doc,
            (true, ["_update", id]) if named(id) => Shape::DocUpdate,
            (_, ["_bulk"]) => Shape::Bulk,
            (true, ["_update_by_query"]) => Shape::ByQuery,
            (true, ["_mapping" | "_mappings" | "_settings" | "_refresh" | "_flush" | "_open"]) => Shape::Admin,
            (true, ["_alias" | "_aliases", name]) if named(name) => Shape::PathAlias,
            (false, ["_aliases"]) => Shape::Aliases,
            (false, ["_index_template" | "_template" | "_component_template", id]) if named(id) => Shape::Template,
            (false, ["_ingest", "pipeline", id]) if named(id) => Shape::Pipeline,
            _ => return None,
        };
        // An encoded `/` is part of a document id (`a%2Fb`), and of nothing else: in an index or an API segment it would move the write.
        let id_at = matches!(shape, Shape::Doc | Shape::DocUpdate).then(|| self.segments.len() - 1).filter(|_| !rest.is_empty());
        let slash = self.segments.iter().enumerate().any(|(at, segment)| segment.contains('/') && Some(at) != id_at);
        (!slash).then_some(shape)
    }

    /// Whether every query parameter is one `shape` takes without changing its target or its effect, and none is repeated (the
    /// server may read the last of two, the agent the first). Anything else (`index`, `pipeline`, `source`, ...) says more than the
    /// path does.
    fn params_ok(&self, shape: Shape) -> bool {
        const COMMON: [&str; 8] = ["pretty", "human", "error_trace", "filter_path", "timeout", "master_timeout", "cluster_manager_timeout", "wait_for_active_shards"];
        let extra: &[&str] = match shape {
            Shape::Index | Shape::PathAlias | Shape::Aliases | Shape::Pipeline => &[],
            Shape::Admin => &["ignore_unavailable", "allow_no_indices", "expand_wildcards", "preserve_existing", "flat_settings"],
            Shape::Doc => &["refresh", "routing", "if_seq_no", "if_primary_term", "version", "version_type", "op_type", "require_alias"],
            Shape::DocUpdate => &["refresh", "routing", "if_seq_no", "if_primary_term", "retry_on_conflict", "require_alias", "_source", "_source_includes", "_source_excludes"],
            Shape::Bulk => &["refresh", "routing", "require_alias", "_source", "_source_includes", "_source_excludes"],
            Shape::ByQuery => &[
                "conflicts", "refresh", "routing", "wait_for_completion", "requests_per_second", "scroll_size", "q", "df", "analyzer",
                "default_operator", "lenient", "slices", "max_docs", "ignore_unavailable", "allow_no_indices", "expand_wildcards",
            ],
            Shape::Template => &["create", "cause"],
        };
        self.params.iter().enumerate().all(|(at, (name, _))| {
            (COMMON.contains(&name.as_str()) || extra.contains(&name.as_str())) && !self.params[..at].iter().any(|(earlier, _)| earlier == name)
        })
    }

    /// Why an `_update_by_query` is dangerous, when it is: it changes every document unless its query really narrows, and a script can
    /// delete the match (`ctx.op = 'delete'`) or move it (`ctx._index`), which the agent cannot tell from an update.
    fn update_by_query_danger(&self) -> Option<&'static str> {
        let Ok(body) = self.body_map() else {
            return Some("the body of _update_by_query cannot be read, so what it updates or deletes cannot be told");
        };
        let query = body.as_ref().and_then(|body| body.get("query"));
        if let Some(body) = &body {
            if body.contains_key("script") {
                return Some("a script in _update_by_query can delete the documents it matches, which the agent cannot tell from an update");
            }
            if body.keys().any(|key| !matches!(key.as_str(), "query" | "max_docs" | "slice")) {
                return Some("_update_by_query has a field the agent does not know, so what it updates cannot be told");
            }
        }
        let q = self.param("q").map(str::trim);
        let narrow = (q.is_some() || query.is_some()) && q.is_none_or(narrow_q) && query.is_none_or(narrow_query);
        (!narrow).then_some("_update_by_query without a query that narrows (a term, terms, ids, range with a bound or match) can update every document of the index")
    }

    /// Why the request needs a person's look beyond the question of a plain write, when it does.
    pub(crate) fn danger(&self) -> Option<String> {
        if self.is_read() {
            return None;
        }
        let (scoped, rest) = self.split();
        let api = rest.first().copied().unwrap_or_default();
        const SYSTEM_INDEX: &str = "it writes to a system index (a name that starts with a dot)";
        if self.named().0.iter().any(|expression| expression.split(',').any(is_system)) {
            return Some(SYSTEM_INDEX.into());
        }
        if self.broad_expression() {
            return Some("its index expression is a pattern, `_all` or has an empty element: it writes to many indices at once".into());
        }
        if let Some(reason) = self.body_danger() {
            return Some(reason.into());
        }
        if api == "_bulk" {
            let Some(actions) = self.bulk_actions() else {
                return Some("its _bulk body cannot be read to the end, so what it deletes cannot be told".into());
            };
            if actions.iter().any(|action| action.kind == "delete") {
                return Some("the _bulk request deletes documents".into());
            }
            if actions.iter().any(|action| action.source.as_ref().is_some_and(|source| source.get("script").is_some())) {
                return Some("a script in a _bulk update can delete the document, which the agent cannot tell from an update".into());
            }
        }
        match api {
            "_delete_by_query" => return Some("_delete_by_query deletes every document that matches its query, which the agent cannot count".into()),
            "_update_by_query" => {
                if let Some(reason) = self.update_by_query_danger() {
                    return Some(reason.into());
                }
            }
            "_update" if self.shape() == Some(Shape::DocUpdate) => {
                // A script can delete the document (`ctx.op = 'delete'`); a partial `doc` cannot.
                if self.body_map().ok().flatten().is_none_or(|body| body.contains_key("script")) {
                    return Some("an _update with a script (or one that cannot be read) may delete the document".into());
                }
            }
            "_close" | "_shrink" | "_split" | "_clone" | "_reindex" | "_rollover" | "_freeze" | "_unfreeze" => {
                return Some(format!("{api} closes, copies or replaces indices"))
            }
            "_aliases" if scoped.is_none() && self.alias_actions_danger() != Some(false) => {
                return Some("its actions cannot be read, or they remove an index or an alias that the request does not add again".into());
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
        if !self.shape().is_some_and(|shape| self.params_ok(shape)) {
            return Some("its path or its parameters are not those of a plain write the agent knows, so what it changes cannot be told".into());
        }
        None
    }

    /// Whether an index expression of the request (the path's, a `_bulk` action's `_index`) is a pattern, `_all` or has an empty element
    /// (`,` is every index): a write to many indices at once, system ones among them.
    fn broad_expression(&self) -> bool {
        let (scoped, _) = self.split();
        let mut expressions: Vec<String> = scoped.map(str::to_owned).into_iter().collect();
        if self.shape() == Some(Shape::Bulk) {
            for action in self.bulk_actions().unwrap_or_default() {
                if let Some(Value::String(index)) = action.meta.get("_index") {
                    expressions.push(index.clone());
                }
            }
        }
        expressions.iter().flat_map(|expression| expression.split(',')).map(str::trim).any(|part| part.is_empty() || part == "_all" || part.contains(['*', '?']))
    }

    /// Whether the body of a plain shape sets an ingest pipeline (`pipeline`, `default_pipeline`, `final_pipeline`; `_none` unsets one): a
    /// pipeline can send what passes through it to any index, and the agent does not read processors.
    fn sets_pipeline(&self) -> bool {
        let (_, rest) = self.split();
        let Some(shape) = self.shape() else { return false };
        match (shape, self.body_map()) {
            (Shape::Index, Ok(Some(body))) => body.get("settings").is_some_and(pipeline_set),
            (Shape::Admin, Ok(Some(body))) => rest.first() == Some(&"_settings") && pipeline_set(&Value::Object(body)),
            (Shape::Template, Ok(Some(body))) => [body.get("settings"), body.get("template").and_then(|template| template.get("settings"))].into_iter().flatten().any(pipeline_set),
            (Shape::Bulk, _) => self.bulk_actions().unwrap_or_default().iter().any(|action| pipeline_set(&action.meta)),
            _ => false,
        }
    }

    /// Why the body of a plain shape makes the request dangerous, beyond what the path and the query say.
    fn body_danger(&self) -> Option<&'static str> {
        match self.shape()? {
            Shape::Pipeline => Some("an ingest pipeline can send the documents that pass through it to any index, which the agent cannot read from its processors"),
            Shape::PathAlias if !self.alias_body_plain() => Some("the body of this alias request holds a field the agent does not read: a nested index can replace the path's"),
            _ if self.sets_pipeline() => Some("it sets an ingest pipeline, which can send documents to any index"),
            _ => None,
        }
    }

    /// Whether the body of `PUT idx/_alias/name` holds, outside `filter`, only scalars (and lists of names under `index` and `alias`):
    /// the server replaces the path's index and alias by the ones the body names, wherever it names them.
    fn alias_body_plain(&self) -> bool {
        let Ok(body) = self.body_map() else { return false };
        body.is_none_or(|body| {
            body.iter().all(|(key, value)| match key.as_str() {
                "filter" => true,
                "index" | "alias" => expressions(Some(value)).is_some(),
                "routing" | "index_routing" | "search_routing" | "is_write_index" => !value.is_object() && !value.is_array(),
                _ => false,
            })
        })
    }

    /// For the actions of `POST _aliases`: `Some(true)` when one removes an index, an alias with a wildcard, or an alias the same request
    /// does not add again (a swap is plain); `None` when they cannot be read.
    fn alias_actions_danger(&self) -> Option<bool> {
        let body = self.json()?;
        let actions = body.get("actions")?.as_array()?;
        let (mut added, mut removed) = (Vec::new(), Vec::new());
        let mut broad = false;
        for action in actions {
            let map = action.as_object()?;
            for (kind, meta) in map {
                let meta = meta.as_object()?;
                let aliases = ["alias", "aliases"].iter().filter_map(|key| meta.get(*key)).map(|value| expressions(Some(value))).collect::<Option<Vec<_>>>()?.concat();
                let indices = ["index", "indices"].iter().filter_map(|key| meta.get(*key)).map(|value| expressions(Some(value))).collect::<Option<Vec<_>>>()?.concat();
                match kind.as_str() {
                    "add" => added.extend(aliases),
                    "remove" => {
                        broad |= aliases.is_empty() || aliases.iter().chain(&indices).flat_map(|name| name.split(',')).any(|part| part.trim().is_empty() || part.trim() == "_all" || part.contains(['*', '?']));
                        removed.extend(aliases);
                    }
                    "remove_index" => return Some(true),
                    _ => return None,
                }
            }
        }
        Some(broad || removed.iter().any(|alias| !added.contains(alias)))
    }

    /// The request changes documents only (a write that is not a change of the structure).
    fn data_only(&self) -> bool {
        matches!(self.api(), Some("_doc" | "_create" | "_update" | "_bulk" | "_delete_by_query" | "_update_by_query"))
    }

    /// The index expressions the request writes to, as the text says them (a name, a comma list, a pattern, date math), and
    /// whether something it names cannot be read. **Fails closed**: the target is known only when every place that can name an
    /// index was read, and only these name it: the path; the metadata of a `_bulk` action; the alias and index of an alias body; the
    /// `aliases` of an index body; the patterns and aliases of a template; the bodies of the APIs below. A parameter that is not one
    /// of the plain shape's, a pipeline, a script, a body that is no JSON or says something the agent does not read, and a path of a
    /// shape it does not know are unreadable.
    fn named(&self) -> (Vec<String>, bool) {
        let (scoped, rest) = self.split();
        let mut names: Vec<String> = scoped.map(str::to_owned).into_iter().collect();
        let mut readable = true;
        // A parameter that names an index or a pipeline moves the write wherever it says, whatever the path is.
        if ["index", "indices", "pipeline", "default_pipeline", "final_pipeline", "source"].iter().any(|name| self.param(name).is_some()) {
            readable = false;
            // What it names is still a name (a system index is one).
            names.extend(["index", "indices"].iter().filter_map(|name| self.param(name)).map(str::to_owned));
        }
        match self.shape() {
            Some(shape) => {
                readable &= self.params_ok(shape);
                self.name_plain(shape, &rest, scoped.is_none(), &mut names, &mut readable);
            }
            None => self.name_other(&rest, scoped.is_some(), &mut names, &mut readable),
        }
        (names, !readable)
    }

    /// The part of [`Self::named`] for a plain shape: what its body adds to the path.
    fn name_plain(&self, shape: Shape, rest: &[&str], unscoped: bool, names: &mut Vec<String>, readable: &mut bool) {
        let body = self.body_map();
        match shape {
            // A document is data.
            Shape::Doc => {}
            Shape::Index => self.index_body(&[], names, readable),
            Shape::DocUpdate => match &body {
                Ok(body) => *readable &= !body.as_ref().is_some_and(|body| body.contains_key("script")),
                Err(()) => *readable = false,
            },
            Shape::ByQuery => match &body {
                Ok(body) => *readable &= body.as_ref().is_none_or(|body| body.keys().all(|key| matches!(key.as_str(), "query" | "max_docs" | "slice"))),
                Err(()) => *readable = false,
            },
            Shape::Admin => {
                // The body of `_settings` is settings; the field names of a mapping are data, whatever they are called.
                if rest.first() == Some(&"_settings") {
                    match &body {
                        Ok(body) => *readable &= !body.as_ref().is_some_and(|body| pipeline_set(&Value::Object(body.clone()))),
                        Err(()) => *readable = false,
                    }
                }
            }
            Shape::Bulk => match self.bulk_actions() {
                Some(actions) => {
                    for action in &actions {
                        let meta = action.meta.as_object();
                        *readable &= meta.is_some_and(|meta| meta.keys().all(|key| BULK_META.contains(&key.as_str())));
                        match meta.and_then(|meta| meta.get("_index")) {
                            None => *readable &= !unscoped,
                            Some(Value::String(index)) => names.push(index.clone()),
                            Some(_) => *readable = false,
                        }
                        *readable &= !action.source.as_ref().is_some_and(|source| source.get("script").is_some());
                    }
                }
                None => *readable = false,
            },
            // The path names the alias, and the body may replace both it and the index.
            Shape::PathAlias => {
                names.extend(rest.get(1).map(|name| (*name).to_owned()));
                *readable &= self.alias_body_plain();
                if let Ok(Some(body)) = &body {
                    for key in ["index", "alias"] {
                        names.extend(expressions(body.get(key)).unwrap_or_default());
                    }
                }
            }
            Shape::Aliases => {
                let actions = self.json().and_then(|body| body.get("actions").and_then(Value::as_array).cloned());
                match actions {
                    Some(actions) => {
                        for action in &actions {
                            let Some(action) = action.as_object() else {
                                *readable = false;
                                continue;
                            };
                            for meta in action.values() {
                                let Some(meta) = meta.as_object() else {
                                    *readable = false;
                                    continue;
                                };
                                let mut indices = false;
                                for key in ["index", "indices", "alias", "aliases"] {
                                    if meta.contains_key(key) {
                                        indices |= key.starts_with("ind");
                                        match expressions(meta.get(key)) {
                                            Some(found) => names.extend(found),
                                            None => *readable = false,
                                        }
                                    }
                                }
                                *readable &= indices;
                            }
                        }
                    }
                    None => *readable = false,
                }
            }
            // The patterns of a template are the indices it will apply to, and its aliases and pipelines reach further.
            Shape::Template => match self.json().filter(Value::is_object) {
                Some(body) => {
                    *readable &= !self.sets_pipeline();
                    if rest.first() != Some(&"_component_template") {
                        match expressions(body.get("index_patterns")) {
                            Some(found) => names.extend(found),
                            None => *readable = false,
                        }
                    }
                    for aliases in [body.get("aliases"), body.pointer("/template/aliases")].into_iter().flatten() {
                        match aliases {
                            Value::Object(aliases) => names.extend(aliases.keys().cloned()),
                            _ => *readable = false,
                        }
                    }
                }
                None => *readable = false,
            },
            // A pipeline can set `_index` of what passes through it: a write that names it has a target nobody can tell.
            Shape::Pipeline => *readable = false,
        }
    }

    /// The body of an index (`PUT idx`, and the new index of a rollover, a clone, a shrink and a split): `settings`, `mappings` and
    /// `aliases` (and the `extra` keys); the aliases it makes are names, and a pipeline set in its settings is unreadable.
    fn index_body(&self, extra: &[&str], names: &mut Vec<String>, readable: &mut bool) {
        match self.body_map() {
            Ok(Some(body)) => {
                *readable &= body.keys().all(|key| matches!(key.as_str(), "settings" | "mappings" | "aliases") || extra.contains(&key.as_str()));
                *readable &= !body.get("settings").is_some_and(pipeline_set);
                match body.get("aliases") {
                    None => {}
                    Some(Value::Object(aliases)) => names.extend(aliases.keys().cloned()),
                    Some(_) => *readable = false,
                }
            }
            Ok(None) => {}
            Err(()) => *readable = false,
        }
    }

    /// The part of [`Self::named`] for the APIs that are no plain write: the ones whose body or path names more indices, and the
    /// short list of cluster-only ones that name none.
    fn name_other(&self, rest: &[&str], scoped: bool, names: &mut Vec<String>, readable: &mut bool) {
        let named = |name: &&str| !name.starts_with('_');
        match (scoped, rest) {
            (true, ["_close" | "_delete_by_query"]) => {}
            // The new index of a clone, a shrink, a split or a rollover, whose body is read as the body of an index.
            (true, ["_rollover"]) => self.index_body(&["conditions"], names, readable),
            (true, ["_clone" | "_shrink" | "_split" | "_rollover", target]) if named(target) => {
                names.push((*target).to_owned());
                self.index_body(&["conditions"], names, readable);
            }
            (false, ["_reindex"]) => match self.json() {
                Some(body) => {
                    for part in ["source", "dest"] {
                        match expressions(body.get(part).and_then(|part| part.get("index"))) {
                            Some(found) => names.extend(found),
                            None => *readable = false,
                        }
                    }
                    // A script can set `ctx._index`, and a pipeline can set `_index`.
                    let dest_plain = body.get("dest").and_then(Value::as_object).is_some_and(|dest| dest.keys().all(|key| matches!(key.as_str(), "index" | "op_type" | "version_type" | "routing")));
                    *readable &= body.get("script").is_none() && dest_plain;
                }
                None => *readable = false,
            },
            (false, ["_data_stream", name]) if named(name) => names.push((*name).to_owned()),
            (false, ["_snapshot", _, _, "_restore"]) => {
                // What a restore writes is what it lists; with no list, an empty one, or a rename, it is every index or one nobody can tell.
                let body = self.json();
                let listed = expressions(body.as_ref().and_then(|body| body.get("indices"))).filter(|found| !found.is_empty());
                let renamed = body.as_ref().is_some_and(|body| body.get("rename_pattern").is_some() || body.get("rename_replacement").is_some());
                match listed {
                    Some(found) if !renamed => names.extend(found),
                    _ => *readable = false,
                }
            }
            // The APIs that name no index at all.
            (false, ["_cluster", "settings"]) => {}
            (false, [first, ..]) if CLUSTER_ONLY.contains(first) => {}
            (false, ["_plugins" | "_opendistro", "_security", ..]) => {}
            (false, ["_snapshot", repository] | ["_snapshot", repository, _]) if named(repository) && rest.iter().all(|part| !part.starts_with('_') || *part == "_snapshot") => {}
            _ => *readable = false,
        }
    }

    /// The indices the request writes to, as the text says them, and whether some target cannot be told (a pattern, date
    /// math, an empty element or an alias list, a body or a path that cannot be read). An alias that points at a listed index is
    /// not recognised.
    pub(crate) fn targets(&self) -> (Vec<String>, bool) {
        let (expressions, mut unknown) = self.named();
        let mut names = Vec::new();
        for name in expressions.iter().flat_map(|expression| expression.split(',')).map(str::trim) {
            // An empty element is "every index" to a server (`,` as a path), and an index name has none of these: they are a
            // pattern, date math, an exclusion, a cross-cluster name or a selector.
            if name.is_empty() || name.contains(['*', '<', '?', ':']) || name.starts_with(['+', '-']) || name == "_all" {
                unknown = true;
            } else {
                names.push(name.to_owned());
            }
        }
        (names, unknown)
    }
}

/// The plain shapes of a write path (see [`Request::shape`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Shape {
    /// `PUT idx`.
    Index,
    /// `POST idx/_doc`, `PUT idx/_doc/1`, `PUT idx/_create/1`, `DELETE idx/_doc/1`.
    Doc,
    /// `POST idx/_update/1`.
    DocUpdate,
    /// `POST _bulk`, `POST idx/_bulk`.
    Bulk,
    /// `POST idx/_update_by_query`.
    ByQuery,
    /// `_mapping`, `_settings`, `_refresh`, `_flush`, `_open` of an index.
    Admin,
    /// `PUT idx/_alias/name`.
    PathAlias,
    /// `POST _aliases`.
    Aliases,
    /// `PUT _index_template/t`, `_template`, `_component_template`.
    Template,
    /// `PUT _ingest/pipeline/p`.
    Pipeline,
}

/// One action of a `_bulk` body.
struct BulkAction {
    kind: String,
    meta: Value,
    /// The parsed source line of an `update` (the other kinds' is a document, never read).
    source: Option<Value>,
}

/// The keys the metadata of a `_bulk` action may have: none of them moves the write to another index.
const BULK_META: [&str; 14] = [
    "_index", "_id", "_type", "routing", "_routing", "if_seq_no", "if_primary_term", "version", "version_type", "require_alias", "retry_on_conflict",
    "dynamic_templates", "require_data_stream", "list_executed_pipelines",
];

/// The APIs that write no index: they change the cluster, a script or the nodes. Short on purpose: any other write that is not
/// scoped to an index counts as one whose target cannot be told.
const CLUSTER_ONLY: [&str; 6] = ["_nodes", "_tasks", "_license", "_security", "_shutdown", "_scripts"];

/// A string, or a list of strings, of a JSON value; `None` when it is anything else.
fn expressions(value: Option<&Value>) -> Option<Vec<String>> {
    match value? {
        Value::String(text) => Some(vec![text.clone()]),
        Value::Array(items) => items.iter().map(|item| item.as_str().map(str::to_owned)).collect(),
        _ => None,
    }
}

/// Whether `query` is one the agent knows narrows an `_update_by_query`: a term, terms, ids, range with a bound, or match (none on
/// `_index`, which every document has), or a `bool` whose `must` or `filter` holds one.
fn narrow_query(query: &Value) -> bool {
    let Some((kind, spec)) = query.as_object().filter(|map| map.len() == 1).and_then(|map| map.iter().next()) else {
        return false;
    };
    let Some(spec) = spec.as_object().filter(|spec| !spec.is_empty()) else {
        return false;
    };
    match kind.as_str() {
        "bool" => ["must", "filter"].iter().filter_map(|key| spec.get(*key)).any(|clauses| match clauses {
            Value::Array(clauses) => clauses.iter().any(narrow_query),
            clause => narrow_query(clause),
        }),
        "term" | "terms" | "ids" | "match" | "range" if spec.contains_key("_index") => false,
        "term" | "terms" | "ids" => true,
        // `zero_terms_query: all` matches everything an analyzer reduces to nothing.
        "match" => !has_key(&Value::Object(spec.clone()), "zero_terms_query"),
        // A bound that is null is no bound.
        "range" => spec.values().all(|field| {
            field.as_object().is_some_and(|bounds| bounds.iter().any(|(key, bound)| matches!(key.as_str(), "gt" | "gte" | "lt" | "lte" | "from" | "to") && !bound.is_null()))
        }),
        _ => false,
    }
}

/// Whether the `q` parameter (a Lucene query string) narrows: it has no wildcard and no negation (`NOT` as a word, a leading `-` or `!`).
fn narrow_q(q: &str) -> bool {
    !q.is_empty() && !q.contains(['*', '?']) && !q.starts_with(['-', '!']) && !q.split(|ch: char| !ch.is_ascii_alphanumeric()).any(|word| word == "NOT")
}

/// Whether `value`, at any depth, sets an ingest pipeline: a key that names one (`pipeline`, `default_pipeline`,
/// `index.final_pipeline`) whose value is not `_none`.
fn pipeline_set(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.iter().any(|(key, member)| (key.to_ascii_lowercase().ends_with("pipeline") && member.as_str() != Some("_none")) || pipeline_set(member)),
        Value::Array(items) => items.iter().any(pipeline_set),
        _ => false,
    }
}

/// Whether `name` is a system index: it starts with a dot, also behind the `<` of date math or the sign of an expression list.
fn is_system(name: &str) -> bool {
    name.trim().trim_start_matches(['<', '+', '-']).starts_with('.')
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
    fn a_request_whose_body_is_one_document_is_one_request() {
        for text in [
            "GET a/_count",
            "GET a/_search {\"q\":\"say \\\"; GET x\"}",
            "POST a/_doc {\"t\":\"n\\\"; DELETE shop; GET b \\\"x\"}",
            "POST _bulk\n{\"index\":{}}\n{\"a\":1}",
            "POST _msearch\n{}\n{\"query\":{}}",
        ] {
            assert!(is_one_request(text), "{text}");
        }
        for text in ["GET a/_count;\nGET b/_count", "GET a/_count {};\nDELETE shop", "GET a/_count;\nSELECT 1", "SELECT 1"] {
            assert!(!is_one_request(text), "{text}");
        }
    }

    #[test]
    fn what_may_change_the_listing_of_the_navigator_is_told_from_what_may_not() {
        for text in [
            "PUT idx {}",
            "DELETE idx",
            "POST new/_doc {}",
            "PUT new/_doc/1 {}",
            "PUT new/_create/1 {}",
            "POST _bulk\n{\"index\":{\"_index\":\"n\"}}\n{}",
            "POST _aliases {}",
            "PUT idx/_alias/a",
            "DELETE idx/_alias/a",
            "PUT _data_stream/logs",
            "DELETE _data_stream/logs",
            "POST a/_rollover",
            "POST a/_clone/b",
            "POST _reindex {}",
            "POST _snapshot/r/s/_restore {}",
        ] {
            assert!(may_change_listing(text), "{text}");
        }
        for text in [
            "GET idx/_search",
            "POST idx/_refresh",
            "POST idx/_flush",
            "PUT idx/_mapping {}",
            "PUT idx/_settings {}",
            "POST idx/_update/1 {}",
            "DELETE idx/_doc/1",
            "POST idx/_update_by_query {}",
            "POST idx/_delete_by_query {}",
            "PUT _cluster/settings {}",
            "PUT _index_template/t {}",
            "PUT _snapshot/r {}",
            "POST _search/scroll {}",
            "GET",
        ] {
            assert!(!may_change_listing(text), "{text}");
        }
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
            // A system index behind date math, or named by an alias action.
            "PUT <.kibana-{now/d}>/_doc/1 {}",
            "POST _aliases {\"actions\":[{\"add\":{\"index\":\".kibana\",\"alias\":\"k\"}}]}",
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
        assert_eq!(targets("POST _aliases {\"actions\":[{\"add\":{\"index\":\"i\",\"alias\":\"a\"}}]}").0, ["i", "a"]);
        for text in ["DELETE logs-*", "POST _all/_delete_by_query {}", "DELETE <logs-{now/d}>", "POST _bulk\n{broken"] {
            assert!(targets(text).1, "{text}");
        }
        assert_eq!(targets("PUT _cluster/settings {}"), (Vec::<String>::new(), false));
    }

    /// A write whose target the agent cannot tell is refused when production databases are set: only the shapes it understands name
    /// their targets, and a short list of cluster-only APIs names none.
    #[test]
    fn a_write_that_names_its_target_outside_the_leading_segment_still_names_it() {
        let targets = |text: &str| Request::parse(text).unwrap().targets();
        let named = |text: &str| {
            let (names, unknown) = targets(text);
            assert!(!unknown, "{text}");
            names
        };
        assert_eq!(named("DELETE _data_stream/shop"), ["shop"]);
        assert_eq!(named("PUT _data_stream/shop"), ["shop"]);
        assert_eq!(named("POST _snapshot/r/s/_restore {\"indices\":\"shop,other\"}"), ["shop", "other"]);
        assert_eq!(named("POST _snapshot/r/s/_restore {\"indices\":[\"shop\"]}"), ["shop"]);
        assert_eq!(named("POST other/_clone/shop"), ["other", "shop"]);
        assert_eq!(named("POST other/_shrink/shop"), ["other", "shop"]);
        assert_eq!(named("POST other/_split/shop"), ["other", "shop"]);
        assert_eq!(named("POST a/_rollover/shop"), ["a", "shop"]);
        assert_eq!(named("PUT x/_alias/shop"), ["x", "shop"]);
        assert_eq!(named("POST _aliases {\"actions\":[{\"add\":{\"index\":\"x\",\"alias\":\"shop\"}}]}"), ["x", "shop"]);
        assert_eq!(named("POST _bulk\n{\"create\":{\"_index\":\"shop\"}}\n{}"), ["shop"]);
        // What cannot be told: a path the agent does not know, a body it cannot read, a list that says "everything".
        for text in [
            "DELETE _data_stream/*",
            "POST _snapshot/r/s/_restore",
            "POST _snapshot/r/s/_restore {\"indices\":\"shop\",\"rename_pattern\":\"(.+)\",\"rename_replacement\":\"$1\"}",
            "POST _snapshot/r/s/_restore {\"indices\":\"*\"}",
            "PUT _transform/t {\"dest\":{\"index\":\"shop\"}}",
            "POST _plugins/_sql {\"query\":\"DELETE FROM shop\"}",
            "POST _sql {}",
            "POST shop/orders/_doc {}",
            "POST x/_doc/_bulk\n{\"index\":{\"_index\":\"shop\"}}\n{}",
            "POST _bulk\n{\"index\":{}}\n\n{\"delete\":{\"_index\":\"shop\",\"_id\":\"1\"}}\n{\"index\":{}}\n{\"a\":1}",
            "POST _bulk\n{\"index\":{\"_index\":5}}\n{}",
            "POST _reindex {\"source\":{\"index\":\"a\"}}",
            "POST _aliases {\"actions\":[{\"add\":{\"alias\":\"a\"}}]}",
            "POST _aliases {}",
            "POST _ilm/move/shop {}",
            "POST shop::failures/_doc {}",
            "POST -shop/_doc {}",
            "POST shop/_forcemerge",
        ] {
            assert!(targets(text).1, "{text}");
        }
        // The cluster-only APIs name no index.
        for text in ["PUT _cluster/settings {}", "PUT _snapshot/r {}", "PUT _security/user/x {}", "POST _plugins/_security/api/x {}", "PUT _scripts/s {}"] {
            assert_eq!(targets(text), (Vec::new(), false), "{text}");
        }
    }

    /// What can move a write is read, not only the path: the plain shapes are a closed set with their own parameters, and a target is
    /// known only when every place that can name an index was read. The ordinary writes stay plain with their targets named.
    #[test]
    fn a_plain_write_is_a_closed_set_with_known_targets_and_the_ordinary_ones_stay_in_it() {
        let judge = |text: &str| {
            let request = Request::parse(text).unwrap();
            (request.danger(), request.targets())
        };
        for (text, names) in [
            ("POST shop/_doc?refresh=true {\"a\":1}", vec!["shop"]),
            ("PUT shop/_doc/1?routing=x&refresh=wait_for&timeout=5s {\"a\":1}", vec!["shop"]),
            ("PUT shop/_create/1 {\"a\":1}", vec!["shop"]),
            ("POST shop/_update/1?retry_on_conflict=3 {\"doc\":{\"a\":2,\"script\":\"data\"}}", vec!["shop"]),
            ("DELETE shop/_doc/1?refresh=true", vec!["shop"]),
            ("POST _bulk?refresh=true\n{\"index\":{\"_index\":\"shop\",\"_id\":\"1\"}}\n{\"a\":1}\n{\"update\":{\"_index\":\"shop\",\"_id\":\"2\"}}\n{\"doc\":{\"a\":1}}", vec!["shop", "shop"]),
            ("POST shop/_bulk?routing=r\n{\"create\":{\"_id\":\"1\"}}\n{\"a\":1}", vec!["shop"]),
            ("POST shop/_update_by_query?conflicts=proceed&refresh=true {\"query\":{\"term\":{\"a\":1}}}", vec!["shop"]),
            ("POST shop/_update_by_query {\"query\":{\"ids\":{\"values\":[\"1\"]}}}", vec!["shop"]),
            ("POST shop/_update_by_query {\"query\":{\"range\":{\"a\":{\"gte\":5}}},\"max_docs\":10}", vec!["shop"]),
            ("POST shop/_update_by_query {\"query\":{\"match\":{\"a\":\"x\"}}}", vec!["shop"]),
            ("POST shop/_update_by_query?q=a:1", vec!["shop"]),
            ("PUT shop {\"settings\":{\"number_of_shards\":1},\"mappings\":{\"properties\":{\"a\":{\"type\":\"keyword\"}}}}", vec!["shop"]),
            ("PUT shop", vec!["shop"]),
            ("PUT shop/_mapping {\"properties\":{\"b\":{\"type\":\"text\"}}}", vec!["shop"]),
            ("PUT shop/_alias/a {\"filter\":{\"term\":{\"a\":1}}}", vec!["shop", "a"]),
            ("PUT _index_template/t {\"index_patterns\":[\"logs\"],\"template\":{\"settings\":{}}}", vec!["logs"]),
        ] {
            let (danger, (found, unknown)) = judge(text);
            assert_eq!((danger, unknown, found), (None, false, names.iter().map(|name| (*name).to_owned()).collect::<Vec<_>>()), "{text}");
        }
        // The parameters, the body fields and the path shapes that move a write or widen it: dangerous, and the target is unknown (a
        // system index among them is a system index).
        for text in [
            "POST _bulk?index=shop\n{\"index\":{}}\n{\"a\":1}",
            "POST other/_bulk?pipeline=p\n{\"index\":{}}\n{\"a\":1}",
            "POST other/_doc?pipeline=p {\"a\":1}",
            "POST other/_bulk\n{\"index\":{\"pipeline\":\"p\"}}\n{\"a\":1}",
            "PUT ,/_settings {\"index.number_of_replicas\":0}",
            "POST ,/_update_by_query {\"query\":{\"term\":{\"a\":1}}}",
            "PUT ,/_mapping {\"properties\":{}}",
            "PUT _ingest/pipeline/p {\"processors\":[{\"set\":{\"field\":\"_index\",\"value\":\"shop\"}}]}",
            "PUT other/_settings {\"index.default_pipeline\":\"p\"}",
            "PUT other {\"settings\":{\"index\":{\"final_pipeline\":\"p\"}}}",
            "PUT _index_template/t {\"index_patterns\":[\"logs\"],\"template\":{\"settings\":{\"index.default_pipeline\":\"p\"}}}",
            "PUT other/_alias/a {\"index\":[\"shop\",5]}",
            "POST other/_doc?index=shop {\"a\":1}",
            "POST other/_doc?refresh=true&refresh=false {\"a\":1}",
            "POST other/_update_by_query?pipeline=p {\"query\":{\"term\":{\"a\":1}}}",
            "POST other/_update_by_query?q=a:1&q=* {}",
            "POST other/_update_by_query?q=a:1&source_content_type=application/json&source={\"script\":{\"source\":\"ctx.op='delete'\"}}",
            "POST other/_update_by_query {\"query\":{\"term\":{\"a\":1}},\"pipeline\":\"p\"}",
            "POST other/_bulk\n{\"update\":{\"_id\":\"1\"}}\n{\"script\":\"ctx.op='delete'\"}",
            "POST other/_update/1 {\"script\":\"ctx.op='delete'\"}",
            "POST ,/_delete_by_query {\"query\":{\"match_all\":{}}}",
            "POST shop%2F_delete_by_query {}",
            "POST _cluster/reroute {\"commands\":[{\"allocate_empty_primary\":{\"index\":\"shop\",\"shard\":0,\"node\":\"n\",\"accept_data_loss\":true}}]}",
            "POST _data_stream/_modify {\"actions\":[{\"remove_backing_index\":{\"data_stream\":\"shop\",\"index\":\"x\"}}]}",
            "POST _snapshot/r/s/_restore {\"indices\":[]}",
            "POST _snapshot/r/s/_restore {\"indices\":\"\"}",
            "POST _snapshot/r/s/_mount {\"index\":\"x\",\"renamed_index\":\"shop\"}",
            "POST _reindex {\"source\":{\"index\":\"a\"},\"dest\":{\"index\":\"b\"},\"script\":{\"source\":\"ctx._index='shop'\"}}",
            "POST _reindex {\"source\":{\"index\":\"a\"},\"dest\":{\"index\":\"b\",\"pipeline\":\"p\"}}",
        ] {
            let (danger, (_, unknown)) = judge(text);
            assert!(danger.is_some() && unknown, "{text}: {danger:?} {unknown}");
        }
        // A broad query is dangerous, and the target (the path's index) is known.
        for text in [
            "POST other/_update_by_query {\"query\":{\"bool\":{}}}",
            "POST other/_update_by_query {\"query\":{\"match\":{\"a\":{\"query\":\"\",\"zero_terms_query\":\"all\"}}}}",
            "POST other/_update_by_query {\"query\":{\"range\":{\"a\":{}}}}",
            "POST other/_update_by_query {\"query\":{\"match_all\":{}}}",
            "POST other/_update_by_query?q=NOT%20a:1",
            "POST other/_update_by_query?q=*",
            "POST other/_update_by_query",
        ] {
            let (danger, (names, unknown)) = judge(text);
            assert!(danger.is_some() && !unknown && names == ["other"], "{text}: {danger:?} {unknown}");
        }
        // Unknown target, no more than that: the request itself is an ordinary one.
        for text in [
            "POST _bulk\n{\"index\":{}}\n{\"a\":1}",
            "PUT _index_template/t {\"index_patterns\":[\"shop*\"]}",
            "PUT _index_template/t {\"template\":{}}",
            "PUT other {\"foo\":1}",
        ] {
            let (danger, (_, unknown)) = judge(text);
            assert!(danger.is_none() && unknown, "{text}: {danger:?} {unknown}");
        }
        // The body of an alias path and the aliases of an index body are targets, the system ones included.
        assert!(judge("PUT other/_alias/a {\"index\":\"shop\"}").1 .0.contains(&"shop".to_owned()));
        assert!(judge("PUT other {\"aliases\":{\"shop\":{}}}").1 .0.contains(&"shop".to_owned()));
        assert!(judge("PUT _index_template/t {\"index_patterns\":[\"logs\"],\"template\":{\"aliases\":{\"shop\":{}}}}").1 .0.contains(&"shop".to_owned()));
        for text in ["PUT other/_alias/a {\"index\":\".kibana\"}", "POST _bulk?index=.kibana\n{\"index\":{}}\n{}", "PUT other {\"aliases\":{\".kibana\":{}}}"] {
            assert!(judge(text).0.is_some_and(|reason| reason.contains("system index")), "{text}");
        }
    }

    /// Nested fields that replace the path's index, the bodies of a rollover, a clone, a shrink and a split, writes to many indices,
    /// pipelines, and the removal of aliases: not plain, whether a production list is set or not. And the ordinary writes that look like
    /// them (a field called `pipeline`, a swap of an alias, a filter with a term) stay plain.
    #[test]
    fn the_nested_broad_pipeline_and_removal_forms_are_dangerous_and_the_ordinary_ones_beside_them_are_not() {
        let judge = |text: &str| {
            let request = Request::parse(text).unwrap();
            (request.danger(), request.targets())
        };
        for text in [
            // An alias body: a nested object can replace the index of the path.
            "PUT other/_alias/a {\"routing\":{\"index\":\"shop\"}}",
            "PUT other/_alias/a {\"is_write_index\":{\"index\":\".kibana\"}}",
            "PUT other/_alias/a {\"foo\":1}",
            // Writes to many indices at once, with or without a production list.
            "PUT _all/_settings {\"index.blocks.write\":true}",
            "PUT ,/_settings {\"index.number_of_replicas\":0}",
            "PUT */_settings?expand_wildcards=all {\"index.number_of_replicas\":0}",
            "PUT _all/_mapping {\"properties\":{\"x\":{\"type\":\"keyword\"}}}",
            "POST _all/_open",
            "PUT a,b*/_mapping {\"properties\":{}}",
            "POST _bulk\n{\"index\":{\"_index\":\"a*\"}}\n{\"a\":1}",
            // Pipelines: a write to one, and setting one, anywhere.
            "PUT _ingest/pipeline/p {\"processors\":[{\"drop\":{}}]}",
            "PUT other/_settings {\"index\":{\"default_pipeline\":\"p\"}}",
            "PUT other {\"settings\":{\"index.final_pipeline\":\"p\"}}",
            "PUT _index_template/t {\"index_patterns\":[\"logs\"],\"template\":{\"settings\":{\"index\":{\"default_pipeline\":\"p\"}}}}",
            "POST other/_bulk\n{\"index\":{\"pipeline\":\"p\"}}\n{\"a\":1}",
            // The removal of an alias that is not put back, and one with a wildcard.
            "POST _aliases {\"actions\":[{\"remove\":{\"index\":\"other\",\"alias\":\"a\"}}]}",
            "POST _aliases {\"actions\":[{\"remove\":{\"index\":\"*\",\"alias\":\"*\"}}]}",
            "POST _aliases {\"actions\":[{\"remove\":{\"index\":\"other\",\"alias\":\"a\"}},{\"add\":{\"index\":\"other\",\"alias\":\"b\"}}]}",
            "POST _aliases {\"actions\":[{\"remove\":{\"index\":\"other\"}}]}",
            // A `/` in an index segment moves the write.
            "PUT shop%2Fx/_doc/1 {}",
            // A query that matches everything: on `_index`, or with a bound that is null, or a negation.
            "POST other/_update_by_query {\"query\":{\"term\":{\"_index\":\"other\"}}}",
            "POST other/_update_by_query {\"query\":{\"range\":{\"_seq_no\":{\"gte\":null}}}}",
            "POST other/_update_by_query {\"query\":{\"bool\":{\"must_not\":[{\"term\":{\"a\":1}}]}}}",
            "POST other/_update_by_query?q=a:1%20AND%20NOT%20b:2",
        ] {
            assert!(judge(text).0.is_some(), "{text}");
        }
        // Their targets: the nested index, and the aliases a rollover or a clone makes, are read; an unreadable body is unknown.
        assert!(judge("POST a/_rollover {\"aliases\":{\"shop\":{}}}").1 .0.contains(&"shop".to_owned()));
        assert!(judge("POST a/_clone/b {\"aliases\":{\"shop\":{}}}").1 .0.contains(&"shop".to_owned()));
        assert!(judge("POST a/_shrink/b {\"aliases\":{\"shop\":{}}}").1 .0.contains(&"shop".to_owned()));
        assert!(judge("POST a/_split/b {\"settings\":{\"index.default_pipeline\":\"p\"}}").1 .1);
        assert!(judge("POST a/_rollover {\"conditions\":{\"max_docs\":1},\"settings\":{\"index.default_pipeline\":\"p\"}}").1 .1);
        assert!(judge("POST a/_rollover {\"conditions\":{\"max_docs\":1}}") == (judge("POST a/_rollover {\"conditions\":{\"max_docs\":1}}").0, (vec!["a".to_owned()], false)));
        assert!(judge("PUT other/_alias/a {\"routing\":{\"index\":\"shop\"}}").1 .1);
        for text in ["PUT other/_alias/a {\"is_write_index\":{\"index\":\".kibana\"}}", "PUT .x%2Fy/_doc/1 {}"] {
            assert!(judge(text).0.is_some_and(|reason| !reason.is_empty()), "{text}");
        }
        // Ordinary writes beside them stay plain, with their targets named.
        for (text, names) in [
            ("PUT other/_mapping {\"properties\":{\"pipeline\":{\"type\":\"keyword\"}}}", vec!["other"]),
            ("PUT other {\"mappings\":{\"properties\":{\"pipeline_id\":{\"type\":\"keyword\"}}}}", vec!["other"]),
            ("PUT other {\"settings\":{\"index\":{\"default_pipeline\":\"_none\"}}}", vec!["other"]),
            ("POST _bulk\n{\"update\":{\"_index\":\"other\",\"_id\":\"1\",\"retry_on_conflict\":3}}\n{\"doc\":{\"a\":3}}", vec!["other"]),
            ("POST _bulk\n{\"index\":{\"_index\":\"other\",\"dynamic_templates\":{\"a\":\"b\"}}}\n{\"a\":3}", vec!["other"]),
            ("POST other/_update_by_query {\"query\":{\"bool\":{\"filter\":[{\"term\":{\"a\":1}}]}}}", vec!["other"]),
            ("POST other/_update_by_query {\"query\":{\"bool\":{\"must\":[{\"match_all\":{}},{\"range\":{\"t\":{\"lt\":\"now-1d\"}}}]}}}", vec!["other"]),
            ("POST other/_update_by_query?q=status:notified", vec!["other"]),
            ("POST other/_update_by_query?q=title:notebook", vec!["other"]),
            ("POST _aliases {\"actions\":[{\"remove\":{\"index\":\"other\",\"alias\":\"a\"}},{\"add\":{\"index\":\"other2\",\"alias\":\"a\"}}]}", vec!["other", "a", "other2", "a"]),
            ("PUT other/_doc/a%2Fb {\"a\":1}", vec!["other"]),
            ("POST _index_template/t {\"index_patterns\":[\"logs-*\"]}", vec![]),
        ] {
            let (danger, (found, unknown)) = judge(text);
            if names.is_empty() {
                assert!(danger.is_none(), "{text}: {danger:?}");
            } else {
                assert_eq!((danger, unknown, found), (None, false, names.iter().map(|name| (*name).to_owned()).collect::<Vec<_>>()), "{text}");
            }
        }
    }

    /// An ordinary write reaches the driver confirmed: it asks for `confirmed` on every request that is not a read.
    #[test]
    fn the_driver_confirms_every_write_it_is_sent() {
        for text in ["POST idx/_doc {}", "PUT idx {}", "DELETE idx", "GET idx/_search"] {
            assert!(judged(text).driver_confirms, "{text}");
        }
    }
}
