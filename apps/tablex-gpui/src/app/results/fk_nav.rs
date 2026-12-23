//! Foreign-key navigation from a cell of a table-data tab. "Open Referenced Row" opens the row
//! a foreign key of this table points at; "Show Referencing Rows" opens the rows of other tables
//! whose foreign key points at the cell's row. Both open the target table through
//! `open_found_row` (Find Data's rule: an unfiltered tab is reused, else a new tab opens) with the
//! key as a WHERE the user can see and edit.
//!
//! The keys come from the table's properties (`TableProperties::foreign_keys` / `references`),
//! prefetched once per table and session by `ensure_table_properties`; the filter is written by
//! `find_data::sql::key_filter`, so literals are quoted the way the dialect (and the session's
//! `sql_mode`) needs. A result that is not a table-data tab carries no source table: no items.

use super::super::*;
use crate::app::data_transfer::Namespace;
use crate::app::find_data::sql::key_filter;
use crate::catalog::TableProperties;
use crate::properties_model::LoadStatus;
use crate::sql_table::{BinaryLiteral, SqlDialect};
use engine_driver_api::sql::TableForeignKey;
use gpui::SharedString;
use gpui_component::menu::PopupMenu;

/// Which way a foreign key is followed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum Direction {
    /// A foreign key of this table: the row it points at.
    Referenced,
    /// A foreign key of another table that points at this one: the rows that hold it.
    Referencing,
}

/// Why a link cannot be followed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) enum Blocked {
    Loading,
    Failed(String),
    NullKey,
    Missing(String),
    Unwritable,
}

/// A table to open and the WHERE that picks the rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) struct FkJump {
    pub(in crate::app) namespace: Namespace,
    pub(in crate::app) table: String,
    pub(in crate::app) filter: String,
}

#[derive(Clone, Debug)]
pub(in crate::app) struct FkEntry {
    /// `customers (id) via fk_orders_customer`.
    pub(in crate::app) label: String,
    pub(in crate::app) jump: Result<FkJump, Blocked>,
}

/// The links of one cell, per direction (empty: no item).
#[derive(Clone, Debug, Default)]
pub(in crate::app) struct FkMenu {
    pub(in crate::app) referenced: Vec<FkEntry>,
    pub(in crate::app) referencing: Vec<FkEntry>,
}

/// One part of a key: the column to filter on in the target table and the cell's value.
pub(in crate::app) struct Part {
    pub(in crate::app) column: String,
    pub(in crate::app) data_type: String,
    pub(in crate::app) value: Option<String>,
}

/// The foreign keys of `props` that leave (`Referenced`) or reach (`Referencing`) `column`.
pub(in crate::app) fn links<'a>(props: &'a TableProperties, direction: Direction, column: &'a str) -> impl Iterator<Item = &'a TableForeignKey> + 'a {
    let list = match direction {
        Direction::Referenced => props.foreign_keys.as_deref(),
        Direction::Referencing => props.references.as_deref(),
    };
    links_in(list.unwrap_or_default(), direction, column)
}

/// The keys of `list` that leave or reach `column` (the lists of a driver's properties, or the virtual ones).
fn links_in<'a>(list: &'a [TableForeignKey], direction: Direction, column: &'a str) -> impl Iterator<Item = &'a TableForeignKey> + 'a {
    list.iter().filter(move |fk| own_columns(direction, fk).iter().any(|name| name == column))
}

/// The columns of this table that take part in `fk`.
fn own_columns(direction: Direction, fk: &TableForeignKey) -> &[String] {
    match direction {
        Direction::Referenced => &fk.columns,
        Direction::Referencing => &fk.referenced_columns,
    }
}

/// The table `fk` leads to, as the driver names it, and per key part the column to filter on
/// there and the column of this table that holds the value.
pub(in crate::app) fn target(direction: Direction, fk: &TableForeignKey) -> (&str, Vec<(&str, &str)>) {
    fn pairs<'a>(there: &'a [String], here: &'a [String]) -> Vec<(&'a str, &'a str)> {
        there.iter().zip(here).map(|(there, here)| (there.as_str(), here.as_str())).collect()
    }
    match direction {
        Direction::Referenced => (&fk.referenced_table, pairs(&fk.referenced_columns, &fk.columns)),
        Direction::Referencing => (&fk.table, pairs(&fk.columns, &fk.referenced_columns)),
    }
}

/// `schema.table` (PostgreSQL always; SQL Server and MySQL only for another schema or database)
/// as its qualifier and table. A table whose own name holds a dot is the one case this gets wrong.
pub(in crate::app) fn split_qualified(name: &str) -> (Option<&str>, &str) {
    match name.split_once('.') {
        Some((qualifier, table)) if !qualifier.is_empty() && !table.is_empty() => (Some(qualifier), table),
        _ => (None, name),
    }
}

/// Where a table named with `qualifier` lives, seen from `from`: another database on the engines
/// whose databases are the namespace (MySQL, MariaDB, ClickHouse), else another schema.
pub(in crate::app) fn target_namespace(from: &Namespace, kind: Option<ConnectionKind>, qualifier: Option<&str>) -> Namespace {
    let Some(qualifier) = qualifier else { return from.clone() };
    match kind {
        Some(ConnectionKind::Mysql | ConnectionKind::Mariadb | ConnectionKind::Clickhouse) => {
            Namespace { connection: from.connection.clone(), database: qualifier.to_owned(), schema: qualifier.to_owned() }
        }
        _ => Namespace { schema: qualifier.to_owned(), ..from.clone() },
    }
}

/// The WHERE of a key: one `column = literal` per part, joined with AND. A part that is NULL
/// matches nothing under MATCH SIMPLE, so it is refused rather than turned into `IS NULL`.
pub(in crate::app) fn jump_filter(dialect: SqlDialect, binary: BinaryLiteral, parts: &[Part]) -> Result<String, Blocked> {
    if parts.iter().any(|part| part.value.is_none()) {
        return Err(Blocked::NullKey);
    }
    let key: Vec<(String, String)> = parts.iter().map(|part| (part.column.clone(), part.data_type.clone())).collect();
    let values: Vec<Option<String>> = parts.iter().map(|part| part.value.clone()).collect();
    key_filter(dialect, binary, &key, &values).ok_or(Blocked::Unwritable)
}

/// The text a blocked link says (a tooltip).
pub(in crate::app) fn blocked_text(blocked: &Blocked) -> Option<SharedString> {
    Some(match blocked {
        Blocked::Loading => return None,
        Blocked::Failed(error) => error.clone().into(),
        Blocked::NullKey => t!("grid.fk_null").into_owned().into(),
        Blocked::Missing(column) => t!("grid.fk_column_missing", column = column.as_str()).into_owned().into(),
        Blocked::Unwritable => t!("grid.fk_unwritable").into_owned().into(),
    })
}

impl AppRoot {
    /// The comments of the columns of the tab's table (the table metadata already loaded), by column name; a
    /// column with none is not in it.
    pub(in crate::app) fn column_comments(&self, tab_id: u64) -> HashMap<&str, &str> {
        let Some(runtime) = self.workspace.runtime(tab_id) else { return HashMap::new() };
        runtime
            .structure_columns
            .iter()
            .filter_map(|column| {
                let comment = column.comment.as_deref()?.trim();
                (!comment.is_empty()).then_some((column.name.as_str(), comment))
            })
            .collect()
    }

    /// The foreign-key columns of a table-data tab's table, for the header's link icon.
    pub(in crate::app) fn fk_columns(&self, tab_id: u64) -> Option<&HashSet<String>> {
        self.workspace.tab(tab_id).filter(|tab| tab.query_mode.is_table_data())?;
        let fk_columns = &self.workspace.runtime(tab_id)?.columns_panel.props.fk_columns;
        (!fk_columns.is_empty()).then_some(fk_columns)
    }

    /// Fetches the table's properties as soon as its result shows, so the cell menu knows the
    /// keys by the time it opens. Cheap per frame (a key comparison); one `describe_object` per
    /// table and session, off the UI thread.
    pub(in crate::app) fn prefetch_fk_properties(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(tab) = self.workspace.tab(tab_id).filter(|tab| tab.query_mode.is_table_data()) else { return };
        let reachable = self.scenario_ui.service.is_some() || self.driver_runtime.sessions.contains_key(&tab.connection_id);
        if reachable && self.grid(tab_id).column_count() > 0 {
            self.ensure_table_properties(tab_id, cx);
        }
    }

    /// The links of the cell at `cell` (display coordinates); `None` when the result has none
    /// (not a table-data tab, no keys on the column, keys not asked for).
    pub(in crate::app) fn fk_menu(&self, tab_id: u64, cell: CellPosition) -> Option<FkMenu> {
        let tab = self.workspace.tab(tab_id).filter(|tab| tab.query_mode.is_table_data())?;
        let props = &self.workspace.runtime(tab_id)?.columns_panel.props;
        let Some(data) = props.data.as_deref() else {
            let (referenced, referencing) = match &props.status {
                LoadStatus::Loading => (Some(Blocked::Loading), None),
                LoadStatus::Failed(error) => (Some(Blocked::Failed(error.clone())), Some(Blocked::Failed(error.clone()))),
                _ => return None,
            };
            let entry = |blocked: Option<Blocked>| blocked.map(|blocked| FkEntry { label: String::new(), jump: Err(blocked) }).into_iter().collect();
            return Some(FkMenu { referenced: entry(referenced), referencing: entry(referencing) });
        };
        let grid = self.grid(tab_id);
        let column = self.source_column_for_display(tab_id, cell.column)?;
        let name = grid.column_name(column)?;
        let follow = self.fk_follow(tab, data, cell.row);
        // The virtual foreign keys of the user follow the table's own, their names marked.
        let (virtual_leaving, virtual_reaching) = self.tab_virtual_foreign_keys(tab);
        let entries = |direction| -> Vec<FkEntry> {
            let declared = match direction {
                Direction::Referenced => &virtual_leaving,
                Direction::Referencing => &virtual_reaching,
            };
            links(data, direction, name)
                .chain(links_in(declared, direction, name))
                .map(|fk| {
                    let columns = match direction {
                        Direction::Referenced => fk.referenced_columns.join(", "),
                        Direction::Referencing => fk.columns.join(", "),
                    };
                    let label = t!("grid.fk_via", table = target(direction, fk).0, columns = columns, name = fk.name.as_str()).into_owned();
                    FkEntry { label, jump: follow(direction, fk).map(|(jump, _)| jump) }
                })
                .collect()
        };
        let menu = FkMenu { referenced: entries(Direction::Referenced), referencing: entries(Direction::Referencing) };
        (!menu.referenced.is_empty() || !menu.referencing.is_empty()).then_some(menu)
    }

    /// Follows a key of the tab's table from display row `row`: where it leads and the key's parts.
    pub(in crate::app) fn fk_follow<'a>(
        &'a self,
        tab: &'a Tab,
        data: &'a TableProperties,
        row: usize,
    ) -> impl Fn(Direction, &TableForeignKey) -> Result<(FkJump, Vec<Part>), Blocked> + 'a {
        let from = Namespace { connection: tab.connection_id.clone(), database: tab.database.clone(), schema: tab.schema.clone().unwrap_or_default() };
        let kind = self.saved_connections.iter().find(|saved| saved.matches_id(&tab.connection_id)).map(|saved| saved.kind);
        let dialect = self.sql_table_dialect(tab);
        let binary = self.binary_literal_for_connection(&tab.connection_id);
        move |direction, fk| {
            let (target_name, pairs) = target(direction, fk);
            let (qualifier, table) = split_qualified(target_name);
            let parts = self.fk_parts(tab.id, data, &pairs, row)?;
            let filter = jump_filter(dialect, binary, &parts)?;
            Ok((FkJump { namespace: target_namespace(&from, kind, qualifier), table: table.to_owned(), filter }, parts))
        }
    }

    /// The parts of a key read from `row` (display row): `pairs` are (column there, column here).
    pub(in crate::app) fn fk_parts(&self, tab_id: u64, data: &TableProperties, pairs: &[(&str, &str)], row: usize) -> Result<Vec<Part>, Blocked> {
        let grid = self.grid(tab_id);
        let mut parts = Vec::with_capacity(pairs.len());
        for (there, here) in pairs {
            let index = (0..grid.column_count()).find(|index| grid.column_name(*index) == Some(*here)).ok_or_else(|| Blocked::Missing((*here).to_owned()))?;
            let position = CellPosition { row, column: index };
            let value = if grid.cell_is_null(position) { None } else { Some(grid.full_cell_text(position).ok_or(Blocked::Unwritable)?) };
            let data_type = data
                .columns
                .iter()
                .find(|column| column.name == *here)
                .map(|column| column.data_type.clone())
                .or_else(|| grid.native_type(index).or_else(|| grid.column_type(index)).map(str::to_owned))
                .unwrap_or_default();
            parts.push(Part { column: (*there).to_owned(), data_type, value });
        }
        Ok(parts)
    }

    /// The shortcut: follows the first link that can be followed from the cursor cell.
    fn open_fk_at_selection(&mut self, tab_id: u64, direction: Direction, window: &mut Window, cx: &mut Context<Self>) {
        if self.view(tab_id).grid_ui.inline_edit.is_some() {
            return;
        }
        let Some(cell) = self.view(tab_id).grid_ui.selection.borrow().range.map(|range| range.end) else { return };
        let Some(menu) = self.fk_menu(tab_id, cell) else { return };
        let entries = match direction {
            Direction::Referenced => menu.referenced,
            Direction::Referencing => menu.referencing,
        };
        if let Some(jump) = entries.into_iter().find_map(|entry| entry.jump.ok()) {
            self.open_found_row(&jump.namespace, &jump.table, &jump.filter, window, cx);
        }
    }
}

/// The two shortcuts, on the focused grid.
pub(super) fn with_fk_actions(grid: gpui::Stateful<gpui::Div>, tab_id: u64, cx: &mut Context<AppRoot>) -> gpui::Stateful<gpui::Div> {
    grid.on_action(cx.listener(move |this, _: &OpenReferencedRow, window, cx| this.open_fk_at_selection(tab_id, Direction::Referenced, window, cx)))
        .on_action(cx.listener(move |this, _: &ShowReferencingRows, window, cx| this.open_fk_at_selection(tab_id, Direction::Referencing, window, cx)))
}

/// The small link a foreign-key column's header shows.
pub(super) fn header_icon() -> Icon {
    Icon::empty().path("icons/link.svg").size(px(11.0)).text_color(theme::text_muted()).flex_shrink_0()
}

/// The items of the cell menu: one per direction (a submenu when several keys apply).
pub(super) fn append_menu(
    menu: PopupMenu,
    fk: Option<FkMenu>,
    root: gpui::WeakEntity<AppRoot>,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let Some(fk) = fk else { return menu };
    let menu = menu.separator();
    let menu = add_group(menu, Direction::Referenced, fk.referenced, &root, window, cx);
    add_group(menu, Direction::Referencing, fk.referencing, &root, window, cx)
}

fn add_group(
    menu: PopupMenu,
    direction: Direction,
    entries: Vec<FkEntry>,
    root: &gpui::WeakEntity<AppRoot>,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let (title, icon, selector) = match direction {
        Direction::Referenced => (t!("grid.open_referenced_row").into_owned(), "icons/link.svg", "fk-open-referenced"),
        Direction::Referencing => (t!("grid.show_referencing_rows").into_owned(), "icons/table-2.svg", "fk-show-referencing"),
    };
    match entries.as_slice() {
        [] => menu,
        [entry] => {
            let text = if matches!(entry.jump, Err(Blocked::Loading)) { t!("grid.fk_loading").into_owned() } else { title };
            menu.item(entry_item(text, entry, root, selector.to_owned()).icon(super::grid::cell_menu_icon(icon)))
        }
        _ => {
            let root = root.clone();
            menu.submenu_with_icon(Some(super::grid::cell_menu_icon(icon)), title, window, cx, move |submenu, _, _| {
                entries
                    .iter()
                    .enumerate()
                    .fold(submenu, |submenu, (index, entry)| submenu.item(entry_item(entry.label.clone(), entry, &root, format!("{selector}-{index}"))))
            })
        }
    }
}

/// An item that follows `entry`; a blocked one is disabled and says why in its tooltip.
fn entry_item(text: String, entry: &FkEntry, root: &gpui::WeakEntity<AppRoot>, selector: String) -> PopupMenuItem {
    let reason = entry.jump.as_ref().err().and_then(blocked_text);
    let jump = entry.jump.clone().ok();
    let root = root.clone();
    PopupMenuItem::element(move |_, _| {
        let id = selector.clone();
        div()
            .id(SharedString::from(selector.clone()))
            .debug_selector(move || id.clone())
            .child(text.clone())
            .when_some(reason.clone(), |this, reason| {
                this.tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(reason.clone()).build(window, cx))
            })
    })
    .disabled(jump.is_none())
    .on_click(move |_, window, app| {
        let Some(jump) = &jump else { return };
        let _ = root.update(app, |this, cx| this.open_found_row(&jump.namespace, &jump.table, &jump.filter, window, cx));
    })
}

#[cfg(test)]
mod live;

#[cfg(test)]
mod tests {
    use super::*;
    use engine_driver_api::sql::TableColumn;

    fn fk(name: &str, table: &str, columns: &[&str], referenced_table: &str, referenced_columns: &[&str]) -> TableForeignKey {
        let list = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect::<Vec<_>>();
        TableForeignKey {
            name: name.into(),
            table: table.into(),
            columns: list(columns),
            referenced_table: referenced_table.into(),
            referenced_columns: list(referenced_columns),
            on_update: None,
            on_delete: None,
            definition: None,
        }
    }

    fn props() -> TableProperties {
        TableProperties {
            columns: vec![TableColumn { name: "id".into(), data_type: "integer".into(), ..TableColumn::default() }],
            foreign_keys: Some(vec![
                fk("fk_customer", "public.orders", &["customer_id"], "public.customers", &["id"]),
                fk("fk_billing", "public.orders", &["customer_id", "region"], "public.billing", &["customer_id", "region"]),
                fk("fk_region", "public.orders", &["region"], "public.regions", &["code"]),
            ]),
            references: Some(vec![
                fk("fk_lines", "public.order_lines", &["order_id"], "public.orders", &["id"]),
                fk("fk_ships", "public.shipments", &["order_id", "line_no"], "public.orders", &["id", "line_no"]),
            ]),
            ..TableProperties::default()
        }
    }

    fn names<'a>(props: &'a TableProperties, direction: Direction, column: &'a str) -> Vec<&'a str> {
        links(props, direction, column).map(|fk| fk.name.as_str()).collect()
    }

    #[test]
    fn a_column_maps_to_every_key_it_takes_part_in() {
        let props = props();
        assert_eq!(names(&props, Direction::Referenced, "customer_id"), ["fk_customer", "fk_billing"], "a column of two keys");
        assert_eq!(names(&props, Direction::Referenced, "region"), ["fk_billing", "fk_region"]);
        assert!(names(&props, Direction::Referenced, "id").is_empty());
        assert_eq!(names(&props, Direction::Referencing, "id"), ["fk_lines", "fk_ships"]);
        assert_eq!(names(&props, Direction::Referencing, "line_no"), ["fk_ships"]);
        assert!(names(&props, Direction::Referencing, "customer_id").is_empty());
        // A driver that reports neither list has no links.
        assert!(names(&TableProperties::default(), Direction::Referenced, "id").is_empty());
    }

    #[test]
    fn each_direction_filters_the_other_table_by_the_value_held_here() {
        let props = props();
        let keys = props.foreign_keys.as_ref().unwrap();
        assert_eq!(target(Direction::Referenced, &keys[1]), ("public.billing", vec![("customer_id", "customer_id"), ("region", "region")]));
        assert_eq!(target(Direction::Referenced, &keys[0]), ("public.customers", vec![("id", "customer_id")]));
        let refs = props.references.as_ref().unwrap();
        assert_eq!(target(Direction::Referencing, &refs[1]), ("public.shipments", vec![("order_id", "id"), ("line_no", "line_no")]));
    }

    #[test]
    fn a_qualified_name_splits_at_its_first_dot() {
        assert_eq!(split_qualified("public.customers"), (Some("public"), "customers"));
        assert_eq!(split_qualified("customers"), (None, "customers"));
        assert_eq!(split_qualified("sales.order.lines"), (Some("sales"), "order.lines"));
        assert_eq!(split_qualified(".x"), (None, ".x"));
        assert_eq!(split_qualified("x."), (None, "x."));
    }

    #[test]
    fn the_qualifier_is_a_schema_or_a_database_by_engine() {
        let from = Namespace { connection: "c".into(), database: "shop".into(), schema: "public".into() };
        assert_eq!(target_namespace(&from, Some(ConnectionKind::Postgres), None), from);
        let schema = target_namespace(&from, Some(ConnectionKind::Postgres), Some("crm"));
        assert_eq!((schema.database.as_str(), schema.schema.as_str()), ("shop", "crm"));
        let mssql = target_namespace(&from, Some(ConnectionKind::Mssql), Some("dbo"));
        assert_eq!((mssql.database.as_str(), mssql.schema.as_str()), ("shop", "dbo"));
        for kind in [ConnectionKind::Mysql, ConnectionKind::Mariadb] {
            let database = target_namespace(&from, Some(kind), Some("crm"));
            assert_eq!((database.database.as_str(), database.schema.as_str()), ("crm", "crm"), "{kind:?}");
        }
    }

    fn part(column: &str, data_type: &str, value: Option<&str>) -> Part {
        Part { column: column.into(), data_type: data_type.into(), value: value.map(str::to_owned) }
    }

    #[test]
    fn a_key_is_one_term_per_part() {
        let filter = |parts: &[Part]| jump_filter(SqlDialect::POSTGRES, BinaryLiteral::Postgres, parts);
        assert_eq!(filter(&[part("id", "integer", Some("42"))]).unwrap(), "\"id\" = 42");
        assert_eq!(filter(&[part("a", "integer", Some("1")), part("b", "text", Some("x"))]).unwrap(), "\"a\" = 1 AND \"b\" = 'x'");
        assert_eq!(filter(&[part("id", "uuid", Some("6f9619ff-8b86-d011-b42d-00c04fc964ff"))]).unwrap(), "\"id\" = '6f9619ff-8b86-d011-b42d-00c04fc964ff'");
    }

    #[test]
    fn a_null_part_gives_no_filter() {
        let parts = [part("a", "integer", Some("1")), part("b", "text", None)];
        assert_eq!(jump_filter(SqlDialect::POSTGRES, BinaryLiteral::Postgres, &parts), Err(Blocked::NullKey));
    }

    #[test]
    fn literals_and_names_follow_the_dialect() {
        let text = [part("na`me\"", "varchar(20)", Some("it's a\\b"))];
        assert_eq!(jump_filter(SqlDialect::POSTGRES, BinaryLiteral::Postgres, &text).unwrap(), "\"na`me\"\"\" = 'it''s a\\b'");
        // MySQL doubles the backslash, quotes names with backticks.
        let mysql = [part("name", "varchar(20)", Some("it's a\\b"))];
        assert_eq!(jump_filter(SqlDialect::MYSQL, BinaryLiteral::HexString, &mysql).unwrap(), "`name` = 'it''s a\\\\b'");
        // ANSI_QUOTES (the driver reports `"` quotes with backslash escapes): names with `"`, text with the escape.
        let ansi = SqlDialect { identifier_quote: '"', double_quote_identifiers: true, ..SqlDialect::MYSQL };
        assert_eq!(jump_filter(ansi, BinaryLiteral::HexString, &mysql).unwrap(), "\"name\" = 'it''s a\\\\b'");
        // A name whose backslash this dialect cannot quote unambiguously is refused.
        let ambiguous = [part("a\\b", "integer", Some("1"))];
        assert_eq!(jump_filter(ansi, BinaryLiteral::HexString, &ambiguous), Err(Blocked::Unwritable));
        // NO_BACKSLASH_ESCAPES: the backslash stays single.
        let plain = SqlDialect { backslash_escapes: false, ..SqlDialect::MYSQL };
        assert_eq!(jump_filter(plain, BinaryLiteral::HexString, &mysql).unwrap(), "`name` = 'it''s a\\b'");
        // SQL Server quotes names its own way and a byte string as 0x...
        let binary = [part("id", "varbinary(16)", Some("0xDEADBEEF"))];
        assert!(jump_filter(SqlDialect::MSSQL, BinaryLiteral::Hex0x, &binary).unwrap().ends_with("= 0xDEADBEEF"));
    }
}
