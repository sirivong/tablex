//! `query_history`, `list_snippets` and `get_snippet`: the user's own stores, read through the
//! [`HistoryReader`] and [`SnippetReader`] the front end gave the layer. Nothing here touches a
//! database server. What comes back is scrubbed of secrets once more (the app hides password
//! literals when it writes the history; a row an older build wrote may not have had that), cleaned
//! of control characters and cut.

use super::*;
use crate::history_mask::mask_statement;
use crate::stores::{self, DashboardRecord, HistoryQuery, HistoryScope, SnippetRecord};

const DEFAULT_RUNS: usize = 20;
const MAX_RUNS: usize = 100;
/// Bytes of one statement a run shows.
const STATEMENT_BYTES: usize = 4000;
const DEFAULT_SNIPPETS: usize = 50;
const MAX_SNIPPETS: usize = 200;
/// Characters of the first line of a body a listing shows.
const PREVIEW_CHARS: usize = 100;
const DEFAULT_DASHBOARDS: usize = 50;
const MAX_DASHBOARDS: usize = 200;
const KINDS: [&str; 4] = ["query", "data_change", "schema_change", "redis_command"];

impl ToolLayer {
    pub(super) fn query_history(
        &self,
        request: QueryHistoryRequest,
        cancel: &CancelToken,
        trace: &mut Trace,
    ) -> Result<QueryHistoryResult, AgentError> {
        Self::check_not_cancelled(cancel)?;
        let Some(store) = &self.history else {
            return Err(AgentError::Unsupported("this front end has no query history to read".into()));
        };
        let limit = request.limit.unwrap_or(DEFAULT_RUNS);
        if limit == 0 || limit > MAX_RUNS {
            return Err(AgentError::invalid(format!("`limit` is from 1 to {MAX_RUNS}")));
        }
        let time = |name: &str, text: &Option<String>| -> Result<Option<f64>, AgentError> {
            text.as_deref()
                .map(|text| {
                    stores::parse_time(text).ok_or_else(|| {
                        AgentError::invalid(format!("`{name}` is a UTC date or time such as `2026-12-01` or `2026-12-01T09:30:00Z`"))
                    })
                })
                .transpose()
        };
        let (since, until) = (time("since", &request.since)?, time("until", &request.until)?);
        let failed = match request.status.as_deref() {
            None => None,
            Some("ok") => Some(false),
            Some("failed") => Some(true),
            Some(_) => return Err(AgentError::invalid("`status` is `ok` or `failed`")),
        };
        if let Some(kind) = &request.kind {
            if !KINDS.contains(&kind.as_str()) {
                return Err(AgentError::invalid(format!("`kind` is one of {}", KINDS.join(", "))));
            }
        }
        Self::check_database(request.database.as_deref())?;
        // The connections whose runs may be shown: the one asked for (it needs `read`), or every one with `read`.
        let infos: Vec<ConnectionInfo> = match &request.connection_id {
            Some(id) => vec![self.authorize(ToolName::QueryHistory, id)?.0],
            None => self
                .catalog
                .list()
                .into_iter()
                .filter(|info| info.unavailable.is_none() && info.effective_access() >= AgentAccess::Read)
                .collect(),
        };
        let mut scopes = Vec::new();
        for info in &infos {
            // A connection limited to some databases shows the runs of those only.
            let databases = match (&info.allowed_databases, &request.database) {
                (Some(_), Some(database)) if request.connection_id.is_some() => {
                    Self::check_allowed_database(info, database)?;
                    vec![database.clone()]
                }
                (Some(allowed), Some(database)) if allowed.contains(database) => vec![database.clone()],
                (Some(_), Some(_)) => continue,
                (Some(allowed), None) => allowed.clone(),
                (None, Some(database)) => vec![database.clone()],
                (None, None) => Vec::new(),
            };
            // The store may spell the id in the other case (see `ConnectionCatalog::canonical_id`).
            let mut spellings = vec![info.id.clone(), info.id.to_uppercase(), info.id.to_lowercase()];
            spellings.sort();
            spellings.dedup();
            scopes.extend(spellings.into_iter().map(|connection_id| HistoryScope { connection_id, databases: databases.clone() }));
        }
        let text = request.text.clone().unwrap_or_default();
        trace.statement = Some(clean(&text, 200));
        if scopes.is_empty() {
            return Ok(QueryHistoryResult {
                runs: Vec::new(),
                count: 0,
                truncated: false,
                note: Some("no connection allows the agent access `read`, so there is no history to show".into()),
            });
        }
        // One more than asked for: that it came says there are more.
        let found = store.search(&HistoryQuery { text, scopes, kind: request.kind.clone(), failed, since, until, limit: limit + 1 })?;
        let truncated = found.len() > limit;
        let masks = Masks::new(&[]);
        let known = self.catalog.list();
        let scrub = |text: &str, max_bytes: usize| -> String {
            let text = clean_multiline(&masks.redact(&mask_statement(text)));
            truncate_text(&text, max_bytes).unwrap_or(text)
        };
        let runs: Vec<HistoryRun> = found
            .into_iter()
            .take(limit)
            .map(|run| {
                let info = known.iter().find(|info| info.id.eq_ignore_ascii_case(&run.connection_id));
                HistoryRun {
                    connection_id: info.map_or_else(|| run.connection_id.clone(), |info| info.id.clone()),
                    connection_name: info.map(|info| info.name.clone()).or(run.connection_name).map(|name| clean_name(&name, MAX_NAME_CHARS)),
                    database: clean_name(&run.database, MAX_NAME_CHARS),
                    collection: Some(clean_name(&run.collection, MAX_NAME_CHARS)).filter(|name| !name.is_empty()),
                    statement: scrub(&run.statement, STATEMENT_BYTES),
                    at: stores::format_time(run.timestamp),
                    status: if run.failed { "failed" } else { "ok" }.to_owned(),
                    error: run.error.map(|error| clean(&masks.redact(&error), 500)).filter(|error| !error.is_empty()),
                    duration_ms: run.duration_ms,
                    result_count: run.result_count,
                    kind: run.kind,
                }
            })
            .collect();
        trace.rows = Some(runs.len() as u64);
        Ok(QueryHistoryResult { count: runs.len(), runs, truncated, note: None })
    }

    fn snippets(&self) -> Result<Vec<SnippetRecord>, AgentError> {
        let Some(store) = &self.snippets else {
            return Err(AgentError::Unsupported("this front end has no snippets to read".into()));
        };
        store.list()
    }

    pub(super) fn list_snippets(&self, request: ListSnippetsRequest, cancel: &CancelToken) -> Result<ListSnippetsResult, AgentError> {
        Self::check_not_cancelled(cancel)?;
        let limit = request.limit.unwrap_or(DEFAULT_SNIPPETS);
        if limit == 0 || limit > MAX_SNIPPETS {
            return Err(AgentError::invalid(format!("`limit` is from 1 to {MAX_SNIPPETS}")));
        }
        let words: Vec<String> = request.text.as_deref().unwrap_or_default().split_whitespace().map(str::to_lowercase).collect();
        let mut found: Vec<SnippetRecord> = self
            .snippets()?
            .into_iter()
            .filter(|snippet| {
                let hay = format!("{} {}", snippet.name, snippet.prefix).to_lowercase();
                words.iter().all(|word| hay.contains(word))
            })
            .collect();
        found.sort_by_cached_key(|snippet| (snippet.name.to_lowercase(), snippet.id.clone()));
        let truncated = found.len() > limit;
        let masks = Masks::new(&[]);
        let snippets: Vec<SnippetSummary> = found
            .into_iter()
            .take(limit)
            .map(|snippet| SnippetSummary {
                preview: clean(&masks.redact(&mask_statement(snippet.body.lines().find(|line| !line.trim().is_empty()).unwrap_or_default())), PREVIEW_CHARS),
                id: clean_name(&snippet.id, MAX_NAME_CHARS),
                name: clean_name(&snippet.name, MAX_NAME_CHARS),
                prefix: clean_name(&snippet.prefix, MAX_NAME_CHARS),
            })
            .collect();
        Ok(ListSnippetsResult { count: snippets.len(), snippets, truncated })
    }

    pub(super) fn get_snippet(&self, request: GetSnippetRequest, cancel: &CancelToken) -> Result<GetSnippetResult, AgentError> {
        Self::check_not_cancelled(cancel)?;
        let wanted = request.snippet.trim();
        if wanted.is_empty() {
            return Err(AgentError::invalid("`snippet` is the id or the prefix list_snippets shows"));
        }
        let all = self.snippets()?;
        let mut matches = all.iter().filter(|snippet| snippet.id == wanted);
        let snippet = match matches.next() {
            Some(snippet) => snippet,
            None => {
                let by_prefix: Vec<&SnippetRecord> = all.iter().filter(|snippet| snippet.prefix == wanted).collect();
                match by_prefix.as_slice() {
                    [only] => *only,
                    [] => return Err(AgentError::driver("describe.not_found", format!("no snippet has the id or prefix `{}`; list_snippets shows them", clean_name(wanted, MAX_NAME_CHARS)), false)),
                    several => {
                        return Err(AgentError::invalid(format!(
                            "{} snippets have the prefix `{}`: use the `id` of one ({})",
                            several.len(),
                            clean_name(wanted, MAX_NAME_CHARS),
                            several.iter().take(5).map(|snippet| clean_name(&snippet.id, MAX_NAME_CHARS)).collect::<Vec<_>>().join(", ")
                        )))
                    }
                }
            }
        };
        let masks = Masks::new(&[]);
        let body = clean_multiline(&masks.redact(&mask_statement(&snippet.body)));
        let cut = truncate_text(&body, self.limits.max_ddl_bytes);
        Ok(GetSnippetResult {
            id: clean_name(&snippet.id, MAX_NAME_CHARS),
            name: clean_name(&snippet.name, MAX_NAME_CHARS),
            prefix: clean_name(&snippet.prefix, MAX_NAME_CHARS),
            truncated: cut.is_some(),
            body: cut.unwrap_or(body),
        })
    }

    fn dashboards(&self) -> Result<Vec<DashboardRecord>, AgentError> {
        let Some(store) = &self.dashboards else {
            return Err(AgentError::Unsupported("this front end has no dashboards to read".into()));
        };
        store.list()
    }

    pub(super) fn list_dashboards(&self, request: ListDashboardsRequest, cancel: &CancelToken) -> Result<ListDashboardsResult, AgentError> {
        Self::check_not_cancelled(cancel)?;
        let limit = request.limit.unwrap_or(DEFAULT_DASHBOARDS);
        if limit == 0 || limit > MAX_DASHBOARDS {
            return Err(AgentError::invalid(format!("`limit` is from 1 to {MAX_DASHBOARDS}")));
        }
        let words: Vec<String> = request.text.as_deref().unwrap_or_default().split_whitespace().map(str::to_lowercase).collect();
        let mut found: Vec<DashboardRecord> = self
            .dashboards()?
            .into_iter()
            .filter(|dashboard| {
                let hay = format!("{} {}", dashboard.name, dashboard.project.as_deref().unwrap_or_default()).to_lowercase();
                words.iter().all(|word| hay.contains(word))
            })
            .collect();
        found.sort_by_cached_key(|dashboard| (dashboard.name.to_lowercase(), dashboard.id.clone()));
        let truncated = found.len() > limit;
        let dashboards: Vec<DashboardSummary> = found
            .into_iter()
            .take(limit)
            .map(|dashboard| DashboardSummary {
                id: clean_name(&dashboard.id, MAX_NAME_CHARS),
                name: clean_name(&dashboard.name, MAX_NAME_CHARS),
                project: dashboard.project.as_deref().map(|project| clean_name(project, MAX_NAME_CHARS)),
                widgets: dashboard.widgets.len(),
                filters: dashboard.filters.len(),
                refresh: dashboard.refresh.clone(),
            })
            .collect();
        Ok(ListDashboardsResult { count: dashboards.len(), dashboards, truncated })
    }

    pub(super) fn get_dashboard(&self, request: GetDashboardRequest, cancel: &CancelToken) -> Result<GetDashboardResult, AgentError> {
        Self::check_not_cancelled(cancel)?;
        let wanted = request.dashboard.trim();
        if wanted.is_empty() {
            return Err(AgentError::invalid("`dashboard` is the id or the name list_dashboards shows"));
        }
        let all = self.dashboards()?;
        let mut dashboard = match all.iter().find(|dashboard| dashboard.id == wanted) {
            Some(dashboard) => dashboard.clone(),
            None => {
                let by_name: Vec<&DashboardRecord> = all.iter().filter(|dashboard| dashboard.name == wanted).collect();
                match by_name.as_slice() {
                    [only] => (*only).clone(),
                    [] => return Err(AgentError::driver("describe.not_found", format!("no dashboard has the id or name `{}`; list_dashboards shows them", clean_name(wanted, MAX_NAME_CHARS)), false)),
                    several => {
                        return Err(AgentError::invalid(format!(
                            "{} dashboards are called `{}`: use the `id` of one ({})",
                            several.len(),
                            clean_name(wanted, MAX_NAME_CHARS),
                            several.iter().take(5).map(|dashboard| clean_name(&dashboard.id, MAX_NAME_CHARS)).collect::<Vec<_>>().join(", ")
                        )))
                    }
                }
            }
        };
        // The queries are the user's text: secrets in them are hidden as in a snippet, control characters dropped, and one is cut.
        let masks = Masks::new(&[]);
        for widget in &mut dashboard.widgets {
            let query = clean_multiline(&masks.redact(&mask_statement(&widget.query)));
            widget.query = truncate_text(&query, self.limits.max_ddl_bytes).unwrap_or(query);
            widget.title = clean_name(&widget.title, MAX_NAME_CHARS);
        }
        dashboard.name = clean_name(&dashboard.name, MAX_NAME_CHARS);
        Ok(GetDashboardResult { dashboard })
    }
}
