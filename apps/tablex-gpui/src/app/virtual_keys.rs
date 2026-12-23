//! Virtual keys in the app: the keys a user declares on a table or view that the server does not know (see
//! `crate::virtual_keys` for what they mean and `engine_storage::virtual_keys` for where they are kept).
//!
//! * The registry is read once at start and written as the user declares and removes keys, off the UI thread.
//! * A table without a real key is edited by its virtual one: [`AppRoot::apply_virtual_row_key`] marks the key's columns in the
//!   catalog of a table-data tab when its structure lands, and the edit path (which only knows `structure_columns`) takes it from
//!   there. The driver refuses a change that does not hit exactly one row and rolls the batch back; the Apply dialog says the key is
//!   virtual.
//! * The foreign-key navigation, the Properties lists and the diagrams read the virtual foreign keys through
//!   [`AppRoot::tab_virtual_foreign_keys`]; Data Compare and Generate SQL apply the key to the columns they read.
//! * "Virtual Keys…" in the context menu of a table or view opens the dialog that lists, adds and removes them.

use std::collections::HashMap;

use engine_driver_api::sql::TableProperties;
use engine_storage::virtual_keys::{Kind, VirtualKey};
use gpui::{SharedString, Subscription, WeakEntity};
use gpui_component::dialog::DialogFooter;
use gpui_component::select::{SearchableVec, Select, SelectEvent, SelectState};

use super::data_transfer::{Namespace, TableNames};
use super::structure_edit::apply::TableOrigin;
use super::*;
use crate::properties_model::PropertiesKey;
use crate::virtual_keys::{self as vk, Place};

type Names = SearchableVec<String>;
type NameSelect = SelectState<Names>;
type KindSelect = SelectState<Vec<SharedString>>;

/// The most columns one key may have in the dialog.
const MAX_COLUMNS: usize = 8;

/// The place a table-data tab shows.
fn tab_place(tab: &Tab) -> Place<'_> {
    Place { database: &tab.database, schema: tab.schema.as_deref().unwrap_or(""), table: &tab.collection }
}

impl AppRoot {
    /// Reads the stored keys once, off the UI thread, and from then on writes them as they change.
    #[cfg(not(test))]
    pub(super) fn load_virtual_keys(&mut self, cx: &mut Context<Self>) {
        self.load_virtual_keys_from(engine_storage::app_db::default_path(), cx);
    }

    /// [`Self::load_virtual_keys`] from the database at `db`.
    pub(super) fn load_virtual_keys_from(&mut self, db: std::path::PathBuf, cx: &mut Context<Self>) {
        self.virtual_keys.db = Some(db.clone());
        let task = cx.background_executor().spawn(async move { smol::unblock(move || engine_storage::virtual_keys::list_all(&db)).await });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(rows) => {
                    this.virtual_keys.set_all(rows);
                    // Tabs restored before the keys were read take them now.
                    for connection in this.virtual_keys.connections() {
                        this.virtual_keys_changed(&connection, cx);
                    }
                    cx.notify();
                }
                Err(error) => {
                    let message = format!("Could not read the virtual keys: {error}");
                    this.report_error(Area::Navigator, None, &message);
                    this.sidebar.notice = Some(message);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Marks the virtual row key of the table `tab_id` shows on `columns` (when the table has no real key and the user declared one);
    /// whether it did.
    pub(in crate::app) fn apply_virtual_row_key(&self, tab_id: u64, columns: &mut [crate::catalog::CatalogColumn]) -> bool {
        let Some(tab) = self.workspace.tab(tab_id) else { return false };
        let keys = self.virtual_keys.of(&crate::connections::storage_connection_id(&tab.connection_id));
        vk::apply_row_key(columns, keys, tab_place(tab))
    }

    /// The same for the table `place` of `connection` (Generate SQL, which describes a table of the navigator).
    pub(in crate::app) fn apply_virtual_row_key_to(&self, connection: &str, place: Place<'_>, columns: &mut [crate::catalog::CatalogColumn]) -> bool {
        vk::apply_row_key(columns, self.virtual_keys.of(&crate::connections::storage_connection_id(connection)), place)
    }

    /// The virtual foreign keys that leave the table of `tab` and the ones that reach it, named as the drivers name real ones.
    pub(in crate::app) fn tab_virtual_foreign_keys(&self, tab: &Tab) -> (Vec<crate::catalog::CatalogForeignKey>, Vec<crate::catalog::CatalogForeignKey>) {
        let keys = self.virtual_keys.of(&crate::connections::storage_connection_id(&tab.connection_id));
        if keys.is_empty() {
            return Default::default();
        }
        vk::foreign_keys(keys, tab_place(tab))
    }

    /// What the Apply dialog of `tab_id` adds when the row key of its table is a virtual one.
    pub(in crate::app) fn virtual_key_notice(&self, tab_id: u64) -> Option<String> {
        let runtime = self.workspace.runtime(tab_id).filter(|runtime| runtime.structure_virtual_key)?;
        let columns: Vec<&str> = runtime.structure_columns.iter().filter(|column| column.primary_key).map(|column| column.name.as_str()).collect();
        Some(t!("virtual_keys.apply_notice", columns = columns.join(", ")).into_owned())
    }

    /// The columns of the virtual foreign keys of the table of `tab_id` get the link icon in the grid header with the server's own,
    /// and the Foreign Keys and References lists are built again.
    pub(in crate::app) fn refresh_virtual_fk_state(&mut self, tab_id: u64) {
        let Some(tab) = self.workspace.tab(tab_id) else { return };
        let (leaving, _) = self.tab_virtual_foreign_keys(tab);
        let Some(runtime) = self.workspace.runtime_mut(tab_id) else { return };
        let props = &mut runtime.columns_panel.props;
        let mut columns: std::collections::HashSet<String> =
            props.data.iter().flat_map(|data| data.foreign_keys.iter().flatten()).flat_map(|fk| fk.columns.iter().cloned()).collect();
        columns.extend(leaving.iter().flat_map(|fk| fk.columns.iter().cloned()));
        props.fk_columns = columns;
        props.tables.remove(&crate::columns_panel::PropertiesTab::ForeignKeys);
        props.tables.remove(&crate::columns_panel::PropertiesTab::References);
        if let Some(view) = self.tab_views.get_mut(&tab_id) {
            view.detail_ui.related.invalidate();
        }
    }

    /// A key was declared or removed on `connection`: the tabs of that connection take the new row key and foreign keys.
    fn virtual_keys_changed(&mut self, connection: &str, cx: &mut Context<Self>) {
        let storage = crate::connections::storage_connection_id(connection);
        let tabs: Vec<u64> = self
            .workspace
            .tabs()
            .iter()
            .filter(|tab| tab.query_mode.is_table_data() && crate::connections::storage_connection_id(&tab.connection_id) == storage)
            .map(|tab| tab.id)
            .collect();
        for tab_id in tabs {
            let Some(runtime) = self.workspace.runtime_mut(tab_id) else { continue };
            if !runtime.structure_columns.is_empty() {
                let mut columns = std::mem::take(&mut runtime.structure_columns);
                // With a virtual key in force every flagged column came from it: the flags start over.
                if runtime.structure_virtual_key {
                    columns.iter_mut().for_each(|column| column.primary_key = false);
                }
                let applied = self.apply_virtual_row_key(tab_id, &mut columns);
                if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
                    runtime.set_structure_columns(columns);
                    runtime.structure_virtual_key = applied;
                }
            }
            self.refresh_virtual_fk_state(tab_id);
            self.notify_tab(tab_id, cx);
        }
        cx.notify();
    }

    /// Declares `key` on `connection`: it is in force at once and written to the app database off the UI thread (a write that fails
    /// takes it back and says so).
    pub(in crate::app) fn add_virtual_key(&mut self, connection: &str, key: VirtualKey, cx: &mut Context<Self>) {
        let storage = crate::connections::storage_connection_id(connection);
        let Some(db) = self.virtual_keys.db.clone() else {
            let id = self.virtual_keys.id_for(&storage, &key);
            self.virtual_keys.insert(&storage, VirtualKey { id, ..key });
            return self.virtual_keys_changed(connection, cx);
        };
        let (connection, written) = (connection.to_owned(), key.clone());
        let task = cx.background_executor().spawn(async move {
            smol::unblock(move || engine_storage::virtual_keys::add(&db, &storage, &written, connection_time())).await
        });
        let storage = crate::connections::storage_connection_id(&connection);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(id) => {
                    this.virtual_keys.insert(&storage, VirtualKey { id, ..key });
                    this.virtual_keys_changed(&connection, cx);
                }
                Err(error) => {
                    let message = t!("virtual_keys.save_failed", error = error.to_string()).into_owned();
                    this.report_error(Area::Navigator, Some(&connection), &message);
                    this.sidebar.notice = Some(message);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Removes the key `id` of `connection`.
    pub(in crate::app) fn remove_virtual_key(&mut self, connection: &str, id: i64, cx: &mut Context<Self>) {
        let storage = crate::connections::storage_connection_id(connection);
        self.virtual_keys.remove(&storage, id);
        self.virtual_keys_changed(connection, cx);
        let Some(db) = self.virtual_keys.db.clone() else { return };
        let connection = connection.to_owned();
        let task = cx.background_executor().spawn(async move { smol::unblock(move || engine_storage::virtual_keys::remove(&db, &storage, id)).await });
        cx.spawn(async move |this, cx| {
            if let Err(error) = task.await {
                let _ = this.update(cx, |this, cx| {
                    let message = t!("virtual_keys.save_failed", error = error.to_string()).into_owned();
                    this.report_error(Area::Navigator, Some(&connection), &message);
                    this.sidebar.notice = Some(message);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// The table or view a navigator row stands for, when virtual keys can be declared on it (a SQL connection; not a materialized
    /// view: nothing is edited there).
    pub(in crate::app) fn virtual_keys_target_of(&self, id: &NavigatorNodeId) -> Option<TableOrigin> {
        let NavigatorNodeId::Object { connection, .. } = id else { return None };
        if !self.find_data_supported(connection) {
            return None;
        }
        matches!(super::object_actions::ObjectKind::of(self.navigator.object_kind(id))?, super::object_actions::ObjectKind::Table | super::object_actions::ObjectKind::View)
            .then(|| self.object_origin(id))
            .flatten()
    }

    /// "Virtual Keys…": the dialog of `origin`'s keys.
    pub(in crate::app) fn open_virtual_keys_dialog(&mut self, origin: TableOrigin, window: &mut Window, cx: &mut Context<Self>) -> gpui::Entity<VirtualKeysDialog> {
        let own = Namespace { connection: origin.connection.clone(), database: origin.database.clone(), schema: origin.schema.clone() };
        // The tables of the table's own namespace: the suggestions look the tables a column name points at up in them.
        self.transfer_load_tables(&own, cx);
        let kind = self.saved_connections.iter().find(|saved| saved.matches_id(&origin.connection)).map(|saved| saved.kind);
        let mut namespaces = self.transfer_namespaces(&origin.connection, &own);
        // A schema is a place of its own on an engine that has schemas, and the database is the place on one that has not (MySQL
        // family): across databases only there, since a link between two databases of a schema engine could not be followed.
        let database_is_namespace = kind.and_then(crate::sql_ddl::dialect_for).is_some_and(|dialect| dialect.schema_is_database());
        namespaces.retain(|namespace| database_is_namespace || namespace.database == origin.database);
        let root = cx.entity();
        let dialog = cx.new(|cx| VirtualKeysDialog::new(&root, origin, own, namespaces, window, cx));
        let started = dialog.clone();
        window.open_dialog(cx, move |dialog_shell, _, _| {
            dialog_shell
                .title(t!("virtual_keys.title"))
                .w(px(620.0))
                .child(dialog.clone())
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("virtual-keys-close")
                                .label(t!("common.close"))
                                .compact()
                                .ghost()
                                .debug_selector(|| "virtual-keys-close".into())
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child({
                            let add = dialog.clone();
                            Button::new("virtual-keys-add")
                                .label(t!("virtual_keys.add"))
                                .compact()
                                .primary()
                                .debug_selector(|| "virtual-keys-add".into())
                                .on_click(move |_, window, cx| add.update(cx, |this, cx| this.submit(window, cx)))
                        }),
                )
        });
        let (namespace, table) = (started.read(cx).own_namespace(), started.read(cx).origin.object.clone());
        self.describe_for_virtual_keys(started.downgrade(), namespace, table, cx);
        started
    }

    /// Describes `table` of `namespace` for `dialog` (the columns, and the columns of its real primary key).
    fn describe_for_virtual_keys(&mut self, dialog: WeakEntity<VirtualKeysDialog>, namespace: Namespace, table: String, cx: &mut Context<Self>) {
        let key = self_key(self, &namespace, &table);
        self.describe_table(key, cx, move |_, result, cx| {
            let info = result.map(|properties: TableProperties| Info {
                foreign: properties.foreign_keys.iter().flatten().flat_map(|fk| fk.columns.iter().cloned()).collect(),
                key: properties.columns.iter().filter(|column| column.primary_key).map(|column| column.name.clone()).collect(),
                columns: properties.columns.into_iter().map(|column| column.name).collect(),
            });
            let _ = dialog.update(cx, |this, cx| this.described_as((namespace, table), info, cx));
        });
    }
}

fn connection_time() -> f64 {
    super::connection_ui::current_time()
}

// ---- the dialog ---------------------------------------------------------------------------------------

/// What a table is made of, as far as the dialog needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Info {
    columns: Vec<String>,
    /// The columns of its real primary key.
    key: Vec<String>,
    /// The columns of its real foreign keys.
    foreign: Vec<String>,
}

#[derive(Clone, Debug)]
enum Described {
    Loading,
    Ready(Info),
    Failed(String),
}

/// A foreign key worth proposing, with the key column it would point at.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Candidate {
    column: String,
    table: String,
    key_column: String,
}

/// One column of the key being made: the column of this table, and (a foreign key) the column it points at.
struct Pair {
    own: gpui::Entity<NameSelect>,
    target: gpui::Entity<NameSelect>,
    /// The select has the table's columns.
    own_filled: bool,
    /// The table whose columns the target select has.
    target_of: Option<(Namespace, String)>,
}

pub(super) struct VirtualKeysDialog {
    root: WeakEntity<AppRoot>,
    origin: TableOrigin,
    own: Described,
    kind: Kind,
    kind_select: gpui::Entity<KindSelect>,
    pairs: Vec<Pair>,
    /// Where a foreign key may point: the namespaces of the connection, as the labels the select shows.
    namespaces: Vec<Namespace>,
    namespace_select: gpui::Entity<NameSelect>,
    table_select: gpui::Entity<NameSelect>,
    /// The namespace whose tables the table select lists (or is waiting for).
    listed: Option<Namespace>,
    awaiting_tables: bool,
    /// The table chosen as the target and what it is made of.
    target: Option<(Namespace, String)>,
    described: HashMap<String, Described>,
    suggested: bool,
    /// The tables of the namespace a suggestion looked at (their keys were asked for).
    asked: Vec<String>,
    error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

fn name_select(items: Vec<String>, window: &mut Window, cx: &mut Context<VirtualKeysDialog>) -> gpui::Entity<NameSelect> {
    cx.new(|cx| NameSelect::new(SearchableVec::new(items), None, window, cx).searchable(true))
}

impl VirtualKeysDialog {
    fn new(root: &gpui::Entity<AppRoot>, origin: TableOrigin, own: Namespace, namespaces: Vec<Namespace>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let labels: Vec<SharedString> = vec![t!("virtual_keys.kind_primary").into(), t!("virtual_keys.kind_unique").into(), t!("virtual_keys.kind_foreign").into()];
        let kind_select = cx.new(|cx| KindSelect::new(labels, Some(gpui_component::IndexPath::default().row(0)), window, cx));
        let items: Vec<String> = namespaces.iter().map(|namespace| namespace.label().to_string()).collect();
        let first = namespaces.iter().position(|namespace| *namespace == own).unwrap_or(0);
        let namespace_select = cx.new(|cx| NameSelect::new(SearchableVec::new(items), Some(gpui_component::IndexPath::default().row(first)), window, cx).searchable(true));
        let table_select = name_select(Vec::new(), window, cx);
        let subscriptions = vec![
            cx.subscribe_in(&kind_select, window, |this: &mut Self, select, _: &SelectEvent<Vec<SharedString>>, _, cx| {
                this.kind = match select.read(cx).selected_index(cx).map_or(0, |index| index.row) {
                    1 => Kind::Unique,
                    2 => Kind::Foreign,
                    _ => Kind::Primary,
                };
                this.error = None;
                if this.kind == Kind::Foreign {
                    this.list_target_tables(cx);
                }
                cx.notify();
            }),
            cx.subscribe_in(&namespace_select, window, |this: &mut Self, _, _: &SelectEvent<Names>, window, cx| {
                this.target = None;
                this.listed = None;
                this.list_target_tables_in(window, cx);
            }),
            cx.subscribe_in(&table_select, window, |this: &mut Self, _, _: &SelectEvent<Names>, window, cx| this.choose_table(window, cx)),
            // The navigator answers a list of tables by notifying the app: the dialog looks again then.
            cx.observe_in(root, window, |this: &mut Self, _, window, cx| this.app_changed(window, cx)),
        ];
        let mut dialog = Self {
            root: root.downgrade(),
            origin,
            own: Described::Loading,
            kind: Kind::Primary,
            kind_select,
            pairs: Vec::new(),
            namespaces,
            namespace_select,
            table_select,
            listed: None,
            awaiting_tables: false,
            target: None,
            described: HashMap::new(),
            suggested: false,
            asked: Vec::new(),
            error: None,
            _subscriptions: subscriptions,
        };
        dialog.described.insert(slot_key(&dialog.own_namespace(), &dialog.origin.object), Described::Loading);
        dialog.add_pair(window, cx);
        dialog
    }

    fn connection(&self) -> String {
        self.origin.connection.clone()
    }

    /// Picks the kind of key as the kind select does (captures).
    #[cfg(all(test, feature = "bench"))]
    pub(in crate::app) fn choose_kind_for_test(&mut self, kind: Kind, window: &mut Window, cx: &mut Context<Self>) {
        let row = match kind {
            Kind::Primary => 0,
            Kind::Unique => 1,
            Kind::Foreign => 2,
        };
        self.kind_select.update(cx, |select, cx| select.set_selected_index(Some(gpui_component::IndexPath::default().row(row)), window, cx));
        self.kind = kind;
        if kind == Kind::Foreign {
            self.list_target_tables(cx);
        }
        cx.notify();
    }

    fn own_namespace(&self) -> Namespace {
        Namespace { connection: self.origin.connection.clone(), database: self.origin.database.clone(), schema: self.origin.schema.clone() }
    }

    /// Describes `table` of `namespace` once (the answer lands in `described`).
    fn describe(&mut self, namespace: Namespace, table: String, cx: &mut Context<Self>) {
        let slot = slot_key(&namespace, &table);
        if self.described.contains_key(&slot) {
            return;
        }
        self.described.insert(slot, Described::Loading);
        let dialog = cx.weak_entity();
        let _ = self.root.update(cx, |root, cx| root.describe_for_virtual_keys(dialog, namespace, table, cx));
    }

    fn described_as(&mut self, slot: (Namespace, String), info: Result<Info, String>, cx: &mut Context<Self>) {
        let own = slot.0 == self.own_namespace() && slot.1 == self.origin.object;
        let state = match info {
            Ok(info) => Described::Ready(info),
            Err(error) => Described::Failed(error),
        };
        if own {
            self.own = state.clone();
        }
        self.described.insert(slot_key(&slot.0, &slot.1), state);
        // The suggestions look at the tables the answer may complete: later, not inside the app's own update.
        cx.spawn(async move |this, cx| {
            let _ = this.update(cx, |this, cx| {
                if !this.suggested && this.suggest(cx) {
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// Own columns and target columns arrived: the selects get their items (a window is needed to set them).
    fn fill_selects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let own = match &self.own {
            Described::Ready(info) => Some(info.columns.clone()),
            _ => None,
        };
        let target = self.target.as_ref().and_then(|slot| match self.described.get(&slot_key(&slot.0, &slot.1)) {
            Some(Described::Ready(info)) => Some((slot.clone(), info.columns.clone())),
            _ => None,
        });
        for pair in &mut self.pairs {
            if let (Some(columns), false) = (&own, pair.own_filled) {
                pair.own_filled = true;
                pair.own.update(cx, |select, cx| select.set_items(SearchableVec::new(columns.clone()), window, cx));
            }
            let wanted = target.as_ref().map(|(slot, _)| slot.clone());
            if pair.target_of != wanted {
                pair.target_of = wanted;
                let columns = target.as_ref().map(|(_, columns)| columns.clone()).unwrap_or_default();
                pair.target.update(cx, |select, cx| select.set_items(SearchableVec::new(columns), window, cx));
            }
        }
    }

    fn add_pair(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pairs.len() >= MAX_COLUMNS {
            return;
        }
        let (own, target) = (name_select(Vec::new(), window, cx), name_select(Vec::new(), window, cx));
        self.pairs.push(Pair { own, target, own_filled: false, target_of: None });
        self.fill_selects(window, cx);
        cx.notify();
    }

    fn remove_pair(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.pairs.len() > 1 && index < self.pairs.len() {
            self.pairs.remove(index);
            cx.notify();
        }
    }

    // ---- the target of a foreign key ----

    /// The namespace the namespace select shows.
    fn chosen_namespace(&self, cx: &gpui::App) -> Option<Namespace> {
        let label = self.namespace_select.read(cx).selected_value()?.clone();
        self.namespaces.iter().find(|namespace| namespace.label() == label.as_str()).cloned()
    }

    fn list_target_tables(&mut self, cx: &mut Context<Self>) {
        if self.listed.is_none() {
            self.awaiting_tables = true;
            self.listed = self.chosen_namespace(cx);
            if let Some(namespace) = self.listed.clone() {
                let _ = self.root.update(cx, |root, cx| root.transfer_load_tables(&namespace, cx));
            }
        }
    }

    fn list_target_tables_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.table_select.update(cx, |select, cx| select.set_items(SearchableVec::new(Vec::new()), window, cx));
        self.list_target_tables(cx);
        cx.notify();
    }

    /// The navigator (or the describes) answered: whatever the dialog waits for is taken in.
    fn app_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut changed = false;
        if self.awaiting_tables {
            if let Some(namespace) = self.listed.clone() {
                let names = self.root.read_with(cx, |root, _| root.transfer_table_names(&namespace)).ok();
                match names {
                    Some(TableNames::Loaded(names)) => {
                        self.awaiting_tables = false;
                        self.table_select.update(cx, |select, cx| select.set_items(SearchableVec::new(names), window, cx));
                        changed = true;
                    }
                    Some(TableNames::Failed(message)) => {
                        self.awaiting_tables = false;
                        self.error = Some(message);
                        changed = true;
                    }
                    _ => {}
                }
            }
        }
        if !self.suggested {
            changed |= self.suggest(cx);
        }
        self.fill_selects(window, cx);
        if changed {
            cx.notify();
        }
    }

    fn choose_table(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(namespace), Some(table)) = (self.chosen_namespace(cx), self.table_select.read(cx).selected_value().cloned()) else { return };
        self.target = Some((namespace.clone(), table.clone()));
        self.error = None;
        self.describe(namespace, table, cx);
        self.fill_selects(window, cx);
        cx.notify();
    }

    // ---- suggestions ----

    /// Once the table's columns and its namespace's tables are known: the columns named `<table>_id` or `<table>id` after a table
    /// of the namespace are described (the table's key must be one column) and proposed. Returns whether anything changed.
    fn suggest(&mut self, cx: &mut Context<Self>) -> bool {
        let Described::Ready(info) = &self.own else { return false };
        let own_columns = info.columns.clone();
        let namespace = self.own_namespace();
        let names = match self.root.read_with(cx, |root, _| root.transfer_table_names(&namespace)) {
            Ok(TableNames::Loaded(names)) => names,
            Ok(TableNames::Failed(_)) => {
                self.suggested = true;
                return false;
            }
            _ => return false,
        };
        self.suggested = true;
        let columns: Vec<&str> = own_columns.iter().map(String::as_str).collect();
        for found in vk::suggestions(&columns, &names, &self.origin.object) {
            self.asked.push(found.table.clone());
            self.describe(namespace.clone(), found.table, cx);
        }
        true
    }

    /// The suggestions that can be offered now: the table a column names has a one-column key, and no foreign key of the column is
    /// declared yet.
    fn candidates(&self, declared: &[VirtualKey]) -> Vec<Candidate> {
        let (Described::Ready(info), namespace) = (&self.own, self.own_namespace()) else { return Vec::new() };
        let columns: Vec<&str> = info.columns.iter().filter(|column| !info.foreign.contains(column)).map(String::as_str).collect();
        let tables: Vec<String> = self.asked.clone();
        vk::suggestions(&columns, &tables, &self.origin.object)
            .into_iter()
            .filter(|found| !declared.iter().any(|key| key.kind == Kind::Foreign && key.columns == [found.column.clone()]))
            .filter_map(|found| match self.described.get(&slot_key(&namespace, &found.table)) {
                Some(Described::Ready(table)) if table.key.len() == 1 => Some(Candidate { column: found.column, table: found.table, key_column: table.key[0].clone() }),
                _ => None,
            })
            .collect()
    }

    fn accept(&mut self, candidate: &Candidate, cx: &mut Context<Self>) {
        let namespace = self.own_namespace();
        let key = VirtualKey {
            id: 0,
            database: self.origin.database.clone(),
            schema: self.origin.schema.clone(),
            table: self.origin.object.clone(),
            kind: Kind::Foreign,
            name: format!("vfk_{}_{}", self.origin.object, candidate.column),
            columns: vec![candidate.column.clone()],
            ref_database: namespace.database,
            ref_schema: namespace.schema,
            ref_table: candidate.table.clone(),
            ref_columns: vec![candidate.key_column.clone()],
        };
        let connection = self.connection();
        let _ = self.root.update(cx, |root, cx| root.add_virtual_key(&connection, key, cx));
    }

    // ---- adding ----

    fn picked(&self, which: impl Fn(&Pair) -> &gpui::Entity<NameSelect>, cx: &gpui::App) -> Vec<Option<String>> {
        self.pairs.iter().map(|pair| which(pair).read(cx).selected_value().cloned()).collect()
    }

    /// The Add key button: checks what was picked and declares the key.
    pub(super) fn submit(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let own = self.picked(|pair| &pair.own, cx);
        let Some(columns) = own.iter().cloned().collect::<Option<Vec<String>>>() else {
            self.error = Some(t!("virtual_keys.err_pick_columns").into_owned());
            return cx.notify();
        };
        let mut sorted = columns.clone();
        sorted.sort();
        sorted.dedup();
        if sorted.len() != columns.len() {
            self.error = Some(t!("virtual_keys.err_repeated_column").into_owned());
            return cx.notify();
        }
        let mut key = VirtualKey {
            id: 0,
            database: self.origin.database.clone(),
            schema: self.origin.schema.clone(),
            table: self.origin.object.clone(),
            kind: self.kind,
            name: String::new(),
            columns: columns.clone(),
            ref_database: String::new(),
            ref_schema: String::new(),
            ref_table: String::new(),
            ref_columns: Vec::new(),
        };
        key.name = match self.kind {
            Kind::Primary => format!("vpk_{}", self.origin.object),
            Kind::Unique => format!("vuk_{}_{}", self.origin.object, columns.join("_")),
            Kind::Foreign => format!("vfk_{}_{}", self.origin.object, columns.join("_")),
        };
        if self.kind == Kind::Foreign {
            let (Some((namespace, table)), targets) = (self.target.clone(), self.picked(|pair| &pair.target, cx)) else {
                self.error = Some(t!("virtual_keys.err_pick_target").into_owned());
                return cx.notify();
            };
            let Some(ref_columns) = targets.into_iter().collect::<Option<Vec<String>>>() else {
                self.error = Some(t!("virtual_keys.err_pick_target_columns").into_owned());
                return cx.notify();
            };
            key.ref_database = namespace.database;
            key.ref_schema = namespace.schema;
            key.ref_table = table;
            key.ref_columns = ref_columns;
        }
        self.error = None;
        let connection = self.connection();
        let _ = self.root.update(cx, |root, cx| root.add_virtual_key(&connection, key, cx));
        cx.notify();
    }

    fn summary(key: &VirtualKey) -> String {
        let columns = key.columns.join(", ");
        if key.kind == Kind::Foreign {
            format!("({columns}) \u{2192} {} ({})", vk::qualified(&key.ref_schema, &key.ref_table), key.ref_columns.join(", "))
        } else {
            format!("({columns})")
        }
    }

    fn kind_label(kind: Kind) -> String {
        match kind {
            Kind::Primary => t!("virtual_keys.kind_primary"),
            Kind::Unique => t!("virtual_keys.kind_unique"),
            Kind::Foreign => t!("virtual_keys.kind_foreign"),
        }
        .into_owned()
    }
}

/// Where the answer of a describe is kept.
fn slot_key(namespace: &Namespace, table: &str) -> String {
    format!("{}\u{0}{}\u{0}{}", namespace.database, namespace.schema, table)
}

/// The key `describe_table` asks for.
fn self_key(root: &AppRoot, namespace: &Namespace, table: &str) -> PropertiesKey {
    PropertiesKey {
        connection: namespace.connection.clone(),
        database: namespace.database.clone(),
        schema: namespace.schema.clone(),
        object: table.to_owned(),
        session: root.driver_runtime.connection_ids.get(&namespace.connection).copied().unwrap_or(0),
    }
}

impl Render for VirtualKeysDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The selects get their items as the answers arrive (the items need the window).
        self.fill_selects(window, cx);
        let storage = crate::connections::storage_connection_id(&self.origin.connection);
        let place = Place { database: &self.origin.database, schema: &self.origin.schema, table: &self.origin.object };
        let declared: Vec<VirtualKey> = self.root.read_with(cx, |root, _| vk::owned(root.virtual_keys.of(&storage), place).cloned().collect()).unwrap_or_default();
        let all: Vec<VirtualKey> = self.root.read_with(cx, |root, _| root.virtual_keys.of(&storage).to_vec()).unwrap_or_default();
        let candidates = self.candidates(&all);
        let foreign = self.kind == Kind::Foreign;
        let muted = |text: String| div().text_size(px(11.0)).text_color(theme::text_muted()).child(text);
        let list = if declared.is_empty() {
            div().debug_selector(|| "virtual-keys-empty".into()).child(muted(t!("virtual_keys.none").into_owned()))
        } else {
            div().flex().flex_col().gap(px(4.0)).children(declared.iter().map(|key| {
                let (id, root, connection) = (key.id, self.root.clone(), self.origin.connection.clone());
                div()
                    .debug_selector({
                        let selector = format!("virtual-key-row-{}", key.id);
                        move || selector.clone()
                    })
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(div().w(px(100.0)).text_size(px(12.0)).text_color(theme::text_muted()).child(Self::kind_label(key.kind)))
                    .child(div().flex_1().text_size(px(12.0)).child(Self::summary(key)))
                    .child(
                        Button::new(("virtual-key-remove", key.id as u64))
                            .label(t!("virtual_keys.remove"))
                            .compact()
                            .ghost()
                            .debug_selector({
                                let selector = format!("virtual-key-remove-{}", key.id);
                                move || selector.clone()
                            })
                            .on_click(move |_, _, cx| {
                                let _ = root.update(cx, |root, cx| root.remove_virtual_key(&connection, id, cx));
                            }),
                    )
            }))
        };
        let suggestions = (!candidates.is_empty()).then(|| {
            div()
                .debug_selector(|| "virtual-keys-suggestions".into())
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(muted(t!("virtual_keys.suggested").into_owned()))
                .children(candidates.into_iter().enumerate().map(|(index, candidate)| {
                    let view = cx.entity();
                    let text = format!("{} \u{2192} {} ({})", candidate.column, candidate.table, candidate.key_column);
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(div().flex_1().text_size(px(12.0)).child(text))
                        .child(
                            Button::new(("virtual-key-suggest", index as u64))
                                .label(t!("virtual_keys.suggest_add"))
                                .compact()
                                .ghost()
                                .debug_selector(move || format!("virtual-key-suggest-{index}"))
                                .on_click(move |_, _, cx| view.update(cx, |this, cx| this.accept(&candidate, cx))),
                        )
                }))
        });
        let rows = self.pairs.iter().enumerate().map(|(index, pair)| {
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(div().w(px(200.0)).debug_selector(move || format!("virtual-key-column-{index}")).child(Select::new(&pair.own).with_size(gpui_component::Size::Small).placeholder(t!("virtual_keys.column"))))
                .when(foreign, |this| {
                    this.child(div().text_size(px(12.0)).child("\u{2192}")).child(
                        div().w(px(200.0)).debug_selector(move || format!("virtual-key-target-column-{index}")).child(Select::new(&pair.target).with_size(gpui_component::Size::Small).placeholder(t!("virtual_keys.target_column"))),
                    )
                })
                .when(self.pairs.len() > 1, |this| {
                    let view = cx.entity();
                    this.child(
                        Button::new(("virtual-key-drop-column", index as u64))
                            .label("\u{2212}")
                            .compact()
                            .ghost()
                            .debug_selector(move || format!("virtual-key-drop-column-{index}"))
                            .on_click(move |_, _, cx| view.update(cx, |this, cx| this.remove_pair(index, cx))),
                    )
                })
        });
        let view = cx.entity();
        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(muted(t!("virtual_keys.intro", table = self.origin.object.clone()).into_owned()))
            .child(list)
            .children(suggestions)
            .child(div().h(px(1.0)).bg(theme::border()))
            .child(div().w(px(200.0)).debug_selector(|| "virtual-key-kind".into()).child(Select::new(&self.kind_select).with_size(gpui_component::Size::Small)))
            .children(rows)
            .child(
                div().self_start().child(
                    Button::new("virtual-key-add-column")
                        .label(t!("virtual_keys.add_column"))
                        .compact()
                        .ghost()
                        .debug_selector(|| "virtual-key-add-column".into())
                        .on_click(move |_, window, cx| view.update(cx, |this, cx| this.add_pair(window, cx))),
                ),
            )
            .when(foreign, |this| {
                this.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(div().w(px(200.0)).debug_selector(|| "virtual-key-target-namespace".into()).child(Select::new(&self.namespace_select).with_size(gpui_component::Size::Small).placeholder(t!("virtual_keys.target_schema"))))
                        .child(div().w(px(200.0)).debug_selector(|| "virtual-key-target-table".into()).child(Select::new(&self.table_select).with_size(gpui_component::Size::Small).placeholder(t!("virtual_keys.target_table")))),
                )
            })
            .when_some(self.error.clone(), |this, error| this.child(div().debug_selector(|| "virtual-keys-error".into()).text_size(px(11.0)).text_color(theme::danger()).child(error)))
            .when(matches!(self.own, Described::Failed(_)), |this| {
                let message = match &self.own {
                    Described::Failed(error) => error.clone(),
                    _ => String::new(),
                };
                this.child(div().text_size(px(11.0)).text_color(theme::danger()).child(t!("virtual_keys.describe_failed", error = message).into_owned()))
            })
    }
}
