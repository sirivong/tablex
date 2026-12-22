//! The navigator's object actions: New table, Drop, Rename and Truncate of a table, view or
//! materialized view, New schema (PostgreSQL) and New database (MySQL, MariaDB, ClickHouse).
//!
//! Every action is a reviewed change-set of the structure editor, not a statement of its own:
//! the menu entry (or the name dialog / new-table form behind it) builds typed
//! [`Change`](crate::sql_ddl::Change)s, an [`ObjectActionHost`] holds them in the shared
//! `EditSession`, and the shared review dialog shows the SQL the dialect generates, the warnings,
//! the acknowledgements (data loss, a Production connection) and the options that change the SQL
//! (CASCADE, RESTART IDENTITY). Apply runs on the dedicated session of `structure_edit::apply`,
//! never on a SQL tab's: a transaction a tab has open is neither joined nor ended. The read-only
//! and connection-type checks are `structure_edit_context`'s, the same ones the Properties editor
//! and the diagram obey.
//!
//! After an apply only the navigator group it changed reloads (in place: its expansion and the
//! rest of the tree stay), the new or renamed object is revealed and selected, and the open table
//! tabs follow: a dropped table's tabs close, a renamed one's point at the new name, a truncated
//! one's reload. A tab with staged edits, a pending structure draft or an open transaction is never
//! closed behind the user's back: it stays and the next load says what is missing.

mod create;
pub(in crate::app) mod create_templates;
mod duplicate_dialog;
mod generate_sql;
mod host;
mod menu;
mod name_dialog;
mod partition;
pub(in crate::app) mod kafka;
pub(in crate::app) mod search;
mod table_form;

pub(in crate::app) use host::{ObjectActionEvent, ObjectActionHost};
#[cfg(all(test, feature = "bench"))]
pub(in crate::app) use table_form::NewTableForm;
#[cfg(test)]
pub(in crate::app) use create_templates::CreateKind;
#[cfg(test)]
pub(in crate::app) use name_dialog::session_database;
pub(in crate::app) use menu::{append_object_items, ObjectKind, ObjectMenuItem};

use std::collections::HashSet;

use super::structure_edit::{self, apply::TableOrigin, ApplyTarget, EditContext};
use super::*;
use crate::ddl_refresh::{DdlScope, DdlTarget};
use crate::navigator::TableFolder;
use crate::properties_model::PropertiesKey;
use crate::sql_ddl::{Change, NamespaceKind, TableId};
use engine_driver_api::sql::SchemaObjectKind;

impl AppRoot {
    /// The object a navigator row stands for, as an apply names it (`object` is empty for a
    /// namespace). A database stands for its default schema.
    pub(in crate::app) fn object_origin(&self, id: &NavigatorNodeId) -> Option<TableOrigin> {
        let origin = |connection: &String, database: &String, schema: &str, object: &str| TableOrigin {
            connection: connection.clone(),
            database: database.clone(),
            schema: schema.to_owned(),
            object: object.to_owned(),
        };
        Some(match id {
            NavigatorNodeId::Object { connection, database, schema, object } => origin(connection, database, schema, object),
            NavigatorNodeId::Schema { connection, database, schema } | NavigatorNodeId::ObjectGroup { connection, database, schema, .. } => {
                origin(connection, database, schema, "")
            }
            NavigatorNodeId::TableFolder { connection, database, schema, object, .. } => origin(connection, database, schema, object),
            // A partition: the table its folder belongs to is the origin (the partition itself is what the row stands for).
            NavigatorNodeId::TableItem { connection, database, schema, object, folder: TableFolder::Partitions, .. } => origin(connection, database, schema, object),
            NavigatorNodeId::Database { connection, database } => {
                origin(connection, database, &self.default_schema_of_database(connection, database), "")
            }
            _ => return None,
        })
    }

    /// The new-table form of a namespace row (tests and captures fill it in).
    #[cfg(all(test, feature = "bench"))]
    pub(in crate::app) fn open_new_table_form_for_test(&mut self, id: &NavigatorNodeId, window: &mut Window, cx: &mut Context<Self>) -> Option<gpui::Entity<NewTableForm>> {
        let origin = self.object_origin(id)?;
        self.open_new_table_dialog(origin, window, cx)
    }

    /// New database on `connection`, from the connection's own menu: the database it is reached
    /// through is the first one the navigator lists (the apply session connects there).
    pub(in crate::app) fn open_new_database_dialog(&mut self, connection: &str, window: &mut Window, cx: &mut Context<Self>) {
        let database = self.navigator.openable_databases(connection).next().unwrap_or_default().to_owned();
        let origin = TableOrigin { connection: connection.to_owned(), database, schema: String::new(), object: String::new() };
        self.open_name_dialog(name_dialog::NameFlow::Namespace(NamespaceKind::Database), String::new(), origin, window, cx);
    }

    /// A menu entry was chosen on the row `id`.
    pub(in crate::app) fn run_object_menu_item(&mut self, item: ObjectMenuItem, id: &NavigatorNodeId, window: &mut Window, cx: &mut Context<Self>) {
        // A column row: its table is the origin, its own name what the action is about.
        if let NavigatorNodeId::Column { connection, database, schema, object, column } = id {
            let origin = TableOrigin { connection: connection.clone(), database: database.clone(), schema: schema.clone(), object: object.clone() };
            match item {
                ObjectMenuItem::RenameColumn => self.open_name_dialog(name_dialog::NameFlow::RenameColumn, column.clone(), origin, window, cx),
                ObjectMenuItem::DropColumn => {
                    let column = column.clone();
                    self.open_object_review(origin, move |context, origin| vec![Change::DropColumn { table: object_table(context, origin), column }], window, cx);
                }
                ObjectMenuItem::Dependencies => self.open_dependencies(id, window, cx),
                _ => {}
            }
            return;
        }
        let Some(origin) = self.object_origin(id) else { return };
        match item {
            ObjectMenuItem::CopyObjects => {
                let ids = self.rows_for_name_action(id);
                self.copy_tree_objects(&ids, cx);
            }
            ObjectMenuItem::PasteObjects => self.paste_tree_objects(id, window, cx),
            ObjectMenuItem::CompareDdl => {
                if let Some((left, right)) = self.compare_pair(id) {
                    self.open_ddl_compare(left, right, cx);
                }
            }
            ObjectMenuItem::CompareDdlWith => self.compare_ddl_with(id, window, cx),
            ObjectMenuItem::CompareSchemas => {
                if let Some((source, target)) = self.schema_compare_pair(id) {
                    self.open_schema_compare(source, Some(target), window, cx);
                }
            }
            ObjectMenuItem::CompareSchemaWith => self.open_goto(Some(super::command_palette::CompareFrom::Schema(id.clone())), window, cx),
            ObjectMenuItem::FindData => {
                if let Some(namespace) = self.find_data_namespace_of(id) {
                    self.open_find_data(namespace, window, cx);
                }
            }
            ObjectMenuItem::BuildQuery => {
                if let Some((namespace, table)) = self.query_builder_start_of(id) {
                    self.open_query_builder(namespace, table, window, cx);
                }
            }
            ObjectMenuItem::CompareData => {
                if let Some((namespace, table)) = self.data_compare_table_of(id) {
                    self.open_data_compare(namespace, table, window, cx);
                }
            }
            ObjectMenuItem::AddBookmark => self.open_add_bookmark_dialog(id, window, cx),
            ObjectMenuItem::NewTable => {
                self.open_new_table_dialog(origin, window, cx);
            }
            // A table row loads into that table; a namespace row into a new one.
            ObjectMenuItem::ImportData => self.open_import_data(origin, window, cx),
            ObjectMenuItem::GenerateTestData => self.open_mock_data(origin, window, cx),
            ObjectMenuItem::VirtualKeys => {
                self.open_virtual_keys_dialog(origin, window, cx);
            }
            ObjectMenuItem::ProfileTable => {
                if let Some(target) = self.profile_target_of(id) {
                    self.open_profile(target, None, cx);
                }
            }
            // A table row opens the wizard on that table (and the tables selected beside it); a schema or a database on all of its tables.
            ObjectMenuItem::TransferData | ObjectMenuItem::ExportData => {
                if let Some(init) = self.transfer_init_for_node(id, item == ObjectMenuItem::ExportData) {
                    self.open_data_transfer(init, window, cx);
                }
            }
            ObjectMenuItem::DataDictionary => {
                if let Some(scope) = self.data_dictionary_scope_of(id) {
                    self.open_data_dictionary(scope, window, cx);
                }
            }
            ObjectMenuItem::RunSqlFile => {
                let target = super::data_transfer::Namespace { connection: origin.connection, database: origin.database, schema: origin.schema };
                self.open_file_run(super::file_run::FileRunInit { target, path: None }, window, cx);
            }
            ObjectMenuItem::GenerateCode => self.open_generate_code(id, cx),
            ObjectMenuItem::Dependencies => self.open_dependencies(id, window, cx),
            ObjectMenuItem::Backup => self.open_backup_for_node(super::backup::Mode::Backup, id, window, cx),
            ObjectMenuItem::Restore => self.open_backup_for_node(super::backup::Mode::Restore, id, window, cx),
            ObjectMenuItem::NewNamespace(kind) => self.open_name_dialog(name_dialog::NameFlow::Namespace(kind), String::new(), origin, window, cx),
            ObjectMenuItem::DuplicateTable => self.open_duplicate_table(origin, cx),
            ObjectMenuItem::Rename(kind) => self.open_name_dialog(name_dialog::NameFlow::Rename(kind), origin.object.clone(), origin, window, cx),
            ObjectMenuItem::RenameNamespace(kind) => {
                let (current, origin) = self.namespace_origin(kind, origin);
                self.open_name_dialog(name_dialog::NameFlow::RenameNamespace(kind), current, origin, window, cx);
            }
            ObjectMenuItem::DropNamespace(kind) => {
                let (name, origin) = self.namespace_origin(kind, origin);
                // The server refuses it for the database this connection's own session is in.
                if kind == NamespaceKind::Database && self.session_is_in_database(&origin.connection, &name) {
                    self.sidebar.notice = Some(t!("menu.drop_database_connected", name = name).into_owned());
                    return cx.notify();
                }
                self.open_object_review(origin, move |_, _| vec![Change::DropNamespace { kind, name, cascade: false }], window, cx);
            }
            // Several tables or views selected with the row go together, in the order the tree shows them (the tables that
            // reference another one of them first).
            ObjectMenuItem::Drop(kind) => {
                let names = self.bulk_selection(id).map_or_else(|| vec![origin.object.clone()], |(_, _, names)| names);
                self.open_bulk_review(
                    origin,
                    names,
                    kind == ObjectKind::Table,
                    move |table| match kind {
                        ObjectKind::Table => Change::DropTable { table, cascade: false },
                        view => Change::DropView { table, materialized: view == ObjectKind::MaterializedView, cascade: false },
                    },
                    window,
                    cx,
                );
            }
            ObjectMenuItem::Truncate => {
                let names = self.bulk_selection(id).map_or_else(|| vec![origin.object.clone()], |(_, _, names)| names);
                self.open_bulk_review(origin, names, true, |table| Change::TruncateTable { table, restart_identity: false, cascade: false }, window, cx);
            }
            ObjectMenuItem::RenameColumn | ObjectMenuItem::DropColumn => {}
            ObjectMenuItem::DetachPartition
            | ObjectMenuItem::AttachPartition
            | ObjectMenuItem::CreatePartition
            | ObjectMenuItem::DropPartition
            | ObjectMenuItem::TruncatePartition
            | ObjectMenuItem::AddPartition
            | ObjectMenuItem::ConvertPartition => self.run_partition_item(item, id, origin, window, cx),
        }
    }

    /// The review of `change` for each of `names`, tables of the namespace of `origin`. Where the statements stay one per table
    /// (SQLite, DuckDB, SQL Server, MySQL's TRUNCATE) a table that references another of the list must go first, or the server
    /// refuses the second statement: when `by_keys`, the foreign keys of the tables are read (off the UI thread) and the review
    /// opens when they are in. A catalog that cannot be read leaves the order of the tree, and the server reports.
    fn open_bulk_review(
        &mut self,
        origin: TableOrigin,
        names: Vec<String>,
        by_keys: bool,
        change: impl Fn(TableId) -> Change + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let reads_keys = by_keys
            && names.len() > 1
            && self.scenario_ui.service.is_none()
            && self.driver_runtime.sessions.contains_key(&origin.connection)
            && self.driver_describes_tables(&origin.connection)
            && self.object_action_context(&origin).is_ok_and(|context| !context.dialect().object_capabilities().truncate_list);
        let session = self.driver_runtime.connection_ids.get(&origin.connection).copied().unwrap_or(0);
        let works: Option<Vec<_>> = reads_keys
            .then(|| {
                names
                    .iter()
                    .map(|object| {
                        let key = PropertiesKey {
                            connection: origin.connection.clone(),
                            database: origin.database.clone(),
                            schema: origin.schema.clone(),
                            object: object.clone(),
                            session,
                        };
                        self.spawn_describe(&key, cx).ok()
                    })
                    .collect()
            })
            .filter(|works: &Vec<_>| works.iter().all(Option::is_some));
        let open = move |this: &mut Self, names: Vec<String>, window: &mut Window, cx: &mut Context<Self>| {
            this.open_object_review(
                origin,
                move |context, origin| {
                    names.into_iter().map(|object| change(object_table(context, &TableOrigin { object, ..origin.clone() }))).collect()
                },
                window,
                cx,
            );
        };
        let Some(works) = works else {
            return open(self, names, window, cx);
        };
        cx.spawn_in(window, async move |this, cx| {
            let mut references = std::collections::HashMap::new();
            for (name, work) in names.iter().zip(works.into_iter().flatten()) {
                if let Ok(properties) = work.await {
                    let targets = properties.foreign_keys.iter().flatten().map(|key| super::completion::bare_name(&key.referenced_table).to_owned());
                    references.insert(name.clone(), targets.collect());
                }
            }
            let names = crate::sql_ddl::children_first(&names, &references);
            let _ = this.update_in(cx, |this, window, cx| open(this, names, window, cx));
        })
        .detach();
    }

    /// The name of the schema or database a namespace row stands for, and the origin its change is applied from. A database
    /// is applied from another database of the connection when there is one (PostgreSQL and SQL Server refuse to drop or
    /// rename the database the session is in): the one the connection itself connects to, else the first the tree lists.
    fn namespace_origin(&self, kind: NamespaceKind, origin: TableOrigin) -> (String, TableOrigin) {
        match kind {
            NamespaceKind::Schema => (origin.schema.clone(), TableOrigin { object: String::new(), ..origin }),
            NamespaceKind::Database => {
                let name = origin.database.clone();
                let default = self.connection_database(&origin.connection).filter(|default| *default != name && self.navigator.openable_databases(&origin.connection).any(|database| database == default));
                let session = default
                    .or_else(|| self.navigator.openable_databases(&origin.connection).find(|database| *database != name).map(str::to_owned))
                    .unwrap_or_else(|| name.clone());
                (name, TableOrigin { database: session, schema: String::new(), object: String::new(), ..origin })
            }
        }
    }

    /// Maintenance (`VACUUM`, `OPTIMIZE TABLE`, ...) of the row `id`, or of the tables selected with it: the statements open in
    /// a new SQL tab of the row's namespace and run there, in autocommit, on the connection's own session (PostgreSQL refuses a
    /// `VACUUM` in a transaction). What the server answers (`CHECK TABLE` returns rows) lands in the tab's result area. A
    /// read-only connection is refused before a tab opens, a Production one asks first, like any run.
    pub(in crate::app) fn run_maintenance(&mut self, op: crate::sql_ddl::MaintenanceOp, id: &NavigatorNodeId, cx: &mut Context<Self>) {
        use crate::sql_ddl::MaintenanceTarget;
        let Some(origin) = self.object_origin(id) else { return };
        let Some(dialect) = self.saved_connections.iter().find(|saved| saved.matches_id(&origin.connection)).and_then(|saved| crate::sql_ddl::dialect_for(saved.kind)) else { return };
        if let Some(message) = self.read_only_connection_message(&origin.connection, "Maintenance is") {
            self.sidebar.notice = Some(message);
            return cx.notify();
        }
        let target = match id {
            NavigatorNodeId::Object { .. } => {
                let Ok(context) = self.object_action_context(&origin) else { return };
                let names = self.bulk_selection(id).map_or_else(|| vec![origin.object.clone()], |(_, _, names)| names);
                MaintenanceTarget::Tables(names.into_iter().map(|object| object_table(&context, &TableOrigin { object, ..origin.clone() })).collect())
            }
            NavigatorNodeId::Schema { .. } => MaintenanceTarget::Schema(origin.schema.clone()),
            NavigatorNodeId::Database { .. } => MaintenanceTarget::Database(origin.database.clone()),
            _ => return,
        };
        let script = match dialect.maintenance_statements(op, &target) {
            Ok(statements) => statements.iter().map(|statement| format!("{statement};")).collect::<Vec<_>>().join("\n"),
            Err(error) => {
                self.sidebar.notice = Some(error.to_string());
                return cx.notify();
            }
        };
        if !self.open_new_query_for_node(id, cx) {
            return;
        }
        let Some(tab_id) = self.workspace.active_tab_mut().map(|tab| {
            tab.sql = script.clone();
            tab.id
        }) else {
            return;
        };
        // VACUUM, REINDEX SCHEMA|DATABASE and the like are refused inside a transaction: whatever the connection type
        // says (manual commit, smart commit), this tab runs them in plain auto-commit.
        self.force_autocommit(tab_id);
        self.run_typed_sql(tab_id, script, true, cx);
    }

    /// What the structure editor allows on `origin`'s connection and namespace, or why the action
    /// cannot even be reviewed.
    fn object_action_context(&self, origin: &TableOrigin) -> Result<EditContext, String> {
        let schema = Some(origin.schema.as_str()).filter(|schema| !schema.is_empty());
        self.structure_edit_context(&origin.connection, &origin.database, schema)
            .ok_or_else(|| "This connection has no SQL structure to change.".to_owned())
    }

    /// Opens the review dialog of the change-set `changes` builds. The host is the app's one
    /// pending object action: a dialog that was closed unapplied is replaced. `false`: no dialog was
    /// opened (the connection cannot be edited, another dialog is open), and `changes` was not asked for.
    pub(in crate::app) fn open_object_review(
        &mut self,
        origin: TableOrigin,
        changes: impl FnOnce(&EditContext, &TableOrigin) -> Vec<Change>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let context = match self.object_action_context(&origin) {
            Ok(context) => context,
            Err(message) => {
                self.sidebar.notice = Some(message);
                cx.notify();
                return false;
            }
        };
        let changes = changes(&context, &origin);
        // `DETACH PARTITION ... CONCURRENTLY` is PostgreSQL 14 and later.
        let concurrent_detach = context.scope.kind == crate::connections::ConnectionKind::Postgres
            && self.driver_runtime.server_versions.get(&origin.connection).is_some_and(|version| *version >= 140_000);
        let host = cx.new(|_| {
            let mut host = ObjectActionHost::new(origin, context, changes);
            host.allow_concurrent_detach(concurrent_detach);
            host
        });
        cx.subscribe(&host, |this: &mut Self, host, event: &ObjectActionEvent, cx| {
            let target = ApplyTarget::Object { edit: host.entity_id().as_u64() };
            match event {
                ObjectActionEvent::Apply(request) => this.apply_structure_changes(target, (**request).clone(), cx),
                ObjectActionEvent::CancelApply => this.cancel_structure_apply(target, cx),
            }
        })
        .detach();
        self.object_action = Some(host.clone());
        let opened = host.update(cx, |host, cx| structure_edit::open_review(host, window, cx));
        if !opened {
            self.object_action = None;
        }
        opened
    }

    /// The server's `sql_mode` was learned (an apply refused to run SQL that differs from the SQL
    /// reviewed): the open dialog regenerates its SQL for it.
    pub(in crate::app) fn object_action_context_changed(&mut self, cx: &mut Context<Self>) {
        let Some(host) = self.object_action.clone() else { return };
        let origin = host.read(cx).origin();
        if let Ok(context) = self.object_action_context(&origin) {
            host.update(cx, |host, cx| host.set_context(context, cx));
        }
    }

    /// An apply asked from the dialog of `edit` ended.
    pub(in crate::app) fn object_action_answer(&mut self, edit: u64, done: &[usize], partial: &[usize], report: String, failed: bool, cx: &mut Context<Self>) {
        let found = self.object_action.clone().filter(|entity| entity.entity_id().as_u64() == edit);
        let created = !failed && !done.is_empty();
        if let Some(host) = found {
            host.update(cx, |host, cx| host.apply_finished(done, partial, report, failed, cx));
        }
        // The table an import was waiting for exists now.
        if created {
            self.import_table_created(edit, cx);
            self.transfer_tables_created(edit, done, cx);
        }
    }

    /// The names the namespace of `origin` already holds, as far as the navigator has loaded them:
    /// tables, views and materialized views share one namespace.
    pub(in crate::app) fn loaded_object_names(&self, origin: &TableOrigin) -> HashSet<String> {
        [ObjectGroup::Tables, ObjectGroup::Views, ObjectGroup::MaterializedViews]
            .into_iter()
            .filter_map(|group| {
                self.navigator.loaded_children(&navigator::object_group_id(&origin.connection, &origin.database, &origin.schema, group))
            })
            .flatten()
            .filter_map(|child| match child {
                NavigatorNodeId::Object { object, .. } => Some(object.clone()),
                _ => None,
            })
            .collect()
    }

    // ---- after an apply ----------------------------------------------------------------------

    /// The change-set `changes` ran on the object `origin` stands for: reload only the group it
    /// changed, reveal what it made, and bring the open tabs in line.
    pub(in crate::app) fn refresh_after_object_action(&mut self, origin: &TableOrigin, changes: &[Change], cx: &mut Context<Self>) {
        let TableOrigin { connection, database, schema, .. } = origin;
        let group = |group| navigator::object_group_id(connection, database, schema, group);
        let object = |name: &str| NavigatorNodeId::Object {
            connection: connection.clone(),
            database: database.clone(),
            schema: schema.clone(),
            object: name.to_owned(),
        };
        let path_to = |group: ObjectGroup, name: &str| {
            vec![
                NavigatorNodeId::Connection { connection: connection.clone() },
                NavigatorNodeId::Database { connection: connection.clone(), database: database.clone() },
                NavigatorNodeId::Schema { connection: connection.clone(), database: database.clone(), schema: schema.clone() },
                group_node(connection, database, schema, group),
                object(name),
            ]
        };
        // A bulk drop reloads each group once.
        let mut reloaded_groups: HashSet<ObjectGroup> = HashSet::new();
        let mut kept_tabs: Vec<(String, usize)> = Vec::new();
        for change in changes {
            match change {
                Change::CreateTable { table, .. } => {
                    self.reload_navigator_node(&group(ObjectGroup::Tables), cx);
                    self.invalidate_table_properties(&NavigatorNodeId::Schema { connection: connection.clone(), database: database.clone(), schema: schema.clone() });
                    self.reveal_path_in_sidebar(path_to(ObjectGroup::Tables, &table.name), cx);
                }
                Change::DropTable { table, cascade, .. } | Change::DropView { table, cascade, .. } => {
                    let kind = match change {
                        Change::DropView { materialized: true, .. } => ObjectKind::MaterializedView,
                        Change::DropView { .. } => ObjectKind::View,
                        _ => ObjectKind::Table,
                    };
                    let list = group(kind.group());
                    if reloaded_groups.insert(kind.group()) {
                        self.reload_navigator_node(&list, cx);
                        if *cascade {
                            self.reload_dependent_groups(origin, kind, cx);
                        }
                    }
                    self.invalidate_table_properties(&object(&table.name));
                    // A dropped PostgreSQL partition leaves the Partitions folder of its table.
                    if kind == ObjectKind::Table {
                        for folder in self.loaded_partition_folders(connection, database) {
                            self.reload_navigator_node(&folder, cx);
                        }
                    }
                    let kept = self.close_tabs_of_object(origin, &table.name, cx);
                    kept_tabs.push((table.name.clone(), kept));
                    self.navigator.select_visible(&list, false, false);
                }
                Change::RenameTable { table, to } | Change::RenameView { table, to, .. } => {
                    let kind = match change {
                        Change::RenameView { materialized: true, .. } => ObjectKind::MaterializedView,
                        Change::RenameView { .. } => ObjectKind::View,
                        _ => ObjectKind::Table,
                    };
                    self.reload_navigator_node(&group(kind.group()), cx);
                    self.invalidate_table_properties(&object(&table.name));
                    self.retarget_tabs_of_object(origin, &table.name, to, cx);
                    self.reveal_path_in_sidebar(path_to(kind.group(), to), cx);
                }
                Change::TruncateTable { table, cascade, .. } => {
                    let truncated = TableOrigin { object: table.name.clone(), ..origin.clone() };
                    self.refresh_table_tabs_after_apply(&truncated, cx);
                    if *cascade {
                        // CASCADE emptied tables the dialog does not name: every table tab of the schema reloads.
                        for name in self.table_tab_objects(origin) {
                            let emptied = TableOrigin { object: name, ..origin.clone() };
                            self.refresh_table_tabs_after_apply(&emptied, cx);
                        }
                    }
                }
                Change::Partition(partition) => self.refresh_after_partition_change(origin, partition, cx),
                Change::CreateNamespace { kind, name } => self.refresh_after_namespace_created(origin, *kind, name, cx),
                Change::RenameNamespace { kind, name: old, to } => {
                    self.refresh_after_namespace_created(origin, *kind, to, cx);
                    self.namespace_gone(origin, *kind, old, true);
                }
                Change::DropNamespace { kind, name, .. } => {
                    self.refresh_after_namespace_dropped(origin, *kind, cx);
                    self.namespace_gone(origin, *kind, name, false);
                }
                Change::DropColumn { .. } | Change::RenameColumn { .. } => {
                    let folder = NavigatorNodeId::TableFolder {
                        connection: connection.clone(),
                        database: database.clone(),
                        schema: schema.clone(),
                        object: origin.object.clone(),
                        folder: TableFolder::Columns,
                    };
                    // What the table's columns are is read again: the cached description first, then the folder that lists them.
                    self.invalidate_table_properties(&object(&origin.object));
                    self.schema_columns.forget(|key| key.connection == *connection && key.database == *database && key.schema == *schema, None);
                    self.reload_navigator_node(&folder, cx);
                    self.refresh_table_tabs_after_apply(origin, cx);
                }
                _ => {}
            }
        }
        // Dropping tables closed their tabs; those with unsaved work stay, and the status says so.
        if !kept_tabs.is_empty() {
            let kept: Vec<&(String, usize)> = kept_tabs.iter().filter(|(_, kept)| *kept > 0).collect();
            let count: usize = kept.iter().map(|(_, kept)| kept).sum();
            self.sidebar.notice = (count > 0).then(|| {
                let names: Vec<&str> = kept.iter().map(|(name, _)| name.as_str()).collect();
                t!("menu.tabs_kept_with_unsaved_work", count = count, names = names.join(", ")).into_owned()
            });
        }
        // The server's users and privileges changed: the tabs that list them read again, once for the whole change-set.
        if changes.iter().any(|change| matches!(change, Change::Account(_))) {
            self.accounts_after_apply(connection, cx);
        }
        self.refresh_schema_diagrams_of(origin, cx);
        cx.notify();
    }

    /// CASCADE dropped what depends on the object: the views (and materialized views) of the schema
    /// that are loaded list again. A group never loaded loads fresh when it is opened.
    fn reload_dependent_groups(&mut self, origin: &TableOrigin, dropped: ObjectKind, cx: &mut Context<Self>) {
        let TableOrigin { connection, database, schema, .. } = origin;
        for group in [ObjectGroup::Tables, ObjectGroup::Views, ObjectGroup::MaterializedViews] {
            if group != dropped.group() {
                self.reload_navigator_node(&group_node(connection, database, schema, group), cx);
            }
        }
    }

    /// The names of the tables that have an open table-data tab in the namespace of `origin`.
    fn table_tab_objects(&self, origin: &TableOrigin) -> HashSet<String> {
        self.workspace
            .tabs()
            .iter()
            .filter(|tab| {
                tab.query_mode.is_table_data()
                    && tab.connection_id == origin.connection
                    && tab.database == origin.database
                    && tab.schema.as_deref().unwrap_or_default() == origin.schema
            })
            .map(|tab| tab.collection.clone())
            .collect()
    }

    /// The whole-schema diagrams open on the namespace reload: a table may be gone, renamed or new.
    fn refresh_schema_diagrams_of(&mut self, origin: &TableOrigin, cx: &mut Context<Self>) {
        if self.scenario_ui.service.is_some() {
            return;
        }
        let diagrams: Vec<u64> = self
            .workspace
            .tabs()
            .iter()
            .filter(|tab| {
                tab.kind == TabKind::Diagram
                    && tab.connection_id == origin.connection
                    // A named diagram may list any table of the connection.
                    && (results::diagram::data::named_id(tab).is_some()
                        || (tab.database == origin.database && tab.schema.as_deref().unwrap_or_default() == origin.schema))
            })
            .map(|tab| tab.id)
            .collect();
        for id in diagrams {
            self.refresh_schema_diagram(id, cx);
        }
    }

    /// Loads the children of `id` again in place (nothing happens for a node never loaded: its
    /// first expansion loads it).
    pub(in crate::app) fn reload_navigator_node(&mut self, id: &NavigatorNodeId, cx: &mut Context<Self>) {
        if self.scenario_ui.service.is_some() {
            return;
        }
        if let Some(request) = self.navigator.reload_children(id) {
            self.navigator_ui.generation = self.navigator.generation();
            self.ensure_connected_then_load(request, cx);
        }
    }

    /// [`Self::reload_navigator_node`] for several nodes, rebuilding the sidebar once.
    fn reload_navigator_nodes(&mut self, ids: &[NavigatorNodeId], cx: &mut Context<Self>) {
        if self.scenario_ui.service.is_some() {
            return;
        }
        let requests = self.navigator.reload_children_of(ids);
        self.navigator_ui.generation = self.navigator.generation();
        for request in requests {
            self.ensure_connected_then_load(request, cx);
        }
    }

    /// Remembers what the statement `sql` run from the tab `tab_id` changed in the navigator (nothing for a
    /// statement that does not create, drop, alter or rename an object); [`Self::refresh_navigator_after_ddl`] acts on it.
    pub(in crate::app) fn note_ddl_run(&mut self, tab_id: u64, sql: &str) {
        let targets = match self.tab_connection_kind(tab_id) {
            Some(ConnectionKind::Elasticsearch) => crate::ddl_refresh::search_ddl_targets(sql),
            Some(ConnectionKind::Kafka) => crate::ddl_refresh::kafka_ddl_targets(sql, &self.sql_lex(tab_id)),
            _ => crate::ddl_refresh::ddl_targets(sql, &self.sql_lex(tab_id)),
        };
        if let Some(runtime) = self.workspace.runtime_mut(tab_id).filter(|_| !targets.is_empty()) {
            for target in targets {
                if !runtime.pending_ddl.contains(&target) {
                    runtime.pending_ddl.push(target);
                }
            }
        }
    }

    /// The folders that statements run from the tab `tab_id` changed are loaded again where they stand (nothing
    /// collapses): once for a whole script, at its end. Only folders already loaded are reloaded; this never
    /// connects or loads what was not listed. The tab's namespace is where an unqualified name lands; a name
    /// qualified by a schema (or MySQL database) lands there. A tab whose namespace is not known reloads the
    /// loaded folders of its connection that the statements touch, wherever they are.
    pub(in crate::app) fn refresh_navigator_after_ddl(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let targets = self.workspace.runtime_mut(tab_id).map(|runtime| std::mem::take(&mut runtime.pending_ddl)).unwrap_or_default();
        if targets.is_empty() {
            return;
        }
        let Some(namespace) = self.namespace_from_context(Some(tab_id)) else { return };
        // What a statement created, dropped or altered is not what the stored columns of its schema say, listed
        // in the navigator or not.
        let (connection, database, schema) = (namespace.connection.as_str(), namespace.database.as_str(), namespace.schema.as_str());
        let group_of = |target: &DdlTarget| match target.scope {
            DdlScope::Group(group) => Some(group),
            _ => None,
        };
        self.schema_columns.forget(
            |key| {
                key.connection == connection
                    && targets.iter().filter_map(|target| group_of(target).map(|group| (group, target))).filter(|(group, _)| group.has_data(None) || *group == ObjectGroup::Sequences).any(|(_, target)| {
                        lands_in(database, schema, &key.database, &key.schema, target.qualifier.as_ref())
                    })
            },
            None,
        );
        // A schema is a database for the dialects that cannot create one (MySQL lists its databases under the connection).
        let schema_level = self
            .navigator
            .connection(connection)
            .and_then(|saved| crate::sql_ddl::dialect_for(saved.kind))
            .is_some_and(|dialect| dialect.object_capabilities().create_namespace.contains(&NamespaceKind::Schema));
        let nodes = ddl_reload_nodes(&self.navigator, &namespace, &targets, schema_level);
        for node in &nodes {
            self.invalidate_table_properties(node);
        }
        self.reload_navigator_nodes(&nodes, cx);
    }

    /// The Visible Object Filter of a connection is a whitelist of databases (and hides the system
    /// ones unless asked): a database created behind it would stay hidden and could not be revealed.
    /// Its name joins the whitelist (and system databases are shown when it is one). A connection
    /// without a filter needs nothing.
    pub(in crate::app) fn make_created_database_visible(&mut self, connection: &str, name: &str, cx: &mut Context<Self>) {
        let Some(filter) = self.navigator.preferences().visible_filters.get(connection) else { return };
        let needs_selection = filter.databases.as_ref().is_some_and(|names| !names.iter().any(|existing| existing == name));
        let needs_system = !filter.show_system && crate::sidebar_preferences::is_system_database(name);
        if !needs_selection && !needs_system {
            return;
        }
        let result = self.change_sidebar_preferences(
            |prefs| {
                let filter = prefs.visible_filters.get_mut(connection).ok_or("Visible filter missing")?;
                if let Some(names) = filter.databases.as_mut().filter(|names| !names.iter().any(|existing| existing == name)) {
                    names.push(name.to_owned());
                }
                if needs_system {
                    filter.show_system = true;
                }
                Ok(())
            },
            cx,
        );
        self.report_visibility_not_saved(connection, "Database", result);
    }

    /// The same for a schema created in `database` behind that database's schema whitelist.
    fn make_created_schema_visible(&mut self, connection: &str, database: &str, name: &str, cx: &mut Context<Self>) {
        let hidden = self
            .navigator
            .preferences()
            .visible_filters
            .get(connection)
            .and_then(|filter| filter.schemas.get(database))
            .is_some_and(|names| names.as_ref().is_some_and(|names| !names.iter().any(|existing| existing == name)));
        if !hidden {
            return;
        }
        let result = self.change_sidebar_preferences(
            |prefs| {
                let names = prefs
                    .visible_filters
                    .get_mut(connection)
                    .and_then(|filter| filter.schemas.get_mut(database))
                    .and_then(Option::as_mut)
                    .ok_or("Visible filter missing")?;
                names.push(name.to_owned());
                Ok(())
            },
            cx,
        );
        self.report_visibility_not_saved(connection, "Schema", result);
    }

    fn report_visibility_not_saved<E: std::fmt::Display>(&mut self, connection: &str, what: &str, result: Result<(), E>) {
        if let Err(error) = result {
            let message = format!("{what} created, but visibility could not be saved: {error}");
            self.report_warning(Area::Admin, Some(connection), &message);
            self.sidebar.notice = Some(message);
        }
    }

    /// A schema (PostgreSQL) shows up in its database, a database (the others) in its connection.
    fn refresh_after_namespace_created(&mut self, origin: &TableOrigin, kind: NamespaceKind, name: &str, cx: &mut Context<Self>) {
        let TableOrigin { connection, database, .. } = origin;
        let connection_node = NavigatorNodeId::Connection { connection: connection.clone() };
        let (parent, created) = match kind {
            NamespaceKind::Schema => (
                NavigatorNodeId::Database { connection: connection.clone(), database: database.clone() },
                NavigatorNodeId::Schema { connection: connection.clone(), database: database.clone(), schema: name.to_owned() },
            ),
            NamespaceKind::Database => (connection_node.clone(), NavigatorNodeId::Database { connection: connection.clone(), database: name.to_owned() }),
        };
        match kind {
            NamespaceKind::Database => self.make_created_database_visible(connection, name, cx),
            NamespaceKind::Schema => self.make_created_schema_visible(connection, database, name, cx),
        }
        self.reload_navigator_node(&parent, cx);
        let mut path = vec![connection_node];
        if kind == NamespaceKind::Schema {
            path.push(parent);
        }
        path.push(created);
        self.reveal_path_in_sidebar(path, cx);
    }

    /// A dropped schema (PostgreSQL, DuckDB, SQL Server) leaves its database's list, a dropped database its connection's.
    fn refresh_after_namespace_dropped(&mut self, origin: &TableOrigin, kind: NamespaceKind, cx: &mut Context<Self>) {
        let TableOrigin { connection, database, .. } = origin;
        let parent = match kind {
            NamespaceKind::Schema => NavigatorNodeId::Database { connection: connection.clone(), database: database.clone() },
            NamespaceKind::Database => NavigatorNodeId::Connection { connection: connection.clone() },
        };
        self.reload_navigator_node(&parent, cx);
        self.navigator.select_visible(&parent, false, false);
    }

    /// The schema or database `name` of `origin`'s connection is dropped, or renamed (`renamed`): what is cached under the old
    /// name is forgotten, and the tabs open on it stay (they may hold work) with a notice that says so.
    fn namespace_gone(&mut self, origin: &TableOrigin, kind: NamespaceKind, name: &str, renamed: bool) {
        let TableOrigin { connection, database, .. } = origin;
        let in_it = |tab_connection: &str, tab_database: &str, tab_schema: Option<&str>| {
            tab_connection == connection && if kind == NamespaceKind::Database { tab_database == name } else { tab_database == database && tab_schema == Some(name) }
        };
        self.schema_columns.forget(|key| in_it(&key.connection, &key.database, Some(&key.schema)), None);
        let open = self.workspace.tabs().iter().filter(|tab| in_it(&tab.connection_id, &tab.database, tab.schema.as_deref())).count();
        if open > 0 {
            self.sidebar.notice = Some(if renamed {
                t!("menu.tabs_of_renamed_namespace", count = open, name = name).into_owned()
            } else {
                t!("menu.tabs_of_dropped_namespace", count = open, name = name).into_owned()
            });
        }
    }

    /// The table-data (and materialized view source) tabs that show `object` of `origin`'s namespace.
    fn tabs_of_object(&self, origin: &TableOrigin, object: &str) -> Vec<u64> {
        self.workspace
            .tabs()
            .iter()
            .filter(|tab| {
                let same_place = tab.connection_id == origin.connection
                    && tab.database == origin.database
                    && tab.schema.as_deref().unwrap_or_default() == origin.schema;
                let table_data = tab.query_mode.is_table_data() && tab.collection == object;
                let source = tab.kind == TabKind::Source
                    && tab.source.as_ref().is_some_and(|source| source.name == object && source.kind == SchemaObjectKind::MaterializedView);
                same_place && (table_data || source)
            })
            .map(|tab| tab.id)
            .collect()
    }

    /// Whether closing or retargeting the tab would lose something the user has not saved: staged
    /// row edits, a structure draft of its Properties, statements in an open transaction.
    fn tab_has_unsaved_work(&self, tab_id: u64, cx: &gpui::App) -> bool {
        self.workspace.tab_has_staged_changes(tab_id)
            || self.structure_draft_count(tab_id, cx) > 0
            || !self.open_transaction_tabs([tab_id]).is_empty()
    }

    /// Closes the tabs showing the dropped `object`; those with unsaved work stay. Returns how many stayed.
    fn close_tabs_of_object(&mut self, origin: &TableOrigin, object: &str, cx: &mut Context<Self>) -> usize {
        let (stay, close): (Vec<u64>, Vec<u64>) = self.tabs_of_object(origin, object).into_iter().partition(|id| self.tab_has_unsaved_work(*id, cx));
        if !close.is_empty() {
            self.close_tabs_with(&close, None, false, cx);
        }
        stay.len()
    }

    /// Points the table-data tabs of `from` at `to` (title, statement, columns, rows); a source tab
    /// of a materialized view shows a definition that no longer matches its name, so it closes.
    fn retarget_tabs_of_object(&mut self, origin: &TableOrigin, from: &str, to: &str, cx: &mut Context<Self>) {
        let dialect = self.sql_dialect_for_connection(&origin.connection).unwrap_or(crate::sql_table::SqlDialect::POSTGRES);
        let (data, sources): (Vec<u64>, Vec<u64>) = self
            .tabs_of_object(origin, from)
            .into_iter()
            .filter(|id| !self.tab_has_unsaved_work(*id, cx))
            .partition(|id| self.workspace.tab(*id).is_some_and(|tab| tab.kind != TabKind::Source));
        for id in data {
            if let Some(tab) = self.workspace.tab_mut(id) {
                if tab.title == from {
                    tab.title = to.to_owned();
                }
                tab.collection = to.to_owned();
                tab.sql = crate::sql_table::base_select(dialect, Some(&origin.schema), to).unwrap_or_default();
            }
        }
        if !sources.is_empty() {
            self.close_tabs_with(&sources, None, false, cx);
        }
        let renamed = TableOrigin { object: to.to_owned(), ..origin.clone() };
        self.refresh_table_tabs_after_apply(&renamed, cx);
    }
}

fn group_node(connection: &str, database: &str, schema: &str, group: ObjectGroup) -> NavigatorNodeId {
    navigator::object_group_id(connection, database, schema, group)
}

/// The table or view `origin` names, as a change names it.
fn object_table(context: &EditContext, origin: &TableOrigin) -> TableId {
    context.scope.table_id(&origin.database, Some(origin.schema.as_str()).filter(|schema| !schema.is_empty()), &origin.object)
}

/// Where a name lands: the schema (or database) its qualifier names, else the namespace of the tab
/// (`database`, `schema`; anywhere when the tab's database is not known) against `node_database`, `node_schema`.
fn lands_in(database: &str, schema: &str, node_database: &str, node_schema: &str, qualifier: Option<&String>) -> bool {
    match qualifier {
        Some(qualifier) => (node_database == database && node_schema.eq_ignore_ascii_case(qualifier)) || node_database.eq_ignore_ascii_case(qualifier),
        None => database.is_empty() || (node_database == database && (schema.is_empty() || node_schema == schema)),
    }
}

/// The loaded folders of the connection of `namespace` that statements with `targets` changed: the groups of
/// objects they name, the Indexes folders for an index, the schemas of the database for a schema (`schema_level`: the
/// dialect lists schemas under a database; else a schema is a database) and the databases of the connection.
/// Only folders that are loaded (or loading) are named, so nothing that was not listed is loaded.
pub(in crate::app) fn ddl_reload_nodes(navigator: &crate::navigator::NavigatorState, namespace: &super::data_transfer::Namespace, targets: &[DdlTarget], schema_level: bool) -> Vec<NavigatorNodeId> {
    let (database, schema) = (namespace.database.as_str(), namespace.schema.as_str());
    navigator.loaded_nodes(|node| {
        if super::navigator_ui::row_connection_id(node) != Some(namespace.connection.as_str()) {
            return false;
        }
        targets.iter().any(|target| match (node, target.scope) {
            (NavigatorNodeId::ObjectGroup { database: node_database, schema: node_schema, group, .. }, DdlScope::Group(wanted)) => {
                wanted == *group && lands_in(database, schema, node_database, node_schema, target.qualifier.as_ref())
            }
            (NavigatorNodeId::TableFolder { database: node_database, schema: node_schema, folder: TableFolder::Indexes, .. }, DdlScope::Indexes) => {
                lands_in(database, schema, node_database, node_schema, target.qualifier.as_ref())
            }
            (NavigatorNodeId::Database { database: node_database, .. }, DdlScope::Schema) => schema_level && (database.is_empty() || node_database == database),
            (NavigatorNodeId::Connection { .. }, DdlScope::Database) => true,
            (NavigatorNodeId::Connection { .. }, DdlScope::Schema) => !schema_level,
            _ => false,
        })
    })
}
