//! Named (free-form) diagrams: a diagram of one connection that lists its own tables, from any
//! database or schema of it. The app keeps the list of them in memory (`DiagramState::named`, read
//! once off the UI thread) and writes every change through to the document store; the view of an
//! open diagram never changes the name or the tables (see `store.rs`).
//!
//! A named diagram's tab is a `Diagram` tab whose object slot holds the diagram's id, so a tab
//! restored from the session finds its diagram again, and a rename changes the title only.

use gpui::{AppContext as _, Context};

use super::data::MAX_RELATED;
use super::model::{DiagramGraph, RelatedProperties, TableRef};
use super::annotations::TableKey;
use super::store::{unique_name, Home, LayoutStore, Member, NamedDiagram, SavedDiagram};
use crate::app::AppRoot;
use crate::error_log::Area;
use crate::navigator::NavigatorNodeId;
use crate::workspace::TabKind;

/// The longest name a diagram gets.
pub(in crate::app) const MAX_NAME_CHARS: usize = 80;

/// A change of a named diagram's name or tables.
#[derive(Debug, Clone)]
pub(in crate::app) enum NamedEdit {
    Name(String),
    Add(Vec<Member>),
    Remove(Vec<Member>),
    /// Tables the database renamed: `(from, to)`.
    Rename(Vec<(Member, Member)>),
}

impl NamedEdit {
    /// The change in a stored document.
    pub(in crate::app) fn apply_saved(&self, saved: &mut SavedDiagram) {
        match self {
            Self::Name(name) => saved.name = name.clone(),
            Self::Add(add) => {
                saved.add_members(add);
            }
            Self::Remove(remove) => {
                saved.remove_members(remove);
            }
            Self::Rename(renames) => {
                for (from, to) in renames {
                    saved.rename_member(from, to);
                    saved.rename_table(&TableKey { schema: from.schema.clone(), table: from.table.clone() }, &TableKey { schema: to.schema.clone(), table: to.table.clone() });
                }
            }
        }
    }

    /// The change in the diagram the app keeps in memory (the same rules as the document's).
    pub(in crate::app) fn apply_named(&self, diagram: &mut NamedDiagram) {
        let mut saved = SavedDiagram {
            name: std::mem::take(&mut diagram.name),
            members: std::mem::take(&mut diagram.members),
            home: diagram.home.take(),
            ..SavedDiagram::default()
        };
        self.apply_saved(&mut saved);
        (diagram.name, diagram.members, diagram.home) = (saved.name, saved.members, saved.home);
    }
}

/// One write to the store of the named diagrams; they run one after the other, in the order asked.
pub(in crate::app) enum StoreOp {
    Insert(NamedDiagram),
    Edit(String, NamedEdit),
    Duplicate { id: String, copy: String, name: String },
    Delete(String),
}

impl StoreOp {
    fn run(self, store: &LayoutStore) -> Result<(), String> {
        match self {
            Self::Insert(diagram) => store.insert_named(&diagram).map_err(|error| format!("Could not save the diagram: {error}")),
            Self::Edit(id, edit) => store.update_named(&id, |saved| edit.apply_saved(saved)).map(drop).map_err(|error| format!("Could not save the diagram: {error}")),
            Self::Duplicate { id, copy, name } => store.duplicate_named(&id, &copy, &name).map(drop).map_err(|error| format!("Could not copy the diagram: {error}")),
            Self::Delete(id) => store.delete_named(&id).map(drop).map_err(|error| format!("Could not delete the diagram: {error}")),
        }
    }
}

/// Why `name` cannot be the name of a diagram of `connection` (`except`: the diagram being renamed).
pub(in crate::app) fn check_name<'a>(name: &str, taken: impl Iterator<Item = (&'a str, &'a str)>, except: Option<&str>) -> Result<(), String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(t!("diagram.name_empty").into_owned());
    }
    if trimmed.chars().count() > MAX_NAME_CHARS {
        return Err(t!("diagram.name_long", max = MAX_NAME_CHARS).into_owned());
    }
    if taken.into_iter().any(|(id, other)| Some(id) != except && other.eq_ignore_ascii_case(trimmed)) {
        return Err(t!("diagram.name_taken", name = trimmed).into_owned());
    }
    Ok(())
}

impl AppRoot {
    /// Reads the named diagrams off the UI thread (once, at start). Without a store (tests, the
    /// headless sweep) there is nothing to read.
    pub(in crate::app) fn start_named_diagrams_load(&mut self, cx: &mut Context<Self>) {
        let Some(store) = self.diagram_layouts.clone() else {
            self.diagram.named.loaded = true;
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move { store.list_named() }).await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(list) => {
                        // What was made while the documents were being read stays.
                        let made: Vec<NamedDiagram> = std::mem::take(&mut this.diagram.named.list);
                        let kept: Vec<NamedDiagram> = list.into_iter().filter(|stored| !made.iter().any(|m| m.id == stored.id)).collect();
                        this.diagram.named.list = kept.into_iter().chain(made).collect();
                        super::store::sort_named(&mut this.diagram.named.list);
                    }
                    Err(error) => this.report_warning(Area::Diagram, None, format!("Could not read the saved diagrams: {error}")),
                }
                this.diagram.named.loaded = true;
                this.continue_schema_diagrams(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// The diagrams of `connection`, by name.
    pub(in crate::app) fn named_diagrams_of(&self, connection: &str) -> Vec<NamedDiagram> {
        self.diagram.named.of(connection).cloned().collect()
    }

    /// Has the store carry out `op` in the background, after the ones asked before it (a table added
    /// right after its diagram was made must find the diagram written).
    fn store_op(&mut self, op: StoreOp, cx: &mut Context<Self>) {
        let Some(store) = self.diagram_layouts.clone() else { return };
        if self.diagram.named.writer.is_none() {
            let (sender, receiver) = smol::channel::unbounded::<StoreOp>();
            self.diagram.named.writer = Some(sender);
            cx.spawn(async move |this, cx| {
                while let Ok(op) = receiver.recv().await {
                    let store = store.clone();
                    let result = cx.background_executor().spawn(async move { op.run(&store) }).await;
                    if let Err(message) = result {
                        let _ = this.update(cx, |this, _| this.report_warning(Area::Diagram, None, message));
                    }
                }
            })
            .detach();
        }
        if let Some(writer) = &self.diagram.named.writer {
            let _ = writer.try_send(op);
        }
    }

    /// Changes the diagram `id` in memory and in its document, and brings the tabs showing it up to date.
    pub(in crate::app) fn edit_named_diagram(&mut self, id: &str, edit: NamedEdit, cx: &mut Context<Self>) {
        let Some(diagram) = self.diagram.named.list.iter_mut().find(|diagram| diagram.id == id) else { return };
        edit.apply_named(diagram);
        super::store::sort_named(&mut self.diagram.named.list);
        self.store_op(StoreOp::Edit(id.to_owned(), edit.clone()), cx);
        self.sync_named_tabs(id, matches!(edit, NamedEdit::Name(_)), cx);
    }

    /// The open tabs of the diagram `id` take its name and tables.
    fn sync_named_tabs(&mut self, id: &str, retitle: bool, cx: &mut Context<Self>) {
        let Some(diagram) = self.diagram.named.get(id).cloned() else { return };
        let tabs: Vec<u64> = self.workspace.tabs().iter().filter(|tab| super::data::named_id(tab) == Some(id)).map(|tab| tab.id).collect();
        for tab_id in tabs {
            if retitle {
                self.workspace.rename_tab(tab_id, &diagram.name);
            }
            let members: Vec<TableRef> = diagram.members.iter().map(Member::table_ref).collect();
            self.diagram_set_members(tab_id, members, cx);
        }
        cx.notify();
    }

    /// Creates a diagram of `connection` and opens it. `home`: where its new tables go until it has
    /// tables of its own. The name is made unique among the connection's diagrams.
    pub(in crate::app) fn create_named_diagram(&mut self, connection: &str, name: &str, home: Option<Home>, cx: &mut Context<Self>) -> String {
        let name = unique_name(name.trim(), self.diagram.named.of(connection).map(|diagram| diagram.name.as_str()));
        let diagram = NamedDiagram::new(connection, &name, home);
        let id = diagram.id.clone();
        self.store_op(StoreOp::Insert(diagram.clone()), cx);
        self.diagram.named.list.push(diagram);
        super::store::sort_named(&mut self.diagram.named.list);
        self.open_named_diagram(&id, cx);
        id
    }

    /// Opens (or activates) the tab of the diagram `id`.
    pub(in crate::app) fn open_named_diagram(&mut self, id: &str, cx: &mut Context<Self>) -> Option<u64> {
        let diagram = self.diagram.named.get(id)?;
        let (connection, name) = (diagram.connection.clone(), diagram.name.clone());
        let tab_id = self.workspace.open_or_activate_named_diagram_tab(&connection, id, &name);
        cx.notify();
        Some(tab_id)
    }

    /// Renames the diagram `id`.
    pub(in crate::app) fn rename_named_diagram(&mut self, id: &str, name: &str, cx: &mut Context<Self>) {
        self.edit_named_diagram(id, NamedEdit::Name(name.trim().to_owned()), cx);
    }

    /// Copies the diagram `id` ("<name> copy"): its tables, layout and annotations.
    pub(in crate::app) fn duplicate_named_diagram(&mut self, id: &str, cx: &mut Context<Self>) -> Option<String> {
        let source = self.diagram.named.get(id)?.clone();
        let name = unique_name(&t!("diagram.copy_name", name = source.name).into_owned(), self.diagram.named.of(&source.connection).map(|diagram| diagram.name.as_str()));
        let copy = NamedDiagram { id: super::store::new_id(), name: name.clone(), ..source.clone() };
        self.store_op(StoreOp::Duplicate { id: source.id.clone(), copy: copy.id.clone(), name }, cx);
        let copy_id = copy.id.clone();
        self.diagram.named.list.push(copy);
        super::store::sort_named(&mut self.diagram.named.list);
        cx.notify();
        Some(copy_id)
    }

    /// Deletes the diagram `id` and closes its tabs. The tables stay on the server.
    pub(in crate::app) fn delete_named_diagram(&mut self, id: &str, cx: &mut Context<Self>) {
        let tabs: Vec<u64> = self.workspace.tabs().iter().filter(|tab| super::data::named_id(tab) == Some(id)).map(|tab| tab.id).collect();
        self.diagram.named.list.retain(|diagram| diagram.id != id);
        if !tabs.is_empty() {
            self.close_tabs_with(&tabs, None, false, cx);
        }
        self.store_op(StoreOp::Delete(id.to_owned()), cx);
        cx.notify();
    }

    /// Adds `tables` of the diagram's connection to the diagram `id`; how many were new.
    pub(in crate::app) fn add_to_named_diagram(&mut self, id: &str, tables: &[TableRef], cx: &mut Context<Self>) -> usize {
        let Some(diagram) = self.diagram.named.get(id) else { return 0 };
        let fresh: Vec<Member> = tables.iter().map(Member::of).filter(|member| !diagram.members.contains(member)).collect();
        let added = fresh.iter().collect::<std::collections::BTreeSet<_>>().len();
        if added > 0 {
            self.edit_named_diagram(id, NamedEdit::Add(fresh), cx);
        }
        added
    }

    /// Takes `tables` out of the diagram `id` (the tables stay on the server).
    pub(in crate::app) fn remove_from_named_diagram(&mut self, id: &str, tables: &[TableRef], cx: &mut Context<Self>) {
        self.edit_named_diagram(id, NamedEdit::Remove(tables.iter().map(Member::of).collect()), cx);
    }

    /// The tables the foreign keys of `table` link to, and the tables whose keys link to it, that the
    /// diagram of tab `tab_id` does not list yet are added. How many.
    pub(in crate::app) fn add_related_to_named(&mut self, tab_id: u64, table: &TableRef, cx: &mut Context<Self>) -> usize {
        let Some(id) = self.workspace.tab(tab_id).and_then(|tab| super::data::named_id(tab)).map(str::to_owned) else { return 0 };
        // A table's description lists the keys it has and the keys that point at it.
        let Some(RelatedProperties::Ready(properties)) = self.diagram_cached(tab_id, table) else { return 0 };
        let related = DiagramGraph::related_tables(table, &properties, MAX_RELATED);
        self.add_to_named_diagram(&id, &related, cx)
    }

    /// A tab whose diagram is gone (deleted elsewhere, or a restored tab of a removed one).
    pub(in crate::app) fn named_diagram_of_tab(&self, tab_id: u64) -> Option<&NamedDiagram> {
        let tab = self.workspace.tab(tab_id).filter(|tab| tab.kind == TabKind::Diagram)?;
        self.diagram.named.get(super::data::named_id(tab)?)
    }

    /// The members a navigator selection stands for: the tables of `connection` among the selected rows
    /// plus `row` itself.
    pub(in crate::app) fn tables_of_nodes(nodes: &[NavigatorNodeId], connection: &str) -> Vec<TableRef> {
        nodes
            .iter()
            .filter_map(|node| match node {
                NavigatorNodeId::Object { connection: c, database, schema, object } if c == connection => {
                    Some(TableRef { database: database.clone(), schema: Some(schema.clone()).filter(|schema| !schema.is_empty()), table: object.clone() })
                }
                _ => None,
            })
            .collect()
    }

    /// Runs `f` in `window` once the current update is over (an event of a view has no window of its own).
    fn with_window(&mut self, window: gpui::AnyWindowHandle, cx: &mut Context<Self>, f: impl FnOnce(&mut Self, &mut gpui::Window, &mut Context<Self>) + 'static) {
        let root = cx.entity().downgrade();
        cx.defer(move |app| {
            let _ = app.update_window(window, move |_, window, app| {
                let _ = root.update(app, |this, cx| f(this, window, cx));
            });
        });
    }

    /// "Add table…" of the named diagram on tab `tab_id`: the Go to Object dialog picks a table of its
    /// connection.
    pub(in crate::app) fn pick_table_for_named(&mut self, tab_id: u64, window: gpui::AnyWindowHandle, cx: &mut Context<Self>) {
        self.with_window(window, cx, move |this, window, cx| {
            this.open_goto(Some(crate::app::command_palette::CompareFrom::Diagram(tab_id)), window, cx);
        });
    }

    /// The table picked in the Go to Object dialog goes into the named diagram on tab `tab_id`.
    pub(in crate::app) fn named_diagram_add_node(&mut self, tab_id: u64, node: &NavigatorNodeId, cx: &mut Context<Self>) {
        let target = self.workspace.tab(tab_id).and_then(|tab| super::data::named_id(tab).map(|id| (id.to_owned(), tab.connection_id.clone())));
        let tables = target.as_ref().map(|(_, connection)| Self::tables_of_nodes(std::slice::from_ref(node), connection)).unwrap_or_default();
        match target {
            Some((id, _)) if !tables.is_empty() => {
                self.add_to_named_diagram(&id, &tables, cx);
                self.activate_tab_ui(tab_id, cx);
            }
            _ => {
                self.sidebar.notice = Some(t!("diagram.pick_table").into_owned());
                cx.notify();
            }
        }
    }

    /// An apply on tab `tab_id` created and renamed tables: the diagram lists the new ones and follows the renamed.
    pub(in crate::app) fn named_tables_applied(&mut self, tab_id: u64, created: &[TableRef], renamed: &[(TableRef, TableRef)], cx: &mut Context<Self>) {
        let Some(id) = self.workspace.tab(tab_id).and_then(|tab| super::data::named_id(tab)).map(str::to_owned) else { return };
        if !renamed.is_empty() {
            let renames = renamed.iter().map(|(from, to)| (Member::of(from), Member::of(to))).collect();
            self.edit_named_diagram(&id, NamedEdit::Rename(renames), cx);
        }
        self.add_to_named_diagram(&id, created, cx);
    }

    /// "Remove from diagram" on tab `tab_id`.
    pub(in crate::app) fn remove_tables_from_named(&mut self, tab_id: u64, tables: &[TableRef], cx: &mut Context<Self>) {
        if let Some(id) = self.workspace.tab(tab_id).and_then(|tab| super::data::named_id(tab)).map(str::to_owned) {
            self.remove_from_named_diagram(&id, tables, cx);
        }
    }

    /// Export DDL of the diagram on tab `tab_id`: the DDL each table's description carries (the DDL
    /// view's source), in `tables` order.
    pub(in crate::app) fn export_diagram_ddl(&mut self, tab_id: u64, file_name: String, tables: Vec<TableRef>, cx: &mut Context<Self>) {
        let described: Vec<(String, Option<String>)> = tables
            .iter()
            .map(|table| {
                let ddl = match self.diagram_cached(tab_id, table) {
                    Some(RelatedProperties::Ready(properties)) => properties.ddl.clone(),
                    _ => None,
                };
                (table.table.clone(), ddl)
            })
            .collect();
        let Some(script) = super::export::ddl_script(&described) else {
            self.show_diagram_notice(tab_id, t!("diagram.no_ddl").into_owned(), true, cx);
            return;
        };
        let write = move |path: &std::path::Path| std::fs::write(path, script).map_err(|error| error.to_string());
        self.export_diagram_file(tab_id, file_name, t!("diagram.fmt_ddl").into_owned(), write, cx);
    }

    /// Whether the connection's engine has diagrams (the SQL engines).
    /// Oracle and Trino have none: Trino reports no foreign key, so a diagram of it would be boxes with no line between them.
    pub(in crate::app) fn diagram_connection_supported(&self, connection: &str) -> bool {
        use crate::connections::ConnectionKind;
        self.saved_connections.iter().find(|saved| saved.matches_id(connection)).is_some_and(|saved| {
            matches!(
                saved.kind,
                ConnectionKind::Postgres
                    | ConnectionKind::Sqlite
                    | ConnectionKind::Mysql
                    | ConnectionKind::Mariadb
                    | ConnectionKind::Clickhouse
                    | ConnectionKind::Duckdb
                    | ConnectionKind::Mssql
                    | ConnectionKind::Db2
                    | ConnectionKind::Firebird
            )
        })
    }

    /// The tables a menu on the row `id` acts on: the row and, when it is part of a selection of
    /// several, the tables selected with it (all of the row's connection).
    fn diagram_menu_tables(&self, id: &NavigatorNodeId) -> Vec<TableRef> {
        let NavigatorNodeId::Object { connection, .. } = id else { return Vec::new() };
        let selected = self.navigator.selected_ids();
        let nodes: Vec<NavigatorNodeId> = if selected.len() > 1 && selected.contains(id) { selected.iter().cloned().collect() } else { vec![id.clone()] };
        let mut tables = Self::tables_of_nodes(&nodes, connection);
        tables.sort();
        tables
    }

    /// "New Diagram…" on a database or schema row: the name is asked, the diagram's new tables go there.
    pub(in crate::app) fn open_new_diagram_for_node(&mut self, id: &NavigatorNodeId, window: &mut gpui::Window, cx: &mut Context<Self>) {
        let (connection, database, schema) = match id {
            NavigatorNodeId::Schema { connection, database, schema } => (connection, database, schema.clone()),
            NavigatorNodeId::Database { connection, database } => (connection, database, self.default_schema_of_database(connection, database)),
            _ => return,
        };
        if !self.diagram_connection_supported(connection) {
            return;
        }
        let home = Home { database: database.clone(), schema: Some(schema).filter(|schema| !schema.is_empty()) };
        self.open_diagram_name_dialog(super::named_dialog::NameFor::New { connection: connection.clone(), home: Some(home), tables: Vec::new() }, window, cx);
    }

    /// Palette "New Diagram…" and "Open Diagram…": the connection of the selected sidebar row, else of
    /// the active tab. `None` (with a notice) when there is none.
    pub(in crate::app) fn diagram_command_connection(&mut self, cx: &mut Context<Self>) -> Option<String> {
        let from_tree = self.navigator.selected().and_then(crate::navigator::node_connection).map(str::to_owned);
        let from_tab = || self.workspace.active_tab().map(|tab| tab.connection_id.clone());
        let connection = from_tree.or_else(from_tab).filter(|connection| !connection.is_empty() && self.diagram_connection_supported(connection));
        if connection.is_none() {
            self.sidebar.notice = Some(t!("diagram.pick_connection").into_owned());
            cx.notify();
        }
        connection
    }

}

/// "Add to Diagram" on a table row: a submenu with the diagrams of the row's connection (the row, or
/// the tables selected with it, go into the one chosen) and "New Diagram…".
pub(in crate::app) fn append_diagram_items(
    menu: gpui_component::menu::PopupMenu,
    root: gpui::WeakEntity<AppRoot>,
    id: &NavigatorNodeId,
    window: &mut gpui::Window,
    cx: &mut Context<gpui_component::menu::PopupMenu>,
) -> gpui_component::menu::PopupMenu {
    let Some((connection, tables, several)) = root
        .update(cx, |this, _| {
            let NavigatorNodeId::Object { connection, .. } = id else { return None };
            let tables = this.diagram_menu_tables(id);
            let kind_ok = this.diagram_connection_supported(connection) && !tables.is_empty();
            kind_ok.then(|| (connection.clone(), tables.clone(), tables.len() > 1))
        })
        .ok()
        .flatten()
    else {
        return menu;
    };
    let label = if several { t!("diagram.add_tables_to") } else { t!("diagram.add_to") };
    let root_for_list = root.clone();
    menu.submenu_with_icon(Some(crate::ui::menu_icon(crate::ui::Lucide::Network)), label, window, cx, move |submenu, _, cx| {
        let diagrams = root_for_list.update(cx, |this, _| this.named_diagrams_of(&connection)).unwrap_or_default();
        let submenu = diagrams.into_iter().fold(submenu, |submenu, diagram| {
            let (root, tables, diagram_id) = (root_for_list.clone(), tables.clone(), diagram.id.clone());
            submenu.item(gpui_component::menu::PopupMenuItem::new(diagram.name).on_click(move |_, _, app| {
                let _ = root.update(app, |this, cx| {
                    this.add_to_named_diagram(&diagram_id, &tables, cx);
                });
            }))
        });
        let (root, connection, tables) = (root_for_list.clone(), connection.clone(), tables.clone());
        submenu.separator().item(gpui_component::menu::PopupMenuItem::new(t!("diagram.new_with_tables")).on_click(move |_, window, app| {
            let (connection, tables) = (connection.clone(), tables.clone());
            let _ = root.update(app, |this, cx| {
                let home = tables.first().map(|table| Home { database: table.database.clone(), schema: table.schema.clone() });
                this.open_diagram_name_dialog(super::named_dialog::NameFor::New { connection, home, tables }, window, cx);
            });
        }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(schema: &str, table: &str) -> Member {
        Member { database: "db".into(), schema: Some(schema.into()), table: table.into() }
    }

    #[test]
    fn an_edit_changes_the_memory_copy_and_the_document_the_same_way() {
        let mut named = NamedDiagram::new("c", "Sales", Some(Home { database: "db".into(), schema: Some("public".into()) }));
        let mut saved = SavedDiagram { name: named.name.clone(), home: named.home.clone(), ..SavedDiagram::default() };
        for edit in [
            NamedEdit::Add(vec![member("public", "orders"), member("crm", "customers"), member("public", "orders")]),
            NamedEdit::Rename(vec![(member("public", "orders"), member("public", "orders_2024"))]),
            NamedEdit::Remove(vec![member("crm", "customers")]),
            NamedEdit::Name("Sales 2".into()),
        ] {
            edit.apply_named(&mut named);
            edit.apply_saved(&mut saved);
        }
        assert_eq!(named.members, vec![member("public", "orders_2024")]);
        assert_eq!((named.name.as_str(), &named.members), (saved.name.as_str(), &saved.members));
        assert_eq!(named.home, saved.home);
    }

    #[test]
    fn the_home_of_a_diagram_without_one_is_where_its_first_table_is() {
        let mut saved = SavedDiagram::default();
        assert!(saved.add_members(&[member("crm", "customers"), member("public", "orders")]));
        assert_eq!(saved.home, Some(Home { database: "db".into(), schema: Some("crm".into()) }));
        assert!(!saved.add_members(&[member("crm", "customers")]), "nothing new");
    }

    #[test]
    fn names_are_checked_for_emptiness_length_and_the_other_diagrams_of_the_connection() {
        let taken = [("a", "Sales"), ("b", "Audit")];
        assert!(check_name("  ", taken.into_iter(), None).is_err());
        assert!(check_name(&"x".repeat(MAX_NAME_CHARS + 1), taken.into_iter(), None).is_err());
        assert!(check_name("sales", taken.into_iter(), None).is_err(), "case does not matter");
        assert!(check_name("sales", taken.into_iter(), Some("a")).is_ok(), "a diagram keeps its own name");
        assert!(check_name("Billing", taken.into_iter(), None).is_ok());
    }
}
