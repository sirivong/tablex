//! The user's own stores the server reads for `query_history`, `list_snippets`, `get_snippet`, `list_dashboards` and `get_dashboard`:
//! the app's query history (the `query_history` table of `tablex.db`, searched, never written) and
//! its `snippets.json`. Both are the app's files, in the app data dir; the layer decides which
//! connections' runs may be shown and scrubs what comes back.

use engine_agent::stores::{DashboardFilter, DashboardReader, DashboardRecord, DashboardWidget, HistoryQuery, HistoryReader, HistoryRecord, SnippetReader, SnippetRecord};
use engine_agent::AgentError;
use engine_storage::history::{self, HistoryFilter, Scope, StatusFilter};
use std::path::PathBuf;

/// The query history of the app, read through `engine_storage::history::search`.
#[derive(Debug, Clone, Copy, Default)]
pub struct StoredHistory;

impl HistoryReader for StoredHistory {
    fn search(&self, query: &HistoryQuery) -> Result<Vec<HistoryRecord>, AgentError> {
        let filter = HistoryFilter {
            text: query.text.clone(),
            scopes: query
                .scopes
                .iter()
                .map(|scope| Scope { conn_uuid: scope.connection_id.clone(), databases: scope.databases.clone() })
                .collect(),
            kind: query.kind.clone(),
            since: query.since,
            until: query.until,
            status: match query.failed {
                None => StatusFilter::Any,
                Some(true) => StatusFilter::Failed,
                Some(false) => StatusFilter::Ok,
            },
        };
        let limit = u32::try_from(query.limit).unwrap_or(u32::MAX);
        let entries = history::search(&filter, None, limit)
            .map_err(|error| AgentError::driver("history.unreadable", format!("the query history cannot be read: {error}"), false))?;
        Ok(entries
            .into_iter()
            .map(|entry| HistoryRecord {
                failed: entry.failed(),
                connection_id: entry.conn_uuid,
                connection_name: entry.conn_name,
                database: entry.database,
                collection: entry.collection,
                statement: entry.filter,
                timestamp: entry.timestamp,
                error: entry.error,
                duration_ms: entry.duration_ms.and_then(|ms| u64::try_from(ms).ok()),
                result_count: entry.result_count,
                kind: entry.kind,
            })
            .collect())
    }
}

/// The user's `snippets.json` (a Git project's snippet folders are not read).
#[derive(Debug, Clone, Default)]
pub struct StoredSnippets {
    path: Option<PathBuf>,
}

impl StoredSnippets {
    /// The file in the app data dir, where the app writes it.
    pub fn in_app_data_dir() -> Self {
        Self { path: engine_connect::platform::app_data_dir().map(|dir| dir.join("snippets.json")) }
    }
}

impl SnippetReader for StoredSnippets {
    fn list(&self) -> Result<Vec<SnippetRecord>, AgentError> {
        let Some(path) = &self.path else {
            return Ok(Vec::new());
        };
        let snippets = engine_storage::snippets::load(path).map_err(|error| AgentError::driver("snippets.unreadable", error.to_string(), false))?;
        Ok(snippets.into_iter().map(|snippet| SnippetRecord { id: snippet.id, name: snippet.name, prefix: snippet.prefix, body: snippet.body }).collect())
    }
}

/// The user's dashboards: the files of the app's data folder, and of each project the app has open (`projects.json`). Definitions
/// only; a file that cannot be read is left out (the app shows it as broken).
#[derive(Debug, Clone, Default)]
pub struct StoredDashboards {
    data_dir: Option<PathBuf>,
}

impl StoredDashboards {
    pub fn in_app_data_dir() -> Self {
        Self { data_dir: engine_connect::platform::app_data_dir() }
    }

    #[cfg(test)]
    pub fn in_dir(dir: PathBuf) -> Self {
        Self { data_dir: Some(dir) }
    }
}

fn record(id: String, project: Option<String>, dashboard: &engine_connect::dashboard::Dashboard) -> DashboardRecord {
    DashboardRecord {
        name: if dashboard.name.trim().is_empty() { id.clone() } else { dashboard.name.clone() },
        id,
        project,
        refresh: dashboard.every().as_str().to_owned(),
        newer_format: dashboard.read_only(),
        filters: dashboard
            .filters
            .iter()
            .map(|filter| DashboardFilter { name: filter.name.clone(), kind: filter.filter_kind().as_str().to_owned(), default: filter.default.clone(), choices: filter.choices.clone() })
            .collect(),
        widgets: dashboard
            .widgets
            .iter()
            .map(|widget| DashboardWidget {
                id: widget.id.clone(),
                title: widget.title.clone(),
                connection: widget.connection.clone(),
                database: widget.database.clone(),
                query: widget.query.clone(),
                view: widget.view_kind().as_str().to_owned(),
                limit: widget.row_limit(),
                refresh: widget.refresh.clone(),
                x: widget.columns.x.clone(),
                y: widget.columns.y.clone(),
                group: widget.columns.group.clone(),
                value: widget.columns.value.clone(),
                aggregate: widget.columns.aggregate.clone(),
                column: widget.layout.x,
                row: widget.layout.y,
                width: widget.layout.w,
                height: widget.layout.h,
            })
            .collect(),
    }
}

impl DashboardReader for StoredDashboards {
    fn list(&self) -> Result<Vec<DashboardRecord>, AgentError> {
        use engine_connect::dashboard::{Entry, Store};
        let Some(data) = &self.data_dir else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for entry in Store::general(data).list() {
            if let Entry::Ok { slug, dashboard } = entry {
                out.push(record(slug, None, &dashboard));
            }
        }
        // The projects the app has open: their `dashboards/` folders (a missing state file lists none).
        if let Ok(state) = engine_connect::project::ProjectsState::load(&data.join("projects.json")) {
            let mut seen: Vec<PathBuf> = Vec::new();
            for open in &state.open {
                let root = PathBuf::from(open);
                if seen.contains(&root) {
                    continue;
                }
                seen.push(root.clone());
                let Ok(project) = engine_connect::project::load(&root) else { continue };
                let name = project.name();
                for entry in Store::of_project(&root).list() {
                    if let Entry::Ok { slug, dashboard } = entry {
                        out.push(record(format!("{}/{slug}", engine_connect::dashboard::slugify(&name)), Some(name.clone()), &dashboard));
                    }
                }
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine_connect::dashboard::{Dashboard, Store, Widget};

    #[test]
    fn the_dashboards_of_the_data_folder_are_listed_as_definitions() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::general(dir.path());
        let mut dashboard = Dashboard::new("Sales");
        let mut widget = Widget::new("Orders");
        widget.query = "SELECT 1".into();
        widget.view = "bar".into();
        dashboard.widgets.push(widget);
        dashboard.refresh = "1m".into();
        store.create(&dashboard).unwrap();
        std::fs::write(store.dir().join("broken.toml"), "[[widget").unwrap();
        let listed = StoredDashboards::in_dir(dir.path().to_path_buf()).list().unwrap();
        assert_eq!(listed.len(), 1, "a file that does not read is left out");
        let sales = &listed[0];
        assert_eq!((sales.id.as_str(), sales.name.as_str(), sales.refresh.as_str(), sales.project.clone()), ("sales", "Sales", "1m", None));
        assert_eq!((sales.widgets[0].view.as_str(), sales.widgets[0].query.as_str(), sales.widgets[0].limit), ("bar", "SELECT 1", 10_000));
    }
}
