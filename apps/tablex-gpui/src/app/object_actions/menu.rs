//! The navigator rows' object-action menu entries: which rows offer which action, and the
//! entries themselves (the same element items the MongoDB menu uses: a stable debug selector per
//! entry and the danger color on the destructive ones).

use gpui::WeakEntity;
use gpui_component::menu::PopupMenu;

use super::super::mongo_admin_view::{entry_item, glyph, Entry};
use super::super::navigator_ui::SidebarGlyph;
use super::super::*;
use super::create_templates::CreateKind;
use super::super::structure_edit::apply::TableOrigin;
use crate::navigator::KindOfObject;
use crate::sql_ddl::{dialect_for, MaintenanceOp, MaintenanceScope, NamespaceKind};

/// What a table-like navigator row is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum ObjectKind {
    Table,
    View,
    MaterializedView,
}

impl ObjectKind {
    pub(in crate::app) fn of(kind: Option<KindOfObject>) -> Option<Self> {
        match kind {
            Some(KindOfObject::Table) | None => Some(Self::Table),
            Some(KindOfObject::View) => Some(Self::View),
            Some(KindOfObject::MaterializedView) => Some(Self::MaterializedView),
            // A MariaDB sequence is dropped and renamed with its own statements.
            Some(KindOfObject::Sequence) => None,
        }
    }

    pub(in crate::app) fn noun(self) -> &'static str {
        match self {
            Self::Table => "table",
            Self::View => "view",
            Self::MaterializedView => "materialized view",
        }
    }

    /// The navigator group that lists it.
    pub(in crate::app) fn group(self) -> ObjectGroup {
        match self {
            Self::Table => ObjectGroup::Tables,
            Self::View => ObjectGroup::Views,
            Self::MaterializedView => ObjectGroup::MaterializedViews,
        }
    }
}

/// One entry of the object-action part of a row's menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum ObjectMenuItem {
    /// Remember the table (the tables selected beside it) for a Paste on another connection.
    CopyObjects,
    /// Open the Data Transfer on the tables copied before, into this connection, database or schema.
    PasteObjects,
    /// The DDL of the two tables or views selected, as a diff.
    CompareDdl,
    /// The DDL of the table or view against another one picked in the Go to Object dialog.
    CompareDdlWith,
    /// The two schemas selected, compared (Schema Compare).
    CompareSchemas,
    /// The schema or database against another one picked in the Go to Object dialog.
    CompareSchemaWith,
    /// Keep the row in the Bookmarks section of the tree.
    /// Search the tables of the schema (or database) for a value.
    FindData,
    /// The rows of the table against the rows of another table (Data Compare).
    CompareData,
    /// A query drawn as tables, joins and a grid (Build Query).
    BuildQuery,
    AddBookmark,
    NewTable,
    /// Load a file into the table (on a table row) or into a new one (on a namespace).
    ImportData,
    /// Fill the table with made-up rows (Generate Test Data).
    GenerateTestData,
    /// Statistics of each column of the table or view (Column Profile).
    ProfileTable,
    /// The keys declared in tablex only (never sent to the server) on the table or view.
    VirtualKeys,
    /// Copy the rows of the table (or of the tables of a schema) into tables of a connection.
    TransferData,
    /// Write the rows of the table (or of the tables of a schema) to files.
    ExportData,
    /// The tables, views and columns of the schema (or database) written to a Markdown or HTML file.
    DataDictionary,
    /// Run a `.sql` file on the namespace.
    RunSqlFile,
    /// The table or view written as a type of a programming language.
    GenerateCode,
    /// What the table, view or column uses and what uses it.
    Dependencies,
    /// Back the database up with the server's native tool (a table row: that table).
    Backup,
    /// Restore a backup into the database with the server's native tool.
    Restore,
    NewNamespace(NamespaceKind),
    Truncate,
    /// A copy of the table under another name, with its indexes and keys (and its rows when asked).
    DuplicateTable,
    Rename(ObjectKind),
    Drop(ObjectKind),
    /// Rename the schema or the database (PostgreSQL, ClickHouse, SQL Server: where the dialect has it).
    RenameNamespace(NamespaceKind),
    /// Drop the schema or the database.
    DropNamespace(NamespaceKind),
    RenameColumn,
    DropColumn,
    /// PostgreSQL: `ALTER TABLE parent DETACH PARTITION child` (the partition stays as a table).
    DetachPartition,
    /// PostgreSQL: a table becomes a partition of the table.
    AttachPartition,
    /// PostgreSQL: a new table that is a partition of the table.
    CreatePartition,
    /// A partition: PostgreSQL drops its table, MySQL and MariaDB drop it from the table.
    DropPartition,
    /// MySQL, MariaDB: empty one partition.
    TruncatePartition,
    /// MySQL, MariaDB: a new partition of a RANGE or LIST table.
    AddPartition,
    /// MariaDB 10.7+: a partition becomes a table of its own.
    ConvertPartition,
}

impl ObjectMenuItem {
    /// The label on a row that is part of a selection of several (`several`) or not.
    pub(in crate::app) fn label_for(self, several: bool) -> std::borrow::Cow<'static, str> {
        match self {
            Self::CopyObjects if several => t!("menu.copy_tables"),
            Self::Truncate if several => t!("menu.truncate_tables"),
            Self::Drop(ObjectKind::Table) if several => t!("menu.drop_tables"),
            Self::Drop(ObjectKind::View) if several => t!("menu.drop_views"),
            Self::Drop(ObjectKind::MaterializedView) if several => t!("menu.drop_materialized_views"),
            _ => self.label(),
        }
    }

    fn label(self) -> std::borrow::Cow<'static, str> {
        match self {
            Self::CopyObjects => t!("menu.copy_table"),
            Self::PasteObjects => t!("menu.paste"),
            Self::CompareDdl => t!("menu.compare_ddl"),
            Self::CompareDdlWith => t!("menu.compare_ddl_with"),
            Self::CompareSchemas => t!("schema_compare.menu_pair"),
            Self::CompareSchemaWith => t!("schema_compare.menu_with"),
            Self::FindData => t!("find_data.menu"),
            Self::CompareData => t!("data_compare.menu"),
            Self::BuildQuery => t!("query_builder.menu"),
            Self::AddBookmark => t!("menu.add_bookmark"),
            Self::NewTable => t!("menu.new_table"),
            Self::ImportData => t!("menu.import_data"),
            Self::GenerateTestData => t!("menu.generate_test_data"),
            Self::ProfileTable => t!("profile.menu_table"),
            Self::VirtualKeys => t!("virtual_keys.menu"),
            Self::TransferData => t!("menu.transfer_data"),
            Self::ExportData => t!("menu.export_data"),
            Self::DataDictionary => t!("menu.export_data_dictionary"),
            Self::RunSqlFile => t!("menu.run_sql_file"),
            Self::GenerateCode => t!("codegen.menu"),
            Self::Dependencies => t!("deps.menu"),
            Self::Backup => t!("menu.backup"),
            Self::Restore => t!("menu.restore"),
            Self::NewNamespace(NamespaceKind::Schema) => t!("menu.new_schema"),
            Self::NewNamespace(NamespaceKind::Database) => t!("menu.new_database"),
            Self::Truncate => t!("menu.truncate_table"),
            Self::DuplicateTable => t!("menu.duplicate_table"),
            Self::Rename(ObjectKind::Table) => t!("menu.rename_table"),
            Self::Rename(ObjectKind::View) => t!("menu.rename_view"),
            Self::Rename(ObjectKind::MaterializedView) => t!("menu.rename_materialized_view"),
            Self::Drop(ObjectKind::Table) => t!("menu.drop_table"),
            Self::Drop(ObjectKind::View) => t!("menu.drop_view"),
            Self::Drop(ObjectKind::MaterializedView) => t!("menu.drop_materialized_view"),
            Self::RenameNamespace(NamespaceKind::Schema) => t!("menu.rename_schema"),
            Self::RenameNamespace(NamespaceKind::Database) => t!("menu.rename_database"),
            Self::DropNamespace(NamespaceKind::Schema) => t!("menu.drop_schema"),
            Self::DropNamespace(NamespaceKind::Database) => t!("menu.drop_database_item"),
            Self::RenameColumn => t!("menu.rename_column"),
            Self::DropColumn => t!("menu.drop_column"),
            Self::DetachPartition => t!("ddl.detach_partition"),
            Self::AttachPartition => t!("ddl.attach_partition"),
            Self::CreatePartition => t!("ddl.create_partition"),
            Self::DropPartition => t!("ddl.drop_partition"),
            Self::TruncatePartition => t!("ddl.truncate_partition"),
            Self::AddPartition => t!("ddl.add_partition"),
            Self::ConvertPartition => t!("ddl.convert_partition"),
        }
    }

    pub(in crate::app) fn selector(self) -> &'static str {
        match self {
            Self::CopyObjects => "object-menu-copy",
            Self::PasteObjects => "object-menu-paste",
            Self::CompareDdl => "object-menu-compare",
            Self::CompareDdlWith => "object-menu-compare-with",
            Self::CompareSchemas => "object-menu-compare-schemas",
            Self::CompareSchemaWith => "object-menu-compare-schema-with",
            Self::FindData => "object-menu-find-data",
            Self::CompareData => "object-menu-compare-data",
            Self::BuildQuery => "object-menu-build-query",
            Self::AddBookmark => "object-menu-add-bookmark",
            Self::NewTable => "object-menu-new-table",
            Self::ImportData => "object-menu-import",
            Self::GenerateTestData => "object-menu-generate-data",
            Self::ProfileTable => "object-menu-profile",
            Self::VirtualKeys => "object-menu-virtual-keys",
            Self::TransferData => "object-menu-transfer",
            Self::ExportData => "object-menu-export",
            Self::DataDictionary => "object-menu-data-dictionary",
            Self::RunSqlFile => "object-menu-run-file",
            Self::GenerateCode => "object-menu-generate-code",
            Self::Dependencies => "object-menu-dependencies",
            Self::Backup => "object-menu-backup",
            Self::Restore => "object-menu-restore",
            Self::NewNamespace(NamespaceKind::Schema) => "object-menu-new-schema",
            Self::NewNamespace(NamespaceKind::Database) => "object-menu-new-database",
            Self::Truncate => "object-menu-truncate",
            Self::DuplicateTable => "object-menu-duplicate",
            Self::Rename(_) | Self::RenameNamespace(_) | Self::RenameColumn => "object-menu-rename",
            Self::Drop(_) | Self::DropNamespace(_) | Self::DropColumn => "object-menu-drop",
            Self::DetachPartition => "object-menu-partition-detach",
            Self::AttachPartition => "object-menu-partition-attach",
            Self::CreatePartition => "object-menu-partition-create",
            Self::DropPartition => "object-menu-partition-drop",
            Self::TruncatePartition => "object-menu-partition-truncate",
            Self::AddPartition => "object-menu-partition-add",
            Self::ConvertPartition => "object-menu-partition-convert",
        }
    }

    fn icon(self) -> Icon {
        match self {
            Self::CopyObjects => glyph(SidebarGlyph::Copy),
            Self::PasteObjects => Icon::empty().path("icons/clipboard-paste.svg").size(px(12.0)),
            Self::CompareDdl | Self::CompareDdlWith | Self::CompareSchemas | Self::CompareSchemaWith | Self::CompareData => Icon::empty().path("icons/git-compare.svg").size(px(12.0)),
            Self::FindData => Icon::empty().path("icons/search.svg").size(px(12.0)),
            Self::BuildQuery => Icon::empty().path("icons/network.svg").size(px(12.0)),
            Self::AddBookmark => Icon::empty().path("icons/bookmark.svg").size(px(12.0)),
            Self::NewTable => glyph(SidebarGlyph::Table),
            Self::ImportData => Icon::empty().path("icons/folder-input.svg").size(px(12.0)),
            Self::GenerateTestData => Icon::empty().path("icons/table-properties.svg").size(px(12.0)),
            Self::ProfileTable => Icon::empty().path("icons/chart-column-big.svg").size(px(12.0)),
            Self::VirtualKeys => Icon::empty().path("icons/link.svg").size(px(12.0)),
            Self::TransferData => Icon::empty().path("icons/arrow-left-right.svg").size(px(12.0)),
            Self::ExportData | Self::DataDictionary => Icon::empty().path("icons/download.svg").size(px(12.0)),
            Self::RunSqlFile => Icon::empty().path("icons/play.svg").size(px(12.0)),
            Self::GenerateCode => Icon::empty().path("icons/braces.svg").size(px(12.0)),
            Self::Dependencies => Icon::empty().path("icons/network.svg").size(px(12.0)),
            Self::Backup => Icon::empty().path("icons/download.svg").size(px(12.0)),
            Self::Restore => Icon::empty().path("icons/upload.svg").size(px(12.0)),
            Self::NewNamespace(_) => glyph(SidebarGlyph::Database),
            Self::Truncate => Icon::empty().path("icons/eraser.svg").size(px(12.0)),
            Self::DuplicateTable => glyph(SidebarGlyph::CopyPlus),
            Self::Rename(_) | Self::RenameNamespace(_) | Self::RenameColumn => glyph(SidebarGlyph::Edit),
            Self::Drop(_) | Self::DropNamespace(_) | Self::DropColumn | Self::DropPartition => glyph(SidebarGlyph::Trash),
            Self::DetachPartition | Self::ConvertPartition => Icon::empty().path("icons/minus.svg").size(px(12.0)),
            Self::AttachPartition | Self::CreatePartition | Self::AddPartition => Icon::empty().path("icons/plus.svg").size(px(12.0)),
            Self::TruncatePartition => Icon::empty().path("icons/eraser.svg").size(px(12.0)),
        }
    }

    fn destructive(self) -> bool {
        matches!(self, Self::Truncate | Self::Drop(_) | Self::DropNamespace(_) | Self::DropColumn | Self::DropPartition | Self::TruncatePartition)
    }
}

/// The object-action entries of the row `id`, each opening its flow in `root`; after a separator
/// when the menu already has entries. Asked when the menu opens, not when the row is drawn.
pub(in crate::app) fn append_object_items(
    menu: PopupMenu,
    root: WeakEntity<AppRoot>,
    id: &NavigatorNodeId,
    after_entries: bool,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let menu = append_object_actions(menu, root.clone(), id, after_entries, window, cx);
    // Elasticsearch and OpenSearch: requests in a new tab, for what the SQL DDL of the others does.
    let (menu, after_entries) = super::search::append_search_items(menu, root.clone(), id, after_entries, cx);
    // Kafka: commands in a new tab, for what the SQL DDL of the others does.
    let (menu, _) = super::kafka::append_kafka_items(menu, root.clone(), id, after_entries, cx);
    // Last, so the entries above keep their places.
    super::super::results::diagram::named::append_diagram_items(menu, root, id, window, cx)
}

fn append_object_actions(
    menu: PopupMenu,
    root: WeakEntity<AppRoot>,
    id: &NavigatorNodeId,
    after_entries: bool,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let items = root.update(cx, |this, _| this.object_menu_items(id)).unwrap_or_default();
    let generate = root.update(cx, |this, _| this.generate_sql_kinds(id)).unwrap_or_default();
    let creates = root.update(cx, |this, _| this.create_menu_kinds(id)).unwrap_or_default();
    let maintenance = root.update(cx, |this, _| this.maintenance_ops_of(id)).unwrap_or_default();
    if items.is_empty() && generate.is_empty() && creates.is_empty() && maintenance.is_empty() {
        return menu;
    }
    let menu = if after_entries { menu.separator() } else { menu };
    // Generate SQL: a statement for the table (a SELECT for a view) in a new SQL tab.
    let menu = if generate.is_empty() {
        menu
    } else {
        let (generate_root, generate_id) = (root.clone(), id.clone());
        menu.submenu(t!("menu.generate_sql"), window, cx, move |submenu, _, _| {
            generate.iter().fold(submenu, |submenu, &kind| {
                let (root, id) = (generate_root.clone(), generate_id.clone());
                submenu.item(entry_item(
                    Entry { selector: kind.selector(), label: kind.label().into(), icon: kind.icon(), disabled: None, destructive: false },
                    move |_, app| {
                        let _ = root.update(app, |this, cx| this.open_generated_sql(kind, &id, cx));
                    },
                ))
            })
        })
    };
    // Paste is there to be found: greyed out, and saying why, until something was copied.
    let pasteable = root.update(cx, |this, _| this.tree_clipboard_filled()).unwrap_or(false);
    // Copy copies the whole selection when the row is part of one.
    let several = root.update(cx, |this, _| this.navigator.selected_ids().len() > 1 && this.navigator.selected_ids().contains(id)).unwrap_or(false);
    let menu = items.into_iter().fold(menu, |menu, item| {
        let (root, id) = (root.clone(), id.clone());
        let disabled = (item == ObjectMenuItem::PasteObjects && !pasteable).then(|| t!("menu.paste_tables_empty"));
        let label = item.label_for(several);
        menu.item(entry_item(
            Entry { selector: item.selector(), label, icon: item.icon(), disabled, destructive: item.destructive() },
            move |window, app| {
                let _ = root.update(app, |this, cx| this.run_object_menu_item(item, &id, window, cx));
            },
        ))
    });
    // Maintenance: VACUUM, ANALYZE, OPTIMIZE, ... of the row (or of the tables selected with it), run in a SQL tab.
    let menu = if maintenance.is_empty() {
        menu
    } else {
        let (maintenance_root, maintenance_id) = (root.clone(), id.clone());
        menu.submenu(t!("menu.maintenance"), window, cx, move |submenu, _, _| {
            maintenance.iter().fold(submenu, |submenu, &op| {
                let (root, id) = (maintenance_root.clone(), maintenance_id.clone());
                submenu.item(entry_item(
                    Entry { selector: op.selector(), label: op.label(), icon: Icon::empty().path("icons/settings-2.svg").size(px(12.0)), disabled: None, destructive: false },
                    move |_, app| {
                        let _ = root.update(app, |this, cx| this.run_maintenance(op, &id, cx));
                    },
                ))
            })
        })
    };
    // New view, function, index, ...: a template in a new SQL tab. A folder or a table's folder offers
    // its own entry; a schema, a database or a table row the lot, in a submenu.
    if creates.is_empty() {
        return menu;
    }
    let create_item = {
        let (root, id) = (root.clone(), id.clone());
        move |kind: CreateKind| {
            let (root, id) = (root.clone(), id.clone());
            entry_item(Entry { selector: kind.selector(), label: kind.label(), icon: kind.icon(), disabled: None, destructive: false }, move |_, app| {
                let _ = root.update(app, |this, cx| this.open_create_template(kind, &id, cx));
            })
        }
    };
    if matches!(id, NavigatorNodeId::ObjectGroup { .. } | NavigatorNodeId::TableFolder { .. }) {
        return creates.into_iter().fold(menu, |menu, kind| menu.item(create_item(kind)));
    }
    menu.submenu(t!("menu.new_object"), window, cx, move |submenu, _, _| creates.iter().fold(submenu, |submenu, &kind| submenu.item(create_item(kind))))
}

impl AppRoot {
    /// The object actions the row `id` offers, by what its connection's dialect can do. Nothing for
    /// a connection that is not SQL.
    pub(in crate::app) fn object_menu_items(&self, id: &NavigatorNodeId) -> Vec<ObjectMenuItem> {
        let mut items = self.object_menu_items_of_dialect(id);
        // N/A on Cassandra and ScyllaDB: CQL has no `INSERT .. SELECT`, no subquery, no multi-row `INSERT` and no rename of a table, so a
        // transfer, an export, an import, generated test data and a duplicate of a table cannot be written for it.
        let cassandra = match id {
            NavigatorNodeId::Database { connection, .. }
            | NavigatorNodeId::Schema { connection, .. }
            | NavigatorNodeId::ObjectGroup { connection, .. }
            | NavigatorNodeId::Object { connection, .. } => self.saved_connections.iter().any(|saved| saved.matches_id(connection) && saved.kind == crate::connections::ConnectionKind::Cassandra),
            _ => false,
        };
        if cassandra {
            items.retain(|item| {
                !matches!(
                    item,
                    ObjectMenuItem::ExportData
                        | ObjectMenuItem::TransferData
                        | ObjectMenuItem::ImportData
                        | ObjectMenuItem::GenerateTestData
                        | ObjectMenuItem::DuplicateTable
                        | ObjectMenuItem::PasteObjects
                        | ObjectMenuItem::CopyObjects
                        | ObjectMenuItem::Rename(ObjectKind::Table)
                )
            });
        }
        items
    }

    fn object_menu_items_of_dialect(&self, id: &NavigatorNodeId) -> Vec<ObjectMenuItem> {
        if matches!(id, NavigatorNodeId::TableItem { folder: crate::navigator::TableFolder::Partitions, .. } | NavigatorNodeId::TableFolder { folder: crate::navigator::TableFolder::Partitions, .. }) {
            return self.partition_menu_items(id);
        }
        let connection = match id {
            NavigatorNodeId::Database { connection, .. }
            | NavigatorNodeId::Schema { connection, .. }
            | NavigatorNodeId::ObjectGroup { connection, .. }
            | NavigatorNodeId::Column { connection, .. }
            | NavigatorNodeId::Object { connection, .. } => connection,
            _ => return Vec::new(),
        };
        let Some(dialect) = self.saved_connections.iter().find(|saved| saved.matches_id(connection)).and_then(|saved| dialect_for(saved.kind)) else {
            return Vec::new();
        };
        let caps = dialect.object_capabilities();
        let namespaces = caps.create_namespace.iter().copied().map(ObjectMenuItem::NewNamespace);
        // The native tools of PostgreSQL, MySQL and MariaDB.
        let backup = self.backup_supported(connection);
        // Two selected tables or views compare as they are; one is compared with another picked in a dialog.
        let compare = if self.compare_pair(id).is_some() { ObjectMenuItem::CompareDdl } else { ObjectMenuItem::CompareDdlWith };
        // A schema (or a database, where the engine has no schemas) compares with another one.
        let find_data = self.find_data_namespace_of(id).map(|_| ObjectMenuItem::FindData);
        let build_query = self.query_builder_start_of(id).map(|_| ObjectMenuItem::BuildQuery);
        let profile = self.profile_target_of(id).map(|_| ObjectMenuItem::ProfileTable);
        let virtual_keys = self.virtual_keys_target_of(id).map(|_| ObjectMenuItem::VirtualKeys);
        let dependencies = self.dependencies_origin_of(id).map(|_| ObjectMenuItem::Dependencies);
        let data_dictionary = self.data_dictionary_scope_of(id).map(|_| ObjectMenuItem::DataDictionary);
        let compare_schema = self.schema_compare_namespace_of(id).map(|_| if self.schema_compare_pair(id).is_some() { ObjectMenuItem::CompareSchemas } else { ObjectMenuItem::CompareSchemaWith });
        // The namespace's own Rename and Drop, where the dialect has them for this kind of row.
        let namespace_kind = match id {
            NavigatorNodeId::Schema { .. } => Some(NamespaceKind::Schema),
            NavigatorNodeId::Database { .. } => Some(NamespaceKind::Database),
            _ => None,
        };
        let rename_namespace = namespace_kind.filter(|kind| caps.rename_namespace.contains(kind)).map(ObjectMenuItem::RenameNamespace);
        let drop_namespace = namespace_kind.filter(|kind| caps.drop_namespace.contains(kind)).map(ObjectMenuItem::DropNamespace);
        // Several rows selected: the actions that take them all, only when they are the same kind of object in one namespace.
        let selected_several = self.navigator.selected_ids().len() > 1 && self.navigator.selected_ids().contains(id);
        let bulk = self.bulk_selection(id);
        if selected_several && matches!(id, NavigatorNodeId::Object { .. }) {
            let pair = self.compare_pair(id).map(|_| ObjectMenuItem::CompareDdl);
            return match bulk {
                Some((_, ObjectKind::Table, _)) => [ObjectMenuItem::CopyObjects]
                    .into_iter()
                    .chain(pair)
                    .chain([ObjectMenuItem::ExportData, ObjectMenuItem::TransferData, ObjectMenuItem::Truncate, ObjectMenuItem::Drop(ObjectKind::Table)])
                    .collect(),
                Some((_, kind, _)) => [ObjectMenuItem::CopyObjects].into_iter().chain(pair).chain([ObjectMenuItem::Drop(kind)]).collect(),
                // Mixed kinds or namespaces: nothing destructive acts on one row of a selection of several.
                None => [ObjectMenuItem::CopyObjects].into_iter().chain(pair).collect(),
            };
        }
        match id {
            NavigatorNodeId::Column { database, schema, object, .. } => {
                let table = NavigatorNodeId::Object { connection: connection.clone(), database: database.clone(), schema: schema.clone(), object: object.clone() };
                // A view's columns are not edited with ALTER TABLE.
                let editable = matches!(ObjectKind::of(self.navigator.object_kind(&table)), Some(ObjectKind::Table));
                editable.then_some([ObjectMenuItem::RenameColumn, ObjectMenuItem::DropColumn]).into_iter().flatten().chain(dependencies).collect()
            }
            NavigatorNodeId::Object { .. } => match ObjectKind::of(self.navigator.object_kind(id)) {
                Some(ObjectKind::Table) => [ObjectMenuItem::CopyObjects, compare]
                    .into_iter()
                    .chain(self.data_compare_table_of(id).map(|_| ObjectMenuItem::CompareData))
                    .chain([ObjectMenuItem::AddBookmark, ObjectMenuItem::ExportData, ObjectMenuItem::TransferData, ObjectMenuItem::ImportData])
                    .chain(self.mock_data_table_of(id).map(|_| ObjectMenuItem::GenerateTestData))
                    .chain(profile)
                    .chain(virtual_keys)
                    .chain(build_query)
                    .chain([ObjectMenuItem::GenerateCode])
                    .chain(dependencies)
                    .chain(backup.then_some(ObjectMenuItem::Backup))
                    .chain([ObjectMenuItem::DuplicateTable, ObjectMenuItem::Truncate, ObjectMenuItem::Rename(ObjectKind::Table), ObjectMenuItem::Drop(ObjectKind::Table)])
                    .collect(),
                Some(kind) => [ObjectMenuItem::CopyObjects, compare, ObjectMenuItem::AddBookmark]
                    .into_iter()
                    .chain(profile)
                    .chain(virtual_keys)
                    .chain(build_query)
                    .chain([ObjectMenuItem::GenerateCode])
                    .chain(dependencies)
                    .chain(caps.rename_view.then_some(ObjectMenuItem::Rename(kind)))
                    .chain([ObjectMenuItem::Drop(kind)])
                    .collect(),
                None => Vec::new(),
            },
            NavigatorNodeId::ObjectGroup { group: ObjectGroup::Tables, .. } => [ObjectMenuItem::NewTable, ObjectMenuItem::ExportData, ObjectMenuItem::TransferData, ObjectMenuItem::ImportData, ObjectMenuItem::PasteObjects, ObjectMenuItem::RunSqlFile]
                .into_iter()
                .chain(backup.then_some([ObjectMenuItem::Backup, ObjectMenuItem::Restore]).into_iter().flatten())
                .collect(),
            NavigatorNodeId::ObjectGroup { .. } => Vec::new(),
            _ => [ObjectMenuItem::AddBookmark, ObjectMenuItem::NewTable, ObjectMenuItem::ExportData, ObjectMenuItem::TransferData, ObjectMenuItem::ImportData, ObjectMenuItem::PasteObjects, ObjectMenuItem::RunSqlFile]
                .into_iter()
                .chain(compare_schema)
                .chain(find_data)
                .chain(build_query)
                .chain(data_dictionary)
                .chain(backup.then_some([ObjectMenuItem::Backup, ObjectMenuItem::Restore]).into_iter().flatten())
                .chain(namespaces)
                .chain(rename_namespace)
                .chain(drop_namespace)
                .collect(),
        }
    }

    /// The rows an object action on `id` takes together: when `id` is one of several selected objects of one kind
    /// (tables, views or materialized views) of one namespace, the namespace as an origin (its `object` is the first
    /// row's), that kind and the names in the order the tree shows them. `None`: a single row, or a selection that
    /// mixes kinds, namespaces or connections (the apply session is one database's).
    pub(in crate::app) fn bulk_selection(&self, id: &NavigatorNodeId) -> Option<(TableOrigin, ObjectKind, Vec<String>)> {
        let selected = self.navigator.selected_ids();
        if selected.len() < 2 || !selected.contains(id) {
            return None;
        }
        let rows = self.navigator.selection_in_visible_order();
        let NavigatorNodeId::Object { connection, database, schema, .. } = id else { return None };
        let kind = ObjectKind::of(self.navigator.object_kind(id))?;
        let mut names = Vec::with_capacity(rows.len());
        for row in &rows {
            match row {
                NavigatorNodeId::Object { connection: c, database: d, schema: s, object }
                    if c == connection && d == database && s == schema && ObjectKind::of(self.navigator.object_kind(row)) == Some(kind) =>
                {
                    names.push(object.clone());
                }
                _ => return None,
            }
        }
        let origin = TableOrigin { connection: connection.clone(), database: database.clone(), schema: schema.clone(), object: names.first().cloned().unwrap_or_default() };
        Some((origin, kind, names))
    }

    /// The Maintenance operations the row `id` offers (the tables selected with it count as one run): its dialect's
    /// for a table, a schema or a database. Nothing for a view, a connection that is not SQL, or a dialect without any.
    pub(in crate::app) fn maintenance_ops_of(&self, id: &NavigatorNodeId) -> Vec<MaintenanceOp> {
        let Some((connection, scope)) = (match id {
            NavigatorNodeId::Object { connection, .. } => Some((connection, MaintenanceScope::Table)),
            NavigatorNodeId::Schema { connection, .. } => Some((connection, MaintenanceScope::Schema)),
            NavigatorNodeId::Database { connection, .. } => Some((connection, MaintenanceScope::Database)),
            _ => None,
        }) else {
            return Vec::new();
        };
        if scope == MaintenanceScope::Table {
            let table = ObjectKind::of(self.navigator.object_kind(id)) == Some(ObjectKind::Table);
            let selected_several = self.navigator.selected_ids().len() > 1 && self.navigator.selected_ids().contains(id);
            // A selection of several that is not tables of one namespace has nothing to run it on.
            if !table || (selected_several && self.bulk_selection(id).is_none()) {
                return Vec::new();
            }
        }
        self.saved_connections
            .iter()
            .find(|saved| saved.matches_id(connection))
            .and_then(|saved| dialect_for(saved.kind))
            .map(|dialect| dialect.maintenance_ops(scope).to_vec())
            .unwrap_or_default()
    }
}
