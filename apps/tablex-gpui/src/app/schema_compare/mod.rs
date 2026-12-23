//! Schema Compare: two schemas (of one connection, or of two of the same kind; MySQL and MariaDB also compare with each other) read
//! on sessions of their own, the objects that differ listed by status, and a script that makes the target like the source.
//!
//! * `read`: the two sides read off the UI thread (dedicated sessions, cancel between calls, "N of M tables");
//! * `view`: the tab: options, target, the list, the source and target DDL side by side, the script and its actions;
//! * the diff and the script themselves are `sql_ddl::compare` (no GPUI).
//!
//! Nothing runs by itself. Preview script only writes the text; Execute hands the checked changes to the structure editor's review
//! dialog (a dedicated session, a transaction where the server has transactional DDL, the connection's read-only and Production
//! gates, the confirmation of destructive changes); Open in editor, Copy and Save to file only hand the text over.

pub(super) mod read;
mod view;
#[cfg(test)]
mod live;
#[cfg(feature = "ui-scenarios")]
mod scenario;

use std::collections::HashMap;

use gpui::{Context, Entity, Window};

use super::data_transfer::{Namespace, TargetConnection};
use super::*;
use crate::connections::ConnectionKind;
#[cfg(test)]
pub(in crate::app) use read::{InjectedReader, SchemaReader};
use read::ReaderSource;
pub(in crate::app) use view::SchemaCompareView;
#[cfg(test)]
pub(in crate::app) use view::Snapshot;

/// The entity of each Schema Compare tab.
pub(in crate::app) type SchemaCompareViews = HashMap<u64, Entity<SchemaCompareView>>;

/// Two kinds compare when they are the same, or MySQL and MariaDB.
pub(in crate::app) fn comparable_kinds(a: ConnectionKind, b: ConnectionKind) -> bool {
    a == b || matches!((a, b), (ConnectionKind::Mysql, ConnectionKind::Mariadb) | (ConnectionKind::Mariadb, ConnectionKind::Mysql))
}

/// Why `source` and `target` cannot be compared, if they cannot. A SQLite statement cannot name an attached database here, so two
/// schemas of one SQLite connection would run on the wrong one.
pub(in crate::app) fn compare_refusal(source: &Namespace, source_kind: ConnectionKind, target: &Namespace, target_kind: ConnectionKind) -> Option<String> {
    if !comparable_kinds(source_kind, target_kind) {
        return Some(t!("schema_compare.err_kind").into_owned());
    }
    (source_kind == ConnectionKind::Sqlite && source.connection == target.connection)
        .then(|| t!("schema_compare.err_sqlite").into_owned())
}

impl AppRoot {
    fn schema_compare_kind(&self, connection: &str) -> Option<ConnectionKind> {
        self.saved_connections.iter().find(|saved| saved.matches_id(connection)).map(|saved| saved.kind)
    }

    /// The connection has a SQL dialect and its driver describes tables: all Quick Preview and the Data Dictionary need.
    pub(in crate::app) fn sql_describe_supported(&self, connection: &str) -> bool {
        let Some(saved) = self.saved_connections.iter().find(|saved| saved.matches_id(connection)) else { return false };
        // Elasticsearch, OpenSearch and DynamoDB have no SQL DDL, but `describe_object` answers for their indices and tables: Quick
        // Preview and the Data Dictionary stay.
        (crate::sql_ddl::dialect_for(saved.kind).is_some() || matches!(saved.kind, ConnectionKind::Elasticsearch | ConnectionKind::Kafka | ConnectionKind::Dynamodb))
            && self.driver_capabilities(connection, saved.kind.driver_id()).is_none_or(|capabilities| capabilities.has(engine_driver_api::Capability::MetadataTableProperties))
    }

    /// [`Self::sql_describe_supported`], and the engine's schema can be compared and its tables found, joined and profiled.
    pub(in crate::app) fn schema_compare_supported(&self, connection: &str) -> bool {
        // N/A on Cassandra and ScyllaDB (and so the finders, the profile, the dependencies and the query builder that rest on it): CQL cannot
        // change a column's type, rename a column that is not a key or change a table's key, so a comparison would show differences that
        // cannot be applied, and it has no join, no `OR`, no `LIKE` over a column without an index and no aggregate over groups. Quick
        // Preview and the Data Dictionary only describe tables, and stay.
        // N/A on DynamoDB for the same reasons: PartiQL has no join, no aggregate and no DDL, a table has no columns to compare
        // beyond its keys, and a search of every attribute would scan (and bill) every item. So Find Data, data compare, virtual
        // keys and related rows, the column profile, the dependencies and the query builder are not offered.
        self.saved_connections.iter().find(|saved| saved.matches_id(connection)).is_some_and(|saved| !matches!(saved.kind, ConnectionKind::Cassandra | ConnectionKind::Elasticsearch | ConnectionKind::Kafka | ConnectionKind::Dynamodb))
            && self.sql_describe_supported(connection)
    }

    fn schema_compare_connected(&self, connection: &str) -> bool {
        self.scenario_ui.service.is_some() || self.driver_runtime.sessions.contains_key(connection)
    }

    /// The open connections a schema of `source`'s kind can be compared with.
    pub(in crate::app) fn schema_compare_targets(&self, source: &Namespace) -> Vec<TargetConnection> {
        let Some(kind) = self.schema_compare_kind(&source.connection) else { return Vec::new() };
        self.transfer_connections().into_iter().filter(|connection| comparable_kinds(kind, connection.kind) && self.schema_compare_supported(&connection.id)).collect()
    }

    /// The schemas of `connection` the navigator has loaded, without the source itself.
    pub(in crate::app) fn schema_compare_namespaces(&self, connection: &str, source: &Namespace) -> Vec<Namespace> {
        let empty = Namespace { connection: connection.to_owned(), database: String::new(), schema: String::new() };
        let mut namespaces = self.transfer_namespaces(connection, &empty);
        namespaces.retain(|namespace| namespace != source);
        // See `compare_refusal`.
        if self.schema_compare_kind(connection) == Some(ConnectionKind::Sqlite) && connection == source.connection {
            namespaces.clear();
        }
        namespaces
    }

    /// The schema (or database) a navigator row stands for; `None` for a row that is not one, or a connection that cannot compare.
    pub(in crate::app) fn schema_compare_namespace_of(&self, id: &NavigatorNodeId) -> Option<Namespace> {
        self.sql_namespace_of(id).filter(|namespace| self.schema_compare_supported(&namespace.connection))
    }

    /// [`Self::schema_compare_namespace_of`] for what only describes tables (the Data Dictionary): the connections of a driver that does.
    pub(in crate::app) fn sql_describe_namespace_of(&self, id: &NavigatorNodeId) -> Option<Namespace> {
        self.sql_namespace_of(id).filter(|namespace| self.sql_describe_supported(&namespace.connection))
    }

    fn sql_namespace_of(&self, id: &NavigatorNodeId) -> Option<Namespace> {
        match id {
            NavigatorNodeId::Schema { connection, database, schema } => Some(Namespace { connection: connection.clone(), database: database.clone(), schema: schema.clone() }),
            // A database is a schema of its own where the engine has no schema level (a keyspace on Cassandra).
            NavigatorNodeId::Database { connection, database } => {
                let kind = self.schema_compare_kind(connection)?;
                if !matches!(kind, ConnectionKind::Mysql | ConnectionKind::Mariadb | ConnectionKind::Clickhouse | ConnectionKind::Sqlite | ConnectionKind::Cassandra) {
                    return None;
                }
                Some(Namespace { connection: connection.clone(), database: database.clone(), schema: self.default_schema_of_database(connection, database) })
            }
            _ => None,
        }
    }

    /// The two schemas "Compare Schemas" compares: `id` and the other one of exactly two selected schemas.
    pub(in crate::app) fn schema_compare_pair(&self, id: &NavigatorNodeId) -> Option<(Namespace, Namespace)> {
        let selected = self.navigator.selection_in_visible_order();
        if selected.len() != 2 || !selected.contains(id) {
            return None;
        }
        let (a, b) = (self.schema_compare_namespace_of(&selected[0])?, self.schema_compare_namespace_of(&selected[1])?);
        let (kind_a, kind_b) = (self.schema_compare_kind(&a.connection)?, self.schema_compare_kind(&b.connection)?);
        compare_refusal(&a, kind_a, &b, kind_b).is_none().then_some((a, b))
    }

    pub(in crate::app) fn schema_compare_reader(&self, namespace: &Namespace) -> Result<ReaderSource, String> {
        if !self.schema_compare_connected(&namespace.connection) {
            return Err(t!("schema_compare.err_closed").into_owned());
        }
        #[cfg(test)]
        if let Some(make) = &self.schema_compare_injected {
            return Ok(ReaderSource::Injected(std::sync::Arc::clone(make)));
        }
        let saved = self.saved_connections.iter().find(|saved| saved.matches_id(&namespace.connection)).cloned().ok_or_else(|| t!("schema_compare.err_gone").into_owned())?;
        self.secondary_session_spec(&saved, &namespace.connection).map(|spec| ReaderSource::Driver(Box::new(spec)))
    }

    /// "Compare Schema With…" and friends: a tab for `source`, with `target` chosen when it is known.
    pub(in crate::app) fn open_schema_compare(&mut self, source: Namespace, target: Option<Namespace>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(source_kind) = self.schema_compare_kind(&source.connection).filter(|_| self.schema_compare_supported(&source.connection)) else {
            self.sidebar.notice = Some(t!("schema_compare.notice_sql_only").into_owned());
            return cx.notify();
        };
        if !self.schema_compare_connected(&source.connection) {
            self.sidebar.notice = Some(t!("schema_compare.notice_open_first").into_owned());
            return cx.notify();
        }
        let connections = self.schema_compare_targets(&source);
        // A picked target that cannot be compared (see `compare_refusal`) is told so and left out.
        let refusal = target.as_ref().and_then(|target| self.schema_compare_kind(&target.connection).and_then(|kind| compare_refusal(&source, source_kind, target, kind)));
        let target = match refusal {
            Some(refusal) => {
                self.sidebar.notice = Some(refusal);
                None
            }
            None => target,
        };
        // The default target: the given one, else the first other connection, else another schema of this one.
        let target = target.filter(|target| connections.iter().any(|connection| connection.id == target.connection)).or_else(|| {
            let other = connections.iter().find(|connection| connection.id != source.connection).or_else(|| connections.first())?;
            self.schema_compare_namespaces(&other.id, &source).into_iter().next()
        });
        let mut namespaces = target.as_ref().map(|target| self.schema_compare_namespaces(&target.connection, &source)).unwrap_or_default();
        // A target that was picked is always one of the options, loaded in the navigator or not.
        if let Some(target) = target.as_ref().filter(|target| !namespaces.contains(target)) {
            namespaces.insert(0, target.clone());
        }
        let title = t!("schema_compare.title", name = source.label()).into_owned();
        let tab_id = self.workspace.open_schema_compare_tab(&source.connection, &title);
        let name = self.saved_connections.iter().find(|saved| saved.matches_id(&source.connection)).map_or(String::new(), |saved| saved.name.clone());
        let options = self.schema_compare_options;
        let root = cx.entity().downgrade();
        let view = cx.new(|cx| view::SchemaCompareView::new(root, tab_id, source, source_kind, name, connections, namespaces, target, options, window, cx));
        self.schema_compares.insert(tab_id, view);
        self.activate_tab_ui(tab_id, cx);
        self.notify_chrome(cx);
        cx.notify();
    }

    /// A new SQL tab on `target` with `script` in it, not run.
    pub(in crate::app) fn open_schema_compare_script(&mut self, target: &Namespace, script: String, cx: &mut Context<Self>) {
        let id = if target.schema.is_empty() {
            NavigatorNodeId::Database { connection: target.connection.clone(), database: target.database.clone() }
        } else {
            NavigatorNodeId::Schema { connection: target.connection.clone(), database: target.database.clone(), schema: target.schema.clone() }
        };
        if self.open_new_query_for_node(&id, cx) {
            if let Some(tab) = self.workspace.active_tab_mut() {
                tab.sql = script;
            }
            cx.notify();
        }
    }

    /// The command palette's: the schema selected in the navigator, else the one of the active tab.
    pub(in crate::app) fn open_schema_compare_from_context(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let from_tree = self.navigator.selected().and_then(|id| self.schema_compare_namespace_of(id));
        let from_tab = || {
            let tab = self.workspace.active_tab().filter(|tab| !tab.connection_id.is_empty() && !tab.database.is_empty())?;
            let schema = tab.schema.clone().unwrap_or_else(|| self.default_schema_of_database(&tab.connection_id, &tab.database));
            let namespace = Namespace { connection: tab.connection_id.clone(), database: tab.database.clone(), schema };
            self.schema_compare_supported(&namespace.connection).then_some(namespace)
        };
        match from_tree.or_else(from_tab) {
            Some(source) => self.open_schema_compare(source, None, window, cx),
            None => {
                self.sidebar.notice = Some(t!("schema_compare.notice_select").into_owned());
                cx.notify();
            }
        }
    }

    /// A compare tab's own options, remembered for the next one.
    pub(in crate::app) fn remember_schema_compare_options(&mut self, options: crate::sql_ddl::compare::CompareOptions) {
        self.schema_compare_options = options;
    }
}

/// What a Schema Compare a task ran found: the counts, and the report to write (the differences listed, then the script that would
/// make the target like the source, never applied).
pub(in crate::app) struct SchemaReport {
    pub(in crate::app) only_source: usize,
    pub(in crate::app) only_target: usize,
    pub(in crate::app) different: usize,
    pub(in crate::app) identical: usize,
    pub(in crate::app) text: String,
}

impl AppRoot {
    /// A Schema Compare a task runs: both sides are read on sessions of their own, and nothing is written to either.
    pub(in crate::app) fn start_schema_compare_for_task(
        &mut self,
        source: &Namespace,
        target: &Namespace,
        options: crate::sql_ddl::compare::CompareOptions,
        cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
        cx: &mut Context<Self>,
    ) -> Result<gpui::Task<Result<SchemaReport, String>>, String> {
        use crate::sql_ddl::compare::{self, assemble, one_line, ObjectDiff, Status};
        use crate::sql_ddl::{dialect_for, dialect_in_mode, NameRules};
        let (Some(source_kind), Some(target_kind)) = (self.schema_compare_kind(&source.connection), self.schema_compare_kind(&target.connection)) else {
            return Err(t!("schema_compare.err_gone").into_owned());
        };
        if let Some(refusal) = compare_refusal(source, source_kind, target, target_kind) {
            return Err(refusal);
        }
        let (source_reader, target_reader) = (self.schema_compare_reader(source)?, self.schema_compare_reader(target)?);
        let label_of = |this: &Self, namespace: &Namespace| {
            let name = this.saved_connections.iter().find(|saved| saved.matches_id(&namespace.connection)).map(|saved| saved.name.clone()).unwrap_or_default();
            format!("{name} \u{00B7} {}", namespace.label())
        };
        let (source_label, target_label) = (label_of(self, source), label_of(self, target));
        let (source, target) = (source.clone(), target.clone());
        Ok(cx.background_executor().spawn(async move {
            smol::unblock(move || {
                let dialect = dialect_for(target_kind).ok_or_else(|| "This connection has no SQL dialect.".to_owned())?;
                let rules = if options.ignore_case { NameRules { ignore_case: true } } else { dialect.name_rules() };
                let (source_snapshot, target_snapshot) = read::read_sides(
                    read::SideRead { source: source_reader, namespace: source, kind: source_kind },
                    read::SideRead { source: target_reader, namespace: target, kind: target_kind },
                    rules,
                    &options,
                    &cancel,
                    &mut |_| {},
                )
                .map_err(|fail| match fail {
                    read::ReadFail::Cancelled => "Cancelled.".to_owned(),
                    read::ReadFail::Failed(message) => message,
                })?;
                compare::check_names(&source_snapshot, &target_snapshot, dialect, &options)?;
                let diff = compare::diff(&source_snapshot, &target_snapshot, dialect, &options);
                let included: Vec<bool> = diff.objects.iter().map(ObjectDiff::default_included).collect();
                let dialect = dialect_in_mode(target_kind, "").ok_or_else(|| "This connection has no SQL dialect.".to_owned())?;
                let script = assemble(&diff, &included, &source_snapshot, &target_snapshot, &*dialect).script(&*dialect, (&source_label, &target_label));
                let counts = (diff.count(Status::OnlySource), diff.count(Status::OnlyTarget), diff.count(Status::Different), diff.count(Status::Identical));
                let mut text = format!(
                    "-- tablex schema compare report (nothing was applied)\n-- Source: {}\n-- Target: {}\n-- {} only in the source, {} only in the target, {} different, {} identical\n",
                    one_line(&source_label),
                    one_line(&target_label),
                    counts.0,
                    counts.1,
                    counts.2,
                    counts.3
                );
                for object in diff.objects.iter().filter(|object| object.status != Status::Identical) {
                    let status = match object.status {
                        Status::OnlySource => "only in the source",
                        Status::OnlyTarget => "only in the target",
                        Status::Different => "different",
                        Status::Identical => "identical",
                    };
                    text.push_str(&format!("-- {status}: {}\n", one_line(&object.name)));
                    for item in &object.items {
                        text.push_str(&format!("--     {}: {}\n", one_line(&item.name), one_line(&item.detail)));
                    }
                }
                text.push('\n');
                text.push_str(&script.text);
                Ok(SchemaReport { only_source: counts.0, only_target: counts.1, different: counts.2, identical: counts.3, text })
            })
            .await
        }))
    }
}
