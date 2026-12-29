use super::super::*;
use super::find::FindTarget;
use super::row_gate::{named_on, MenuTarget};
use super::sticky::under_sticky;
use gpui::ScrollHandle;
use gpui_component::menu::PopupMenu;

/// Bytes of a staged value a cell lays out: a staged hex literal loaded from a
/// file can be megabytes long, and one text line that long is never shaped.
const PENDING_CELL_DISPLAY_BYTES: usize = 2048;

/// A staged value as its cell shows it: the whole text, or its first
/// [`PENDING_CELL_DISPLAY_BYTES`] bytes and `…`. Only a long value allocates.
pub(super) fn pending_cell_preview(text: &Arc<str>) -> gpui::SharedString {
    if text.len() <= PENDING_CELL_DISPLAY_BYTES {
        return gpui::SharedString::new(Arc::clone(text));
    }
    let mut cut = PENDING_CELL_DISPLAY_BYTES;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    gpui::SharedString::from(format!("{}…", &text[..cut]))
}

/// Largest share of the grid's width the sticky block (gutter and pinned
/// columns) may take; wider ones scroll like the other columns.
const STICKY_MAX_SHARE: f32 = 0.6;

/// The text of body cell (`row`, `column`); of a column that can slide under the sticky block it is
/// shifted at prepaint to the block's visible edge.
fn cell_text(
    scroll: &ScrollHandle,
    shift: Option<crate::grid::EdgeShift>,
    row: usize,
    column: usize,
    text: gpui::SharedString,
) -> gpui::AnyElement {
    #[cfg(test)]
    let text = match shift {
        // Marks where the text starts (the left of the element it sits in).
        Some(_) => div()
            .debug_selector(move || format!("grid-body-text-{row}-{column}"))
            .child(text)
            .into_any_element(),
        None => text.into_any_element(),
    };
    #[cfg(not(test))]
    let _ = (row, column);
    under_sticky(scroll, shift, text)
}

/// The Generate Value submenu of the cell menu and of the header menu: the values staged over the selected cells.
pub(in crate::app) fn generate_value_submenu(
    root: gpui::WeakEntity<AppRoot>,
    tab_id: u64,
    // The cell menu's target; `None` for the header menu, which acts on the picked columns as they are.
    target: Option<std::rc::Rc<MenuTarget>>,
    // The NULL entry is the cell menu's Set NULL under another name: where that cannot run, neither can this.
    null_allowed: bool,
) -> impl Fn(gpui_component::menu::PopupMenu, &mut Window, &mut Context<gpui_component::menu::PopupMenu>) -> gpui_component::menu::PopupMenu + 'static {
    move |submenu, _, _| {
        let generate_root = root.clone();
        let target = target.clone();
        let submenu = [
            ("grid-generate-empty", "Empty String", crate::app::results::context_menu::GenerateKind::EmptyString, "icons/type.svg"),
            ("grid-generate-null", "NULL", crate::app::results::context_menu::GenerateKind::Null, "icons/circle-x.svg"),
            ("grid-generate-datetime", "Current DateTime", crate::app::results::context_menu::GenerateKind::CurrentDateTime, "icons/calendar-clock.svg"),
            ("grid-generate-date", "Current Date", crate::app::results::context_menu::GenerateKind::CurrentDate, "icons/calendar-days.svg"),
            ("grid-generate-uuid", "UUID", crate::app::results::context_menu::GenerateKind::Uuid, "icons/key-round.svg"),
        ].into_iter().fold(submenu, |submenu, (selector, label, kind, icon)| {
            let root = generate_root.clone();
            let target = target.clone();
            let disabled = !null_allowed && matches!(kind, crate::app::results::context_menu::GenerateKind::Null);
            submenu.item(named_item(selector, label, icon).disabled(disabled).on_click(move |_, _, app| {
                let _ = root.update(app, |this, cx| {
                    if !still_holds(this, tab_id, target.as_deref(), cx) {
                        return;
                    }
                    if let Err(error) = this.generate_context_selection(tab_id, kind, cx) {
                        this.view_mut(tab_id).detail_ui.error = Some(error); this.notify_tab(tab_id, cx);
                    }
                });
            }))
        });
        submenu
            .item(PopupMenuItem::new(t!("grid.increment")).icon(cell_menu_icon("icons/hash.svg")).on_click({
                let root = generate_root.clone();
                let target = target.clone();
                move |_, window, app| {
                    let _ = root.update(app, |this, cx| {
                        if still_holds(this, tab_id, target.as_deref(), cx) {
                            this.open_context_increment_dialog(tab_id, window, cx);
                        }
                    });
                }
            }))
            .separator()
            .item(
                PopupMenuItem::new(t!("grid.snowflake"))
                    .icon(cell_menu_icon("icons/snowflake.svg"))
                    .on_click({
                        let root = generate_root.clone();
                        let target = target.clone();
                        move |_, window, app| {
                            let _ = root.update(app, |this, cx| {
                                if still_holds(this, tab_id, target.as_deref(), cx) {
                                    this.open_context_snowflake_dialog(tab_id, window, cx)
                                }
                            });
                        }
                    }),
            )
    }
}

fn still_holds(this: &mut AppRoot, tab_id: u64, target: Option<&MenuTarget>, cx: &mut Context<AppRoot>) -> bool {
    target.is_none_or(|target| this.menu_still_holds(tab_id, target, cx))
}

/// A click on a row item: `act` on what the menu was built for, or why it no longer can.
fn on_target(
    root: gpui::WeakEntity<AppRoot>,
    tab_id: u64,
    target: std::rc::Rc<MenuTarget>,
    act: fn(&mut AppRoot, u64, &mut Window, &mut Context<AppRoot>),
) -> impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static {
    move |_, window, app| {
        let _ = root.update(app, |this, cx| {
            if this.menu_still_holds(tab_id, &target, cx) {
                act(this, tab_id, window, cx);
            }
        });
    }
}

/// The outline of picked columns, drawn over one cell: the sides that are an edge of the block.
fn column_outline(left: bool, right: bool, top: bool, bottom: bool, row: usize, column: usize) -> Div {
    div()
        .debug_selector(move || format!("grid-column-outline-{row}-{column}"))
        .absolute()
        .inset_0()
        .when(left, |this| this.border_l_1())
        .when(right, |this| this.border_r_1())
        .when(top, |this| this.border_t_1())
        .when(bottom, |this| this.border_b_1())
        .border_color(theme::accent())
}

/// The line closing the sticky block, over the cells that scroll under it.
fn sticky_divider() -> Div {
    div()
        .absolute()
        .top_0()
        .bottom_0()
        .right_0()
        .w(px(1.0))
        .bg(theme::border_strong())
}

pub(in crate::app) fn cell_menu_icon(path: &'static str) -> Icon {
    Icon::empty().path(path).size(px(12.0))
}

/// First key of a Mongo sort document and whether it sorts descending.
fn first_sort_key(sort: &str) -> Option<(String, bool)> {
    if sort.is_empty() {
        return None;
    }
    let document: serde_json::Map<String, serde_json::Value> = serde_json::from_str(sort).ok()?;
    let (key, direction) = document.into_iter().next()?;
    Some((key, direction.as_f64()? < 0.0))
}

/// The sort a result already has, resolved once per frame for the header
/// sort buttons.
pub(in crate::app) struct HeaderSort {
    /// Database sort: column name and whether it is descending.
    pub database: Option<(String, bool)>,
    /// Page-only sort: source column and whether it is descending.
    pub page: Option<(usize, bool)>,
}

/// What one header's sort button shows and its menu checks.
#[derive(Clone, Copy)]
pub(in crate::app) struct ColumnSort {
    /// Database sort on this column (`true` = descending).
    pub database: Option<bool>,
    /// Page-only sort on this column (`true` = descending).
    pub page: Option<bool>,
    pub can_database_sort: bool,
}

/// Entries of a header sort menu: the same sorts as the cell context menu,
/// run for this column, with a check on the sort the column has.
pub(in crate::app) fn sort_menu_items(
    tab_id: u64,
    column: usize,
    sort: ColumnSort,
    root: &gpui::WeakEntity<AppRoot>,
) -> Vec<PopupMenuItem> {
    let ColumnSort {
        database,
        page,
        can_database_sort,
        ..
    } = sort;
    // The same words and icons as the cell's right-click menu.
    let choice = |label: std::borrow::Cow<'static, str>, icon: &'static str, descending: bool, database_sort: bool| {
        let checked = if database_sort { database } else { page } == Some(descending);
        let root = root.clone();
        PopupMenuItem::new(label)
            .icon(cell_menu_icon(icon))
            .checked(checked)
            .disabled(database_sort && !can_database_sort)
            .on_click(move |_, window, app| {
                let _ = root.update(app, |this, cx| {
                    if database_sort {
                        this.sort_column_database(tab_id, column, descending, window, cx);
                    } else {
                        this.sort_column_page(tab_id, column, descending, window, cx);
                    }
                });
            })
    };
    let root = root.clone();
    vec![
        choice(t!("grid.sort_database_ascending"), "icons/database.svg", false, true),
        choice(t!("grid.sort_database_descending"), "icons/database.svg", true, true),
        PopupMenuItem::separator(),
        choice(t!("grid.sort_current_page_ascending"), "icons/arrow-up.svg", false, false),
        choice(t!("grid.sort_current_page_descending"), "icons/arrow-down.svg", true, false),
        PopupMenuItem::separator(),
        PopupMenuItem::new(t!("grid.clear_sort"))
            .icon(cell_menu_icon("icons/eraser.svg"))
            .disabled(database.is_none() && page.is_none())
            .on_click(move |_, window, app| {
                let _ = root.update(app, |this, cx| this.clear_context_sort(tab_id, window, cx));
            }),
    ]
}

/// The first row of a header menu for a column that has a comment: its name, the comment under it.
pub(in crate::app) fn column_comment_item(name: gpui::SharedString, comment: gpui::SharedString) -> PopupMenuItem {
    PopupMenuItem::element(move |_, _| {
        div()
            .debug_selector(|| "grid-header-menu-comment".into())
            .max_w(px(280.0))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .child(div().font_weight(gpui::FontWeight::SEMIBOLD).text_color(theme::text()).truncate().child(name.clone()))
            .child(div().text_size(px(11.0)).text_color(theme::text_muted()).whitespace_normal().child(comment.clone()))
    })
    .disabled(true)
}

/// The height of the header's second line (the column type at 10 px).
const HEADER_TYPE_LINE: f32 = 16.0;

/// The sort button at the right end of a header's name row; its menu is
/// [`sort_menu_items`].
fn header_sort_button(
    tab_id: u64,
    column: usize,
    sort: ColumnSort,
    // DynamoDB orders by one column only, when the query allows it: the others do not look sortable (their menu still sorts
    // the loaded rows).
    one_sort_column: bool,
    root: gpui::WeakEntity<AppRoot>,
    comment: Option<(gpui::SharedString, gpui::SharedString)>,
) -> impl IntoElement {
    let (path, color, state) = match (sort.database, sort.page) {
        (Some(descending), _) => (
            if descending { "icons/arrow-up-z-a.svg" } else { "icons/arrow-down-a-z.svg" },
            theme::accent(),
            if descending { "database-desc" } else { "database-asc" },
        ),
        (None, Some(descending)) => (
            if descending { "icons/arrow-up-z-a.svg" } else { "icons/arrow-down-a-z.svg" },
            theme::text_muted(),
            if descending { "page-desc" } else { "page-asc" },
        ),
        (None, None) if one_sort_column && !sort.can_database_sort => {
            ("icons/chevrons-up-down.svg", gpui::Rgba { a: 0.25, ..theme::text_faint() }, "unavailable")
        }
        (None, None) => ("icons/chevrons-up-down.svg", theme::text_faint(), "none"),
    };
    let open_root = root.clone();
    Button::new(("grid-header-sort", column))
        .icon(Icon::empty().path(path).size(px(12.0)).text_color(color))
        .ghost()
        .xsmall()
        .compact()
        .flex_shrink_0()
        .debug_selector(move || format!("grid-header-sort-{column}-{state}"))
        .when(sort.database.is_none() && sort.page.is_some(), |this| {
            this.tooltip(t!("grid.sorted_on_the_loaded_rows_only"))
        })
        .dropdown_menu_with_anchor(gpui::Anchor::TopRight, move |menu, _, _| {
            // Built when the menu opens, so the checks follow the sort then.
            let menu = menu.min_w(px(220.0)).check_side(gpui_component::Side::Right);
            // The column's comment under its name, when it has one.
            let menu = match &comment {
                Some((name, comment)) => menu.item(column_comment_item(name.clone(), comment.clone())).separator(),
                None => menu,
            };
            sort_menu_items(tab_id, column, sort, &root)
                .into_iter()
                .fold(menu, |menu, item| menu.item(item))
        })
        .on_open_change(move |open, _, app| {
            let _ = open_root.update(app, |this, cx| {
                let ui = &mut this.view_mut(tab_id).grid_ui;
                if *open {
                    ui.sort_menu = Some(column);
                } else if ui.sort_menu == Some(column) {
                    ui.sort_menu = None;
                } else {
                    return;
                }
                this.notify_tab(tab_id, cx);
            });
        })
}

/// A cell-menu entry that sends `action`, found by `selector` in tests.
fn action_item(selector: &'static str, label: impl Into<gpui::SharedString>, icon: &'static str, action: Box<dyn gpui::Action>, disabled: bool) -> PopupMenuItem {
    named_item(selector, label, icon).action(action).disabled(disabled)
}

/// A cell-menu entry found by `selector` in tests.
fn named_item(selector: &'static str, label: impl Into<gpui::SharedString>, icon: &'static str) -> PopupMenuItem {
    let label = label.into();
    PopupMenuItem::element(move |_, _| div().debug_selector(move || selector.into()).child(label.clone())).icon(cell_menu_icon(icon))
}

/// Database sort stays visible but disabled when the active result cannot run a table sort, so capability state is
/// honest instead of silently hiding the action.
fn sort_items(menu: PopupMenu, can_database_sort: bool) -> PopupMenu {
    menu.menu_with_icon_and_disabled(
        t!("grid.sort_database_ascending"),
        cell_menu_icon("icons/database.svg"),
        Box::new(SortGridDatabaseAscending),
        !can_database_sort,
    )
    .menu_with_icon_and_disabled(
        t!("grid.sort_database_descending"),
        cell_menu_icon("icons/database.svg"),
        Box::new(SortGridDatabaseDescending),
        !can_database_sort,
    )
    .separator()
    .menu_with_icon(
        t!("grid.sort_current_page_ascending"),
        cell_menu_icon("icons/arrow-up.svg"),
        Box::new(SortGridPageAscending),
    )
    .menu_with_icon(
        t!("grid.sort_current_page_descending"),
        cell_menu_icon("icons/arrow-down.svg"),
        Box::new(SortGridPageDescending),
    )
    .menu_with_icon(
        t!("grid.clear_sort"),
        cell_menu_icon("icons/eraser.svg"),
        Box::new(ClearGridSort),
    )
}

fn database_sort_note(menu: PopupMenu, can_database_sort: bool) -> PopupMenu {
    menu.when(!can_database_sort, |menu| {
        menu.label(t!("grid.database_sort_needs"))
            .label(t!("grid.a_connected_table"))
    })
}

/// Width of the line that says why Clone as New Row is unavailable: it wraps inside the menu.
const CLONE_REASON_WIDTH: f32 = 240.0;

/// Why the entry above cannot run. A label would stay on one line and be cut at the menu's edge: the reason wraps.
pub(super) fn blocked_reason_item(reason: std::borrow::Cow<'static, str>) -> PopupMenuItem {
    PopupMenuItem::element(move |_, _| {
        div()
            .debug_selector(|| "clone-blocked-reason".into())
            .w(px(CLONE_REASON_WIDTH))
            .py_1()
            .text_xs()
            .text_color(theme::text_muted())
            .child(reason.clone())
    })
    .disabled(true)
}

/// Which row actions the grid's context menu offers for a tab's result.
#[derive(Clone, Copy)]
struct GridRowActions {
    /// Pinning applies to this result, and whether staged edits forbid it now.
    can_pin: bool,
    pin_locked: bool,
    can_stage_row: bool,
    /// A table result on an open connection: Copy As SQL and SQL export work.
    sql_connected: bool,
    /// A database sort can run: it reopens a closed or lost connection first.
    can_sql_sort: bool,
    /// The connection speaks SQL (so Copy As SQL is offered, disabled when the result is no table).
    sql_connection: bool,
}

impl AppRoot {
    pub(in crate::app) fn render_result_row(
        &self,
        tab_id: u64,
        row: usize,
        layout: &crate::grid::ColumnLayout,
        selection: &crate::grid::GridSelection,
        columns: &crate::grid::ColumnWindow,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        use crate::grid::CellPosition;

        // Per-row (not per-cell) lookups.
        let view = self.view(tab_id);
        let runtime = self.workspace.runtime(tab_id);
        let grid = runtime.map_or(&self.empty_grid, |runtime| &runtime.grid);
        let source_columns = grid.column_count();
        let pending_delete =
            runtime.is_some_and(|runtime| runtime.pending_deleted_rows.contains(&row));
        // A row staged for insert, shown among the loaded rows (its number among the staged ones, and what it sends).
        let staged_insert = runtime.and_then(|runtime| runtime.staged_insert_at(row));
        // Committed by a partial Apply: the cells still show the old values.
        let applied = runtime.is_some_and(|runtime| runtime.row_is_applied(row));
        // Possibly committed (the driver could not tell): still staged.
        let unknown = runtime.is_some_and(|runtime| runtime.row_is_unknown(row));
        let row_edit = view
            .grid_ui
            .inline_edit
            .as_ref()
            .filter(|edit| edit.position.row == row);
        // Settings the row reads once (plain fields; the font clone is a
        // refcount bump).
        let display = &self.grid_display;
        // Pinned columns drawn in the sticky block (see `sticky`).
        let frozen = view.grid_ui.frozen;
        // Culled rows keep the full content width so scrollbar and header
        // alignment do not move.
        let mut result = div()
            .relative()
            .w(px(columns.total_width))
            .h(px(theme::ROW_HEIGHT))
            .flex()
            .items_center()
            .text_size(px(display.font_size))
            .when_some(display.font_family.clone(), |this, family| {
                this.font_family(family)
            })
            .text_color(theme::text());
        if row % 2 == 1 {
            result = result.bg(theme::grid_alt_row());
        }
        // The row of a selection that stays within one row (a clicked cell, or a run of cells
        // along it) is tinted across the grid, so its other values are easy to follow. A
        // selection over several rows (select all, a column, a drag) tints none. Pending-delete
        // and refresh marks still win.
        let current_row = selection.columns.is_none()
            && selection.range.is_some_and(|range| {
                let range = range.normalized();
                range.start.row == range.end.row && range.end.row == row
            });
        if current_row {
            result = result.bg(gpui::Rgba {
                a: 0.15,
                ..theme::accent()
            });
        }
        if pending_delete {
            result = result.bg(gpui::Rgba {
                a: 0.12,
                ..theme::danger()
            });
        }
        if staged_insert.is_some() {
            result = result.bg(gpui::Rgba {
                a: 0.14,
                ..theme::success()
            });
        }
        if unknown {
            result = result.bg(gpui::Rgba {
                a: 0.28,
                ..theme::warning()
            });
        } else if applied {
            result = result.bg(gpui::Rgba {
                a: 0.12,
                ..theme::warning()
            });
        }
        result = result.border_b_1().border_color(theme::border());
        let gutter = div()
            .id(("grid-gutter", row))
            .w(px(layout.gutter_width))
            .h_full()
            .px(px(8.0))
            .flex()
            .flex_shrink_0()
            .items_center()
            .bg(theme::grid_gutter())
            .debug_selector(move || format!("grid-body-gutter-{row}"))
            .child(
                div()
                    .debug_selector(move || format!("pending-delete-row-{row}"))
                    .w(px(if pending_delete || applied || unknown || staged_insert.is_some() { 10.0 } else { 0.0 }))
                    .flex_shrink_0()
                    .overflow_hidden()
                    .text_color(if staged_insert.is_some() {
                        theme::success()
                    } else if (applied || unknown) && !pending_delete {
                        theme::warning()
                    } else {
                        theme::danger()
                    })
                    .when(staged_insert.is_some(), |this| this.child("+"))
                    .when(pending_delete && !unknown, |this| this.child("−"))
                    .when(unknown, |this| this.child("?"))
                    .when(applied && !unknown && !pending_delete, |this| this.child("↻")),
            )
            .when(current_row, |this| this.text_color(theme::accent()))
            // Numbers count the loaded rows only: a staged row has none until it is stored.
            .when(display.show_row_numbers && staged_insert.is_none(), |this| {
                this.child((row + 1 - grid.staged_before(row)).to_string())
            })
            // Double-click on the gutter of a staged row: its values as JSON.
            .when_some(staged_insert, |this, (index, _)| {
                this.on_click(cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                    if event.click_count() >= 2 {
                        this.open_staged_sql_insert_editor(tab_id, index, window, cx);
                    }
                }))
            });
        // The gutter and the pinned columns (if any) form the sticky block, drawn last (on top of
        // what scrolls under it); the row holds an empty placeholder of the block's width so the
        // scrolling cells keep their places.
        let sticky_width = layout.gutter_width + layout.leading_width(frozen);
        result = result.child(div().w(px(sticky_width)).h_full().flex_shrink_0());
        let mut sticky_cells = Some(div().flex().items_center().size_full().child(gutter));

        // Picked columns (header click): outlined as one block, so the sides are drawn on the first and last cell of a
        // span and the top and bottom on the first and last row, instead of every cell on its own.
        let picked = selection.columns.as_ref();
        let (first_row, last_row) = (row == 0, selection.range.is_some_and(|range| range.normalized().end.row == row));
        let display_column_count = view.display_column_count(source_columns);
        let scroll = &view.grid_horizontal_scroll;
        // Find-bar highlights: this row's matches (a sub-slice of the sorted
        // match list, found by binary search) and the current match; both are
        // allocation-free and empty when no search is active.
        let find = &view.grid_ui.find;
        let find_row = find.matches.row_cells(row);
        let find_current = find.current_cell();
        // The cell marked for compare, outlined so it can be found again (at most one per grid).
        let marked_column = self.marked_column_in_row(tab_id, row);
        // The cells the Value panel compares now (what a Compare with Marked, Clipboard or Original reads, or the two cells),
        // outlined so they stay found when the selection moves on; a compare of documents is of whole rows and gets none.
        let compared = self
            .panel_compares
            .get(&tab_id)
            .filter(|panel| panel.source != crate::app::ddl_compare::CompareSource::Documents)
            .map(|panel| panel.at.normalized())
            .filter(|range| range.start.row <= row && row <= range.end.row);
        // Columns highlighted from the header menu (a name lookup per cell only when some are).
        let tints = &view.grid_ui.column_tints;
        let pinned_segment = crate::grid::ColumnSegment {
            columns: 0..frozen,
            spacer: 0.0,
        };
        for segment in std::iter::once(&pinned_segment)
            .filter(|segment| !segment.columns.is_empty())
            .chain(columns.iter())
        {
            if segment.spacer > 0.0 {
                result = result.child(div().w(px(segment.spacer)).h_full().flex_shrink_0());
            }
            for column in segment.columns.clone() {
                let Some(source_column) = view.source_column_for_display(column, source_columns)
                else {
                    continue;
                };
                let in_selection = selection.includes(CellPosition { row, column });
                let tint = if tints.is_empty() { None } else { grid.column_name(source_column).and_then(|name| tints.get(name)) };
                let position = CellPosition { row, column };
                let find_match = !find_row.is_empty()
                    && find_row
                        .binary_search_by_key(&column, |cell| cell.column)
                        .is_ok();
                let find_is_current = find_match && find_current == Some(position);
                let edit_info = row_edit
                    .filter(|edit| edit.position.column == column)
                    .map(|edit| (edit.floating, edit.read_only));
                let editing = edit_info.is_some();
                let floating_editing = edit_info.is_some_and(|(floating, _)| floating);
                let pending_text = runtime
                    .and_then(|runtime| runtime.pending_cell_text(position))
                    .map(pending_cell_preview);
                let is_pending = pending_text.is_some();
                let width = layout
                    .widths
                    .get(column)
                    .copied()
                    .unwrap_or(crate::grid::ColumnLayout::DEFAULT_WIDTH);
                let mut cell = div()
                    .id(("grid-cell", row * display_column_count + column))
                    .w(px(width))
                    .h_full()
                    .px(px(8.0))
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .when(floating_editing, |this| this.relative())
                    .when(!floating_editing, |this| this.overflow_hidden())
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .border_r_1()
                    .border_color(theme::border())
                    .text_color(theme::text())
                    .debug_selector(move || format!("grid-body-cell-{row}-{column}"));
                // The column partly under the sticky block starts its text at the visible edge,
                // where its header puts the name (shifted at prepaint; the room it needs is kept
                // at the right).
                let edge_shift = columns
                    .edge
                    .as_ref()
                    .and_then(|edge| edge.shift(&layout.widths, column))
                    .filter(|_| !editing);
                if let Some(reserve) = edge_shift.map(|shift| shift.reserve()).filter(|r| *r > 0.0) {
                    cell = cell.pr(px(8.0 + reserve));
                }
                if editing {
                    cell = self.inline_editor_cell(
                        cell,
                        tab_id,
                        row * display_column_count + column,
                        width,
                        cx,
                    );
                } else if let Some(text) = pending_text {
                    // A staged NULL reads muted like a stored one; a staged
                    // string `NULL` keeps the normal text color. Only staged
                    // cells scan the (short) staged list.
                    let staged_null = runtime.is_some_and(|runtime| {
                        runtime.pending_edits.iter().any(|edit| {
                            edit.row == row
                                && edit.column == column
                                && matches!(edit.request.value, MutationValue::Null)
                        })
                    });
                    if staged_null {
                        cell = cell
                            .text_color(grid_cell_text_color(true))
                            .child(cell_text(scroll, edge_shift, row, column, display.null_text.clone()));
                    } else {
                        cell = cell.child(cell_text(scroll, edge_shift, row, column, text));
                    }
                } else if let Some((_, request)) = staged_insert {
                    // What the insert sends; a column it leaves out is filled by the server.
                    let sent = grid.column_name(source_column).and_then(|name| {
                        request.values.iter().find(|(sent, _)| sent == name).map(|(_, value)| value)
                    });
                    let (text, muted) = match sent {
                        Some(MutationValue::Null) => (display.null_text.clone(), true),
                        Some(MutationValue::Text(text) | MutationValue::Number(text)) => {
                            (pending_cell_preview(&Arc::from(text.as_str())), false)
                        }
                        Some(MutationValue::Boolean(value)) => (value.to_string().into(), false),
                        None => (t!("grid.staged_insert_auto").into_owned().into(), true),
                    };
                    cell = cell
                        .text_color(grid_cell_text_color(muted))
                        .child(cell_text(scroll, edge_shift, row, column, text));
                } else {
                    let position = CellPosition {
                        row,
                        column: source_column,
                    };
                    // Real NULLs read as a placeholder, not data — muted, so
                    // they stand apart from a literal 'NULL' string value.
                    let (text, is_null) = display.cell_text(grid, position);
                    if is_null {
                        cell = cell.text_color(grid_cell_text_color(true));
                    }
                    cell = cell.child(cell_text(scroll, edge_shift, row, column, text));
                }
                // `text_right` is a no-op on a flex cell (the text node only
                // spans its content), so numeric cells switch to block layout:
                // the text then fills the cell width, aligns right and keeps
                // ellipsis truncation. Line height re-centers it vertically
                // (row height minus the bottom border). Numeric-ness comes from
                // the cached header label category, so native names such as
                // `bigint`/`numeric` align like Arrow/BSON numbers.
                if !editing && display.right_align_numbers && view.column_is_numeric(source_column)
                {
                    cell = cell
                        .block()
                        .text_right()
                        .line_height(px(theme::ROW_HEIGHT - 1.0));
                }
                if editing {
                    let invalid = view
                        .grid_ui
                        .inline_edit
                        .as_ref()
                        .is_some_and(|edit| edit.error.is_some());
                    cell = cell.border_1().border_color(if invalid {
                        theme::danger()
                    } else {
                        theme::accent()
                    });
                } else {
                    if is_pending {
                        cell = cell.bg(theme::pending_cell());
                    } else if find_is_current {
                        cell = cell.bg(theme::find_match_current());
                    } else if find_match {
                        cell = cell.bg(theme::find_match());
                    } else if in_selection {
                        cell = cell.bg(theme::accent_surface());
                    } else if let Some(tint) = tint {
                        cell = cell.bg(tint.cell());
                    }
                    // A marked or compared cell shows its own outline instead of the selection's: the two would mix (the
                    // marked cell is the selected one right after Mark, the target right after a compare).
                    let is_marked = marked_column == Some(source_column);
                    let is_compared = !is_marked && compared.is_some_and(|range| range.contains(position));
                    if (find_is_current || (in_selection && picked.is_none())) && !is_marked && !is_compared {
                        cell = cell.border_1().border_color(theme::accent());
                    }
                    if let Some(pick) = picked.filter(|_| in_selection && !is_marked && !is_compared) {
                        let (left, right) = pick.edges(column);
                        if left || right || first_row || last_row {
                            cell = cell.relative().child(column_outline(left, right, first_row, last_row, row, column));
                        }
                    }
                    if is_compared {
                        cell = cell.relative().child(
                            div()
                                .debug_selector(move || format!("grid-compared-cell-{row}-{column}"))
                                .absolute()
                                .inset_0()
                                .border_2()
                                .border_dashed()
                                .border_color(theme::success()),
                        );
                    }
                    if is_marked {
                        cell = cell.relative().child(
                            div()
                                .debug_selector(move || format!("grid-marked-cell-{row}-{column}"))
                                .absolute()
                                .inset_0()
                                .border_2()
                                .border_dashed()
                                .border_color(theme::warning()),
                        );
                    }
                }
                let hoverable = !in_selection
                    && staged_insert.is_none()
                    && !editing
                    && !is_pending
                    && !pending_delete
                    && !find_match;
                cell = cell.when(hoverable, |this| {
                    this.hover(|style| style.bg(theme::hover()))
                });
                if column < frozen {
                    sticky_cells = sticky_cells.map(|block| block.child(cell));
                } else {
                    result = result.child(cell);
                }
            }
        }
        if let Some(cells) = sticky_cells {
            // Opaque under the row's own (translucent) tint, so the columns
            // scrolling under the block do not show through.
            let tint = if unknown {
                Some(gpui::Rgba { a: 0.28, ..theme::warning() })
            } else if applied {
                Some(gpui::Rgba { a: 0.12, ..theme::warning() })
            } else if pending_delete {
                Some(gpui::Rgba { a: 0.12, ..theme::danger() })
            } else if staged_insert.is_some() {
                Some(gpui::Rgba { a: 0.14, ..theme::success() })
            } else if current_row {
                Some(gpui::Rgba { a: 0.15, ..theme::accent() })
            } else if row % 2 == 1 {
                Some(theme::grid_alt_row())
            } else {
                None
            };
            result = result.child(super::sticky::StickyLeft::new(
                &view.grid_horizontal_scroll,
                div()
                    .absolute()
                    .left_0()
                    .top_0()
                    .h_full()
                    .w(px(sticky_width))
                    .bg(theme::background())
                    .child(cells.when_some(tint, |this, tint| this.bg(tint)))
                    // The gutter's own fill ends the block when nothing is pinned.
                    .when(frozen > 0, |this| this.child(sticky_divider())),
            ));
        }
        result
    }

    /// Puts the open inline editor into `cell` (a grid cell or a record view
    /// value of width `width`; `element_index` keys the floating editor).
    /// Returns `cell` unchanged when no editor is open.
    pub(in crate::app) fn inline_editor_cell(
        &self,
        mut cell: gpui::Stateful<Div>,
        tab_id: u64,
        element_index: usize,
        width: f32,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let Some(edit) = self.view(tab_id).grid_ui.inline_edit.as_ref() else {
            return cell;
        };
        let (floating_editing, read_only) = (edit.floating, edit.read_only);
        if floating_editing {
            let editor_for_key = edit
                .editor
                .as_textarea()
                .expect("floating cell uses a textarea")
                .clone();
            let floating_editor = div()
                .id(("inline-cell-editor", element_index))
                .debug_selector(|| "inline-cell-editor-floating".into())
                .absolute()
                .left_0()
                .top_0()
                .w(px(width.max(128.0)))
                .bg(theme::surface())
                .border_1()
                .border_color(if read_only {
                    theme::border()
                } else {
                    theme::accent()
                })
                .rounded(px(4.0))
                .shadow_lg()
                .occlude()
                .capture_key_down(cx.listener(
                    move |this, event: &gpui::KeyDownEvent, window, cx| {
                        if event.is_held {
                            return;
                        }
                        if event.keystroke.key == "escape" {
                            cx.stop_propagation();
                            this.cancel_inline_edit(tab_id, window, cx);
                        } else if event.keystroke.key == "enter" {
                            cx.stop_propagation();
                            if !read_only && event.keystroke.modifiers.shift {
                                editor_for_key.update(cx, |state, cx| {
                                    state.replace("\n", window, cx);
                                });
                            } else {
                                this.commit_inline_edit(
                                    tab_id,
                                    InlineEditExit::Submit,
                                    Some(window),
                                    cx,
                                );
                            }
                        }
                    },
                ))
                .child(
                    Textarea::new(
                        edit.editor
                            .as_textarea()
                            .expect("floating cell uses a textarea"),
                    )
                    .appearance(false)
                    .bordered(false)
                    .disabled(read_only)
                    .text_size(px(12.0)),
                );
            cell = cell.child(gpui::deferred(floating_editor).with_priority(2));
        } else {
            cell = cell.on_mouse_down_out(cx.listener(move |this, _, _, cx| {
                this.commit_inline_edit(tab_id, InlineEditExit::FocusLoss, None, cx);
            }));
            cell = cell.child(
                gpui_component::input::Input::new(
                    edit.editor.as_input().expect("inline cell uses an input"),
                )
                .xsmall()
                .size_full()
                .p_0()
                .text_size(px(12.0))
                .appearance(false)
                .disabled(read_only),
            );
        }
        cell
    }

    /// Display cell of `tab_id`'s grid under a window-space point (see
    /// `TabView::cell_at`).
    pub(in crate::app) fn grid_cell_at(
        &self,
        tab_id: u64,
        point: gpui::Point<gpui::Pixels>,
    ) -> Option<crate::grid::CellPosition> {
        let grid = self.grid(tab_id);
        self.view(tab_id)
            .cell_at(point, grid.row_count(), grid.column_count())
    }

    /// Wrapper around the virtualized rows. Cell interaction is hoisted here
    /// so each frame allocates it once instead of once per cell: one left and
    /// one right mouse-down handler hit-test the cell, and the menu-scoped
    /// actions and the context menu are registered on this single element
    /// (menu actions bubble from the popup to its trigger, then ancestors).
    /// Keyboard actions still resolve on the focused `grid-scroll` ancestor.
    fn render_grid_body(
        &self,
        tab_id: u64,
        rows: impl IntoElement,
        content_width: f32,
        actions: GridRowActions,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let GridRowActions {
            can_pin,
            pin_locked,
            can_stage_row,
            sql_connected,
            can_sql_sort,
            sql_connection,
        } = actions;
        let can_database_sort = can_stage_row || can_sql_sort;
        let menu_root = cx.entity().downgrade();
        let copy_default = self.grid_prefs.copy_default;
        let copy_root = menu_root.clone();
        let default_root = menu_root.clone();
        let generate_root = menu_root.clone();
        let export_root = menu_root.clone();
        let can_transfer = self.transfer_available(tab_id);
        let snapshot_root = menu_root.clone();
        let gate_root = menu_root;
        div()
            .id("grid-body")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .w(px(content_width))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    let Some(position) = this.grid_cell_at(tab_id, event.position) else {
                        return;
                    };
                    if this
                        .view(tab_id)
                        .grid_ui
                        .inline_edit
                        .as_ref()
                        .is_some_and(|edit| edit.position == position)
                    {
                        return;
                    }
                    this.view_mut(tab_id).grid_focus(cx).focus(window, cx);
                    if event.click_count >= 2 {
                        this.begin_inline_edit(tab_id, position.row, position.column, window, cx);
                        let view = this.view(tab_id);
                        if view
                            .grid_ui
                            .inline_edit
                            .as_ref()
                            .is_some_and(|edit| edit.position == position)
                            || view
                                .detail_ui
                                .edit
                                .as_ref()
                                .is_some_and(|edit| edit.position == position)
                        {
                            // Prevent the focusable grid parent from stealing editor focus.
                            window.prevent_default();
                        }
                    } else if event.modifiers.shift {
                        this.view(tab_id)
                            .grid_ui
                            .selection
                            .borrow_mut()
                            .extend_to(position);
                        this.refresh_cell_detail_target(tab_id, position);
                        this.begin_cell_drag(tab_id, event.position);
                    } else {
                        this.select_grid_cell(tab_id, position);
                        this.begin_cell_drag(tab_id, event.position);
                    }
                    this.follow_panel_compare(tab_id, cx);
                    this.notify_tab(tab_id, cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    // Runs before the deferred menu build. No target (gutter,
                    // empty area) leaves the menu empty, so it does not open.
                    let target = this.grid_cell_at(tab_id, event.position);
                    let grid_ui = &mut this.view_mut(tab_id).grid_ui;
                    match target {
                        Some(position) => {
                            grid_ui.context_cell = Some(position);
                            grid_ui.selection.borrow_mut().context_target(position);
                        }
                        None => grid_ui.context_cell = None,
                    }
                    this.follow_panel_compare(tab_id, cx);
                    this.notify_tab(tab_id, cx);
                }),
            )
            .on_action(cx.listener(move |this, _: &EditGridCell, window, cx| {
                if this.view(tab_id).grid_ui.inline_edit.is_some() {
                    return;
                }
                if let Some(position) = this.view(tab_id).grid_ui.context_cell {
                    this.select_grid_cell(tab_id, position);
                    this.open_cell_editor(tab_id, window, cx);
                }
            }))
            .on_action(cx.listener(move |this, _: &SortGridPageAscending, window, cx| {
                this.sort_context_page(tab_id, false, window, cx);
            }))
            .on_action(
                cx.listener(move |this, _: &SortGridDatabaseAscending, window, cx| {
                    this.sort_context_database(tab_id, false, window, cx);
                }),
            )
            .on_action(
                cx.listener(move |this, _: &SortGridDatabaseDescending, window, cx| {
                    this.sort_context_database(tab_id, true, window, cx);
                }),
            )
            .on_action(cx.listener(move |this, _: &SortGridPageDescending, window, cx| {
                this.sort_context_page(tab_id, true, window, cx);
            }))
            .on_action(cx.listener(move |this, _: &ClearGridSort, window, cx| {
                this.clear_context_sort(tab_id, window, cx);
            }))
            .on_action(cx.listener(move |this, _: &RefreshGridResults, window, cx| {
                let view = this.view(tab_id);
                if view.grid_ui.inline_edit.is_none() && view.detail_ui.edit.is_none() {
                    this.refresh_tab_results(tab_id, window, cx);
                }
            }))
            .on_action(cx.listener(move |this, _: &OpenGridCellDetails, _, cx| {
                this.open_context_cell_details(tab_id, cx);
            }))
            .on_action(cx.listener(move |this, _: &OpenGridColumnDetails, _, cx| {
                this.open_context_column_details(tab_id, cx);
            }))
            .on_action(cx.listener(move |this, _: &OpenGridRowDetails, _, cx| {
                this.open_context_row_details(tab_id, cx);
            }))
            .on_action(cx.listener(move |this, _: &PinGridColumn, _, cx| {
                if let Some(position) = this.view(tab_id).grid_ui.context_cell {
                    this.pin_column(tab_id, position.column, cx);
                }
            }))
            .on_action(cx.listener(move |this, _: &UnpinGridColumn, _, cx| {
                if let Some(position) = this.view(tab_id).grid_ui.context_cell {
                    this.unpin_column(tab_id, position.column, cx);
                }
            }))
            .on_action(cx.listener(move |this, _: &ClearGridSelection, _, cx| {
                this.view(tab_id).grid_ui.selection.borrow_mut().clear();
                this.notify_tab(tab_id, cx);
            }))
            .child(rows)
            .context_menu(move |menu, window, cx| {
                let menu = crate::ui::fit_menu_to_window(menu, window);
                // Only a right-click on a cell is a menu target.
                let Some(state) = gate_root.read_with(&*cx, |this, _| this.cell_menu(tab_id)).ok().flatten() else {
                    return menu;
                };
                let shown = cx.entity();
                let _ = gate_root.update(cx, |this, cx| this.hold_refresh_for_menu(&shown, cx));
                let act = |act: fn(&mut AppRoot, u64, &mut Window, &mut Context<AppRoot>)| {
                    on_target(gate_root.clone(), tab_id, state.target.clone(), act)
                };
                let set_null = |menu: PopupMenu| match &state.edit {
                    Some(edit) => menu.item(
                        named_item("grid-menu-set-null", named_on(t!("grid.set_null"), edit.target.as_deref()), "icons/circle-x.svg")
                            .disabled(!edit.set_null)
                            .on_click(act(AppRoot::set_context_selection_null)),
                    ),
                    None => menu,
                };
                // A row staged for insert is not stored: the menu acts on what it holds.
                if state.staged_row {
                    return set_null(menu).separator().item(
                        PopupMenuItem::new(t!("grid.discard_new_row"))
                            .icon(cell_menu_icon("icons/eraser.svg"))
                            .on_click(act(AppRoot::menu_delete)),
                    );
                }
                let edit = |menu: PopupMenu, window: &mut Window, cx: &mut Context<PopupMenu>| {
                    let Some(edit) = &state.edit else {
                        return menu;
                    };
                    let target = edit.target.as_deref();
                    let bulk_edit = if target.is_some() { t!("grid.bulk_edit") } else { t!("grid.bulk_edit_selection") };
                    let menu = set_null(menu).item(
                        named_item("grid-menu-bulk-edit", named_on(bulk_edit, target), "icons/pencil.svg")
                            .disabled(!edit.values)
                            .on_click(act(AppRoot::open_context_bulk_edit)),
                    );
                    let generate = named_on(t!("grid.generate_value"), target);
                    if edit.values {
                        menu.submenu_with_icon(
                            Some(cell_menu_icon("icons/wand-sparkles.svg")),
                            generate,
                            window,
                            cx,
                            generate_value_submenu(generate_root.clone(), tab_id, Some(state.target.clone()), edit.set_null),
                        )
                    } else {
                        menu.item(PopupMenuItem::new(generate).icon(cell_menu_icon("icons/wand-sparkles.svg")).disabled(true))
                    }
                };
                let details = |menu: PopupMenu| {
                    menu.item(action_item("grid-menu-cell-details", t!("grid.open_cell_details"), "icons/eye.svg", Box::new(OpenGridCellDetails), false))
                        .item(action_item("grid-menu-column-details", t!("grid.open_column_details"), "icons/columns-3.svg", Box::new(OpenGridColumnDetails), false))
                        .when(!state.several, |menu| {
                            menu.item(action_item("grid-menu-row-details", t!("grid.open_row_details"), "icons/rows-3.svg", Box::new(OpenGridRowDetails), false))
                        })
                };
                let pin = |menu: PopupMenu, cx: &mut Context<PopupMenu>| {
                    menu.when(can_pin, |menu| {
                        let pinned = gate_root
                            .read_with(&*cx, |this, _| {
                                let ui = &this.view(tab_id).grid_ui;
                                ui.context_cell.is_some_and(|cell| cell.column < ui.pinned)
                            })
                            .unwrap_or(false);
                        if pinned {
                            menu.menu_with_icon_and_disabled(
                                t!("grid.unpin_column_2"),
                                cell_menu_icon("icons/pin.svg"),
                                Box::new(UnpinGridColumn),
                                pin_locked,
                            )
                        } else {
                            menu.menu_with_icon_and_disabled(
                                t!("grid.pin_column_2"),
                                cell_menu_icon("icons/pin.svg"),
                                Box::new(PinGridColumn),
                                pin_locked,
                            )
                        }
                    })
                };
                let copy = |menu: PopupMenu, window: &mut Window, cx: &mut Context<PopupMenu>| {
                    menu
                .submenu_with_icon(
                    Some(cell_menu_icon("icons/copy.svg")),
                    t!("grid.copy"),
                    window,
                    cx,
                    {
                        let copy_root = copy_root.clone();
                        let default_root = default_root.clone();
                        let dsv_root = copy_root.clone();
                        let sql_available = sql_connected;
                        move |submenu, window, cx| {
                            use crate::app::results::copy::{CopyFormat, CopyScope};
                            let submenu = [
                                (t!("grid.copy_cell"), Lucide::Copy, CopyScope::Cell),
                                (t!("grid.copy_selected_rows"), Lucide::Rows3, CopyScope::Rows),
                                (t!("grid.copy_all_current_page"), Lucide::Table, CopyScope::Page),
                                (t!("grid.copy_column_names"), Lucide::Columns3, CopyScope::ColumnNames),
                            ].into_iter().fold(submenu.scrollable(true), |submenu, (label, icon, scope)| {
                                let root = copy_root.clone();
                                submenu.item(PopupMenuItem::new(label).icon(menu_icon(icon)).on_click(move |_, _, app| {
                                    let _ = root.update(app, |this, cx| this.copy_scope_to_clipboard(tab_id, scope, CopyFormat::Smart, cx));
                                }))
                            });
                            // The formats apply to the selection; the list is long, so
                            // text and SQL formats each get a scrolling submenu.
                            let hidden = copy_root.read_with(&*cx, |this, _| this.hidden_copy_formats(tab_id)).unwrap_or_default();
                            let format_menu = {
                                let copy_root = copy_root.clone();
                                move |submenu: gpui_component::menu::PopupMenu, sql: bool| {
                                    CopyFormat::ALL.iter().filter(|(format, _)| format.is_sql() == sql && !hidden.contains(format)).fold(
                                        submenu.scrollable(true),
                                        |submenu, (format, label)| {
                                            let root = copy_root.clone();
                                            let format = *format;
                                            submenu.item(PopupMenuItem::new(*label).on_click(move |_, _, app| {
                                                let _ = root.update(app, |this, cx| this.copy_scope_to_clipboard(tab_id, CopyScope::Selected, format, cx));
                                            }))
                                        },
                                    )
                                }
                            };
                            let submenu = submenu.separator().submenu_with_icon(
                                Some(cell_menu_icon("icons/copy.svg")),
                                t!("grid.copy_as"),
                                window,
                                cx,
                                {
                                    let format_menu = format_menu.clone();
                                    move |submenu, _, _| format_menu(submenu, false)
                                },
                            );
                            // SQL formats need a connected, unambiguous table result:
                            // a disabled row on any other SQL result, none on a
                            // connection that never speaks SQL (MongoDB, Redis).
                            let submenu = if !sql_connection {
                                submenu
                            } else if sql_available {
                                submenu.submenu_with_icon(
                                    Some(cell_menu_icon("icons/database.svg")),
                                    t!("grid.copy_as_sql"),
                                    window,
                                    cx,
                                    move |submenu, _, _| format_menu(submenu, true),
                                )
                            } else {
                                submenu.item(
                                    PopupMenuItem::new(t!("grid.copy_as_sql"))
                                        .icon(cell_menu_icon("icons/database.svg"))
                                        .disabled(true),
                                )
                            };
                            let dsv_root = dsv_root.clone();
                            let default_root = default_root.clone();
                            // The "View as" conversions of the value, as text: disabled when none applies.
                            let converted = copy_root
                                .read_with(&*cx, |this, _| this.converted_copy_options(tab_id))
                                .unwrap_or_default();
                            let converted_root = copy_root.clone();
                            let submenu = submenu
                                .separator()
                                .item(
                                    PopupMenuItem::new(t!("grid.configure_dsv"))
                                        .icon(cell_menu_icon("icons/sliders-horizontal.svg"))
                                        .on_click(move |_, window, app| {
                                            let _ = dsv_root.update(app, |this, cx| this.open_copy_dsv_dialog(tab_id, window, cx));
                                        }),
                                )
                                .submenu_with_icon(
                                    Some(cell_menu_icon("icons/settings-2.svg")),
                                    t!("grid.configure_default"),
                                    window,
                                    cx,
                                    move |submenu, _, _| {
                                        std::iter::once(&(CopyFormat::Smart, "Smart"))
                                            .chain(CopyFormat::ALL.iter())
                                            .fold(submenu.scrollable(true), |submenu, (format, label)| {
                                                let root = default_root.clone();
                                                let format = *format;
                                                submenu.item(PopupMenuItem::new(*label).checked(copy_default == format).on_click(move |_, _, app| {
                                                    let _ = root.update(app, |this, cx| this.set_copy_default(format, cx));
                                                }))
                                            })
                                    },
                                );
                            // After the rest, so what the menu already had keeps its place.
                            if converted.is_empty() {
                                submenu.separator().item(
                                    PopupMenuItem::new(t!("grid.copy_as_converted"))
                                        .icon(cell_menu_icon("icons/arrow-left-right.svg"))
                                        .disabled(true),
                                )
                            } else {
                                submenu.separator().submenu_with_icon(
                                    Some(cell_menu_icon("icons/arrow-left-right.svg")),
                                    t!("grid.copy_as_converted"),
                                    window,
                                    cx,
                                    move |submenu, _, _| {
                                        converted.iter().fold(submenu.scrollable(true), |submenu, kind| {
                                            let (root, kind) = (converted_root.clone(), *kind);
                                            submenu.item(PopupMenuItem::new(kind.label()).on_click(move |_, _, app| {
                                                let _ = root.update(app, |this, cx| this.copy_converted_to_clipboard(tab_id, kind, cx));
                                            }))
                                        })
                                    },
                                )
                            }
                        }
                    },
                )
                };
                let clear = |menu: PopupMenu| {
                    menu.menu_with_icon(
                        t!("grid.clear_selection"),
                        cell_menu_icon("icons/square-dashed.svg"),
                        Box::new(ClearGridSelection),
                    )
                };
                // The foreign keys of the cell and the compares of the selection.
                let links = |menu: PopupMenu, window: &mut Window, cx: &mut Context<PopupMenu>| {
                    let fk = gate_root.read_with(&*cx, |this, _| this.view(tab_id).grid_ui.context_cell.and_then(|cell| this.fk_menu(tab_id, cell))).ok().flatten();
                    let menu = super::fk_nav::append_menu(menu, fk, gate_root.clone(), window, cx);
                    match gate_root.read_with(&*cx, |this, _| this.compare_menu(tab_id)) {
                        Ok(items) => crate::app::ddl_compare::values::append_menu(menu, items, gate_root.clone(), tab_id),
                        Err(_) => menu,
                    }
                };
                let screenshot = |menu: PopupMenu| {
                    let root = snapshot_root.clone();
                    menu.item(
                        PopupMenuItem::element(|_, _| div().debug_selector(|| "grid-menu-screenshot".into()).child(t!("grid.screenshot_selected_cells")))
                            .icon(cell_menu_icon("icons/camera.svg"))
                            .on_click(move |_, window, app| {
                                let _ = root.update(app, |this, cx| {
                                    this.open_selected_snapshot_preview(tab_id, window, cx)
                                });
                            }),
                    )
                };
                let clone = |menu: PopupMenu| {
                    let Some(clone) = &state.clone else {
                        return menu;
                    };
                    let label = match clone.rows {
                        1 => t!("grid.clone_as_new_row"),
                        count => t!("grid.clone_rows", count = count),
                    };
                    let menu = menu.item(
                        named_item("grid-menu-clone", label, "icons/circle-plus.svg")
                            .disabled(clone.blocked.is_some())
                            .on_click(act(AppRoot::menu_clone)),
                    );
                    let Some((reason, update_driver)) = clone.blocked.clone() else {
                        return menu;
                    };
                    let driver_root = gate_root.clone();
                    menu.item(blocked_reason_item(reason))
                    .when(update_driver, |menu| {
                        menu.item(
                            PopupMenuItem::new(t!("grid.clone_update_driver"))
                                .icon(cell_menu_icon("icons/cloud-download.svg"))
                                .on_click(move |_, window, app| {
                                    let _ = driver_root.update(app, |this, cx| {
                                        this.open_driver_manager_for_tab_driver(tab_id, window, cx)
                                    });
                                }),
                        )
                    })
                };
                let delete = |menu: PopupMenu| {
                    let Some((rows, ready)) = state.delete else {
                        return menu;
                    };
                    // Danger treatment keeps the standard item
                    // chrome (hover, keyboard, dismissal); only the
                    // label carries the danger color. Confirmation
                    // stays the destructive gate.
                    menu.item(
                        PopupMenuItem::element(move |_, _| {
                            div()
                                .debug_selector(|| "grid-menu-delete-row".into())
                                .text_color(theme::danger())
                                .child(super::mutations::delete_rows_label(rows))
                        })
                        .icon(cell_menu_icon("icons/trash.svg").text_color(theme::danger()))
                        .disabled(!ready)
                        .on_click(act(AppRoot::menu_delete)),
                    )
                };
                let export = |menu: PopupMenu, window: &mut Window, cx: &mut Context<PopupMenu>| {
                    menu
                .submenu_with_icon(
                    Some(cell_menu_icon("icons/download.svg")),
                    t!("grid.export"),
                    window,
                    cx,
                    {
                        let export_root = export_root.clone();
                        let sql_available = sql_connected;
                        move |submenu, window, _| {
                            let submenu = crate::ui::fit_menu_to_window(submenu, window).label(t!("grid.selected_cells"));
                            let submenu = crate::app::results::export::ContextExportFormat::ALL.iter().fold(
                                submenu,
                                |submenu, (format, label)| {
                                    let root = export_root.clone();
                                    let format = *format;
                                    submenu.item(
                                        PopupMenuItem::new(format.menu_name(label))
                                            .icon(format.icon())
                                            .disabled(format == crate::app::results::export::ContextExportFormat::Sql && !sql_available)
                                            .on_click(move |_, window, app| {
                                                let _ = root.update(app, |this, cx| this.export_context_selection(tab_id, format, false, window, cx));
                                            }),
                                    )
                                },
                            );
                            let submenu = submenu.separator().label(t!("grid.current_page"));
                            let submenu = crate::app::results::export::ContextExportFormat::ALL.iter().fold(
                                submenu,
                                |submenu, (format, label)| {
                                    let root = export_root.clone();
                                    let format = *format;
                                    submenu.item(
                                        PopupMenuItem::new(t!("grid.export_page", label = format.menu_name(label)))
                                            .icon(format.icon())
                                            .disabled(format == crate::app::results::export::ContextExportFormat::Sql && !sql_available)
                                            .on_click(move |_, window, app| {
                                                let _ = root.update(app, |this, cx| this.export_context_selection(tab_id, format, true, window, cx));
                                            }),
                                    )
                                },
                            );
                            let transfer_root = export_root.clone();
                            submenu
                                .when(!sql_available, |submenu| {
                                    submenu
                                        .separator()
                                        .label(t!("grid.sql_export_needs"))
                                        .label(t!("grid.a_connected_table"))
                                })
                                .when(can_transfer, |submenu| {
                                    submenu.separator().item(
                                        PopupMenuItem::new(t!("grid.whole_result_to_files_or_tables"))
                                            .icon(cell_menu_icon("icons/arrow-left-right.svg"))
                                            .on_click(move |_, window, app| {
                                                let _ = transfer_root.update(app, |this, cx| this.open_transfer_from_tab(tab_id, window, cx));
                                            }),
                                    )
                                })
                                // The selected cells (the page when none are) as a picture.
                                .separator()
                                .item(
                                    PopupMenuItem::new(t!("grid.copy_as_image"))
                                        .icon(cell_menu_icon("icons/camera.svg"))
                                        .on_click({
                                            let root = export_root.clone();
                                            move |_, _, app| {
                                                let _ = root.update(app, |this, cx| this.copy_snapshot_image(tab_id, cx));
                                            }
                                        }),
                                )
                                .item(
                                    PopupMenuItem::new(t!("grid.save_as_image"))
                                        .icon(cell_menu_icon("icons/download.svg"))
                                        .on_click({
                                            let root = export_root.clone();
                                            move |_, _, app| {
                                                let _ = root.update(app, |this, cx| this.save_snapshot_image(tab_id, cx));
                                            }
                                        }),
                                )
                        }
                    },
                )
                };
                let refresh = |menu: PopupMenu| {
                    menu.menu_with_icon(
                        t!("grid.refresh"),
                        cell_menu_icon("icons/refresh-cw.svg"),
                        Box::new(RefreshGridResults),
                    )
                };

                if state.several {
                    let menu = copy(menu, window, cx);
                    let menu = export(menu, window, cx);
                    let menu = screenshot(menu).separator();
                    let menu = edit(menu, window, cx).separator();
                    let menu = delete(clone(menu)).separator();
                    let menu = details(menu).separator();
                    let menu = menu
                        .submenu_with_icon(Some(cell_menu_icon("icons/arrow-up.svg")), t!("grid.sort"), window, cx, move |submenu, _, _| {
                            sort_items(submenu, can_database_sort)
                        })
                        .separator();
                    let menu = pin(menu, cx);
                    let menu = links(menu, window, cx);
                    refresh(clear(menu).separator())
                } else {
                    let menu = sort_items(menu, can_database_sort).separator();
                    let menu = details(menu).separator();
                    let menu = pin(menu, cx);
                    let menu = copy(menu, window, cx);
                    let menu = edit(menu, window, cx);
                    let menu = links(clear(menu), window, cx).separator();
                    let menu = screenshot(menu).separator();
                    let menu = clone(menu);
                    // A SQL delete is set apart from the clone.
                    let menu = if state.delete.is_some() && !can_stage_row { menu.separator() } else { menu };
                    let menu = export(delete(menu).separator(), window, cx).separator();
                    database_sort_note(refresh(menu), can_database_sort)
                }
            })
    }

    fn render_result_empty_state(&self, tab_id: u64, cx: &mut Context<Self>) -> AnyElement {
        use crate::query::QueryStatus;
        let status = self
            .workspace
            .runtime(tab_id)
            .map(|runtime| runtime.query.status());
        // A failed shell run says why in the strip above; the empty area does not say it again.
        let shell_failed = self
            .shell_view(tab_id)
            .is_some_and(|view| view.error.is_some());
        // A table-data, Mongo find or Redis key tab loads data; it does not run a query of the user's.
        let (is_query_tab, browse) = self.workspace.tab(tab_id).map_or((false, false), |tab| {
            (
                tab.kind == TabKind::Query,
                tab.query_mode.is_table_data() || tab.query_mode.is_mongo_find() || tab.query_mode.is_redis_key(),
            )
        });
        let message = match status {
            _ if shell_failed => t!("grid.no_result_script_failed").into_owned(),
            Some(QueryStatus::Ready { .. }) => t!("grid.no_rows_returned").into_owned(),
            // The running layer over the area says it (after a moment, with the time and Cancel).
            Some(QueryStatus::Running { .. }) => String::new(),
            // Drawn by `render_query_error`.
            Some(QueryStatus::Failed(_)) => String::new(),
            Some(QueryStatus::Cancelled) => t!("grid.query_cancelled").into_owned(),
            _ if browse => t!("grid.load_the_data_to_see_rows").into_owned(),
            _ => t!("grid.run_a_query_to_see_results").into_owned(),
        };
        // Nothing run yet (a tab restored without running, whose run was withdrawn, or whose result
        // is gone): the tab's Run, for the tab this area belongs to (it may show in a Results tab
        // or window). A browse tab says Load; it is the same run.
        let run_button = (!shell_failed && is_query_tab && matches!(status, None | Some(QueryStatus::Idle))).then(|| {
            let (label, tooltip) = if browse {
                (t!("grid.load_the_data"), t!("grid.load_the_data"))
            } else {
                (t!("editor.run"), t!("editor.run_the_statement"))
            };
            Button::new(("empty-run-query", tab_id))
                .debug_selector(|| "empty-run-query".into())
                .icon(Icon::empty().path("icons/play.svg").size(px(12.0)))
                .label(label)
                .compact()
                .primary()
                .tooltip(shortcuts::with_label(&tooltip, &self.settings.shortcuts, "editor.run"))
                .on_click(cx.listener(move |this, _, window, cx| this.run_tab_as_its_run_button(tab_id, window, cx)))
        });
        let failure = match status {
            Some(QueryStatus::Failed(error)) if !shell_failed => Some(error.to_string()),
            _ => None,
        };
        let content = match failure {
            Some(error) => self.render_query_error(tab_id, &error, browse, cx),
            None => div()
                .w_full()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(8.0))
                .child(div().w_full().text_center().whitespace_normal().child(message))
                .children(run_button)
                .into_any_element(),
        };
        div()
            .id(("result-empty-state", tab_id))
            .debug_selector(|| "result-empty-state".into())
            .flex_1()
            .min_h_0()
            .min_w_0()
            .size_full()
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .px(px(16.0))
            .py(px(8.0))
            .text_size(px(12.0))
            .text_color(theme::text_muted())
            // The margins centre it while there is room; in a pane that is too low they are none, and it scrolls
            // from its first line instead of running over what stands above.
            .child(div().flex_none().w_full().my_auto().flex().justify_center().child(content))
            .into_any_element()
    }

    /// The sort the shown result has: a table-data tab's first ORDER BY term,
    /// a Mongo find's first sort key, a custom SQL result's database sort, and
    /// the page sort of the loaded rows.
    pub(in crate::app) fn header_sort(&self, tab_id: u64) -> HeaderSort {
        let tab = self.workspace.tab(tab_id);
        let runtime = self.workspace.runtime(tab_id);
        let database = match (tab, runtime) {
            (Some(tab), _) if tab.query_mode.is_table_data() => {
                crate::sql_table::primary_sort(&tab.applied_order_by)
            }
            (Some(tab), Some(runtime)) if tab.query_mode.is_mongo_find() => {
                first_sort_key(&runtime.mongo.sort)
            }
            (Some(tab), Some(runtime)) if tab.query_mode.is_sql_table() => runtime
                .context_sql_sort
                .as_ref()
                .map(|sort| (sort.column.clone(), sort.descending)),
            _ => None,
        };
        HeaderSort {
            database,
            page: self.grid(tab_id).page_sort(),
        }
    }

    /// The table grid (header, virtualized rows, scrollbars).
    fn render_grid_pane(&mut self, tab_id: u64, window: &Window, cx: &mut Context<Self>) -> Div {
        #[cfg(test)]
        super::surface::GRID_RENDERS.with(|renders| *renders.borrow_mut().entry(tab_id).or_default() += 1);
        // Header type labels resolve once per result/catalog change.
        self.sync_column_type_labels(tab_id);
        self.sync_null_shares(tab_id);
        // Re-run an open find when the page or visible columns changed.
        self.sync_find_with_grid(tab_id, cx);
        let grid_focus = self.view_mut(tab_id).grid_focus(cx);
        // Picked columns cover the rows loaded now (a page that gained rows since the click).
        self.view(tab_id).grid_ui.selection.borrow_mut().fit_rows(self.grid(tab_id).row_count());
        // Pinned columns stick to the left edge unless they would take most of
        // the grid (then they scroll with the rest, still left of it).
        let frozen = {
            let ui = &self.view(tab_id).grid_ui;
            let measured = f32::from(self.view(tab_id).grid_horizontal_scroll.bounds().size.width);
            let pane = if measured > 0.0 {
                measured
            } else {
                f32::from(window.viewport_size().width)
            };
            let sticky = ui.layout.gutter_width + ui.layout.leading_width(ui.pinned);
            if ui.pinned > 0 && sticky <= STICKY_MAX_SHARE * pane {
                ui.pinned
            } else {
                0
            }
        };
        self.view_mut(tab_id).grid_ui.frozen = frozen;
        let view = self.view(tab_id);
        let grid = self.grid(tab_id);
        let find = &view.grid_ui.find;
        let find_bar = self.render_grid_find_bar(tab_id, cx);
        let layout = &view.grid_ui.layout;
        let content_width = layout.content_width();
        let sql_connected = self.sql_table_connected(tab_id);
        // DynamoDB orders by the sort key of a query only: its header alone offers a database sort.
        let partiql = self.workspace.tab(tab_id).is_some_and(|tab| tab.query_mode.is_sql_table() && self.sql_table_dialect(tab).partiql);
        let sort_key = partiql.then(|| self.partiql_sort_column(tab_id)).flatten();
        let can_sql_sort = self.sql_table_sortable(tab_id) && (!partiql || sort_key.is_some());
        let can_stage_row = self
            .workspace
            .tab(tab_id)
            .is_some_and(|tab| tab.query_mode.is_mongo_find());
        // Horizontal culling, computed once per frame. The offset is the live
        // scroll state; the viewport is the window width (never stale and
        // never narrower than the grid, so it only over-renders by the side
        // panels). A zero-sized window falls back to a 2560px viewport.
        let window_width = f32::from(window.viewport_size().width);
        let viewport_width = if window_width > 0.0 {
            window_width
        } else {
            2560.0
        };
        // The real scroll offset (`scroll_left` is clamped to the window-wide culling viewport). The
        // wheel adds its delta to the offset without a limit and the container clamps it only when it
        // is laid out, after this frame was built: a flick against the end of the grid leaves the
        // offset hundreds of px past it here. The largest offset of the last layout limits it, so the
        // column under the sticky block is the one the container draws at that limit.
        let max_scroll = f32::from(view.grid_horizontal_scroll.max_offset().x);
        let rendered_offset = view.grid_horizontal_scroll.offset().x.clamp(px(-max_scroll), px(0.0));
        let live_scroll = -f32::from(rendered_offset);
        let scroll_left = live_scroll
            .clamp(0.0, (content_width - viewport_width).max(0.0));
        let editing_column = view
            .grid_ui
            .inline_edit
            .as_ref()
            .map(|edit| edit.position.column);
        let mut columns = layout.column_window(scroll_left, viewport_width, editing_column, frozen);
        // The columns that can slide under the sticky block (see `sticky::UnderSticky`).
        columns.edge = layout.edge_columns(live_scroll, frozen, columns.iter().map(|segment| segment.columns.start));
        // Every header's sort button shows the active sort (the table's ORDER BY, a Mongo sort, or the page's).
        let header_sort = self.header_sort(tab_id);
        let fk_columns = self.fk_columns(tab_id);
        let column_comments = self.column_comments(tab_id);
        let zone_marks = view.grid_ui.zone_marks.clone();
        // The picked columns' spans, a few numbers (the header tints and outlines them).
        let picked_columns = view.grid_ui.selection.borrow().columns.clone();
        let column_tints = &view.grid_ui.column_tints;
        let can_database_sort = can_stage_row || can_sql_sort;
        let pinned_segment = crate::grid::ColumnSegment {
            columns: 0..frozen,
            spacer: 0.0,
        };
        let pinned_count = view.grid_ui.pinned;
        let menu_root = cx.entity().downgrade();
        let gutter_header = div()
            .w(px(layout.gutter_width))
            .h_full()
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .text_color(theme::text_faint())
            .debug_selector(|| "grid-header-gutter".into())
            .child("#");
        let sticky_width = layout.gutter_width + layout.leading_width(frozen);
        let mut header_row = div()
            .id(("grid-header", tab_id))
            .h(px(theme::RESULT_GRID_HEADER_HEIGHT))
            .flex()
            .flex_shrink_0()
            .bg(theme::grid_header())
            .border_b_1()
            .border_color(theme::border())
            .text_size(px(11.0))
            .text_color(theme::text_muted());
        // Same split as the rows: gutter and pinned columns in the sticky block.
        header_row = header_row
            .relative()
            .child(div().w(px(sticky_width)).h_full().flex_shrink_0());
        let sticky_header = Some(div().flex().size_full().child(gutter_header));
        let (header, sticky_header) = std::iter::once(&pinned_segment)
            .filter(|segment| !segment.columns.is_empty())
            .chain(columns.iter())
            .fold(
            (header_row, sticky_header),
            |(header, sticky), segment| {
                let header = if segment.spacer > 0.0 {
                    header.child(div().w(px(segment.spacer)).h_full().flex_shrink_0())
                } else {
                    header
                };
                segment.columns.clone().fold((header, sticky), |(header, sticky), column| {
                    let Some(source_column) =
                        view.source_column_for_display(column, grid.column_count())
                    else {
                        return (header, sticky);
                    };
                    let width = layout
                        .widths
                        .get(column)
                        .copied()
                        .unwrap_or(crate::grid::ColumnLayout::DEFAULT_WIDTH);
                    let edge_shift = columns
                        .edge
                        .as_ref()
                        .and_then(|edge| edge.shift(&layout.widths, column));
                    let column_type = view.header_column_type(source_column);
                    let type_color = grid_column_type_color(&column_type);
                    let null_share = view.grid_ui.null_shares.as_ref().and_then(|shares| shares.get(source_column));
                    let resize_handle = div()
                        .id(("grid-column-resize", column))
                        .absolute()
                        .top_0()
                        .right_0()
                        .bottom_0()
                        .w(px(8.0))
                        .occlude()
                        .cursor_col_resize()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, event: &gpui::MouseDownEvent, _, _| {
                                this.view_mut(tab_id)
                                    .begin_column_resize(column, event.position.x);
                            }),
                        )
                        .on_mouse_up(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, _| this.end_column_resize(tab_id)),
                        )
                        .on_mouse_up_out(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, _| this.end_column_resize(tab_id)),
                        )
                        .on_drag(column, |_, _, _, cx| cx.new(|_| ColumnResizeGhost))
                        .on_drag_move(cx.listener(
                            move |this, event: &gpui::DragMoveEvent<usize>, _, cx| {
                                this.view_mut(tab_id)
                                    .update_column_resize(event.event.position.x);
                                this.notify_tab(tab_id, cx);
                            },
                        ));
                    let column_name = grid
                        .column_name(source_column)
                        .unwrap_or("")
                        .to_string();
                    let column_sort = ColumnSort {
                        database: header_sort
                            .database
                            .as_ref()
                            .filter(|(name, _)| *name == column_name)
                            .map(|(_, descending)| *descending),
                        page: header_sort
                            .page
                            .filter(|(sorted, _)| *sorted == source_column)
                            .map(|(_, descending)| descending),
                        can_database_sort: can_database_sort && (!partiql || sort_key == Some(source_column)),
                    };
                    // Picked by a header click: the header is tinted like the cells and the block's outline
                    // starts on it.
                    let picked = picked_columns.as_ref().is_some_and(|pick| pick.contains(column));
                    let header_cell = div()
                        .id(("grid-header-cell", column))
                        .relative()
                        .when(picked, |this| this.bg(theme::accent_surface()))
                        .when(find.matches.is_header_match(column), |this| {
                            this.bg(if find.current_target() == Some(FindTarget::Column(column)) {
                                theme::find_match_current()
                            } else {
                                theme::find_match()
                            })
                        })
                        // A click picks the column (Shift extends, Cmd / Ctrl adds or removes). Sorting is the sort
                        // button's: it, the resize handle and the menu chevron take their own clicks.
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                            let mode = super::column_select::pick_mode(&event.modifiers(), cx);
                            this.click_header_column(tab_id, column, mode, window, cx);
                        }))
                        .w(px(width))
                        .flex_shrink_0()
                        .px(px(8.0))
                        // A column partly under the sticky block keeps its name (clipped) at the
                        // visible edge, so the sort button is never left there without it: the
                        // content is shifted at prepaint, the room it needs is kept at the right.
                        .when_some(edge_shift.map(|shift| shift.reserve()).filter(|r| *r > 0.0), |this, reserve| {
                            this.pr(px(8.0 + reserve))
                        })
                        .flex()
                        .flex_col()
                        .justify_center()
                        .gap(px(2.0))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .border_r_1()
                        .border_color(theme::border())
                        .child(under_sticky(
                            &view.grid_horizontal_scroll,
                            edge_shift,
                            div()
                                .flex()
                                .items_center()
                                .gap(px(4.0))
                                .debug_selector(move || format!("grid-header-text-{column}"))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .text_color(theme::text())
                                        .child(column_name.clone()),
                                )
                                .when(column < pinned_count, |this| {
                                    this.child(
                                        Icon::empty()
                                            .path("icons/pin.svg")
                                            .size(px(10.0))
                                            .text_color(theme::accent())
                                            .flex_shrink_0(),
                                    )
                                })
                                .when(fk_columns.is_some_and(|fk| fk.contains(&column_name)), |this| this.child(super::fk_nav::header_icon()))
                                .child(header_sort_button(
                                    tab_id,
                                    column,
                                    column_sort,
                                    partiql,
                                    menu_root.clone(),
                                    column_comments
                                        .get(column_name.as_str())
                                        .map(|comment| (column_name.clone().into(), (*comment).to_owned().into())),
                                )),
                        ))
                        .child({
                            // Long native names (`timestamp(3) with time zone`)
                            // truncate and reveal the full name in a tooltip.
                            let zone_mark = zone_marks
                                .as_ref()
                                .and_then(|marks| marks.get(source_column))
                                .and_then(Option::as_ref);
                            let tooltip_text: Option<gpui::SharedString> = match zone_mark {
                                Some(mark) => Some(format!("{column_type}\n{}", mark.tooltip()).into()),
                                None => (column_type.len() > 10).then(|| column_type.clone()),
                            };
                            let type_label = div()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_color(type_color)
                                .debug_selector(move || format!("grid-header-type-{column}"))
                                .map(|this| match zone_mark {
                                    None => this.child(column_type),
                                    // The zone the values are moved to, so a converted display is
                                    // not taken for what the database returned.
                                    Some(mark) => this
                                        .flex()
                                        .gap(px(4.0))
                                        .child(div().min_w_0().overflow_hidden().text_ellipsis().child(column_type))
                                        .child(
                                            div()
                                                .min_w_0()
                                                .overflow_hidden()
                                                .text_ellipsis()
                                                .debug_selector(move || format!("grid-header-zone-{column}"))
                                                .text_color(theme::accent())
                                                .child(format!("→ {}", mark.zone)),
                                        ),
                                });
                            // The NULL share shows whole or not at all (a clipped "12%" reads as 1%): where the
                            // type leaves no room for it, it wraps below the one line that is drawn.
                            let type_line = match null_share {
                                None => type_label,
                                Some(share) => div().flex().flex_wrap().h(px(HEADER_TYPE_LINE)).line_height(px(HEADER_TYPE_LINE)).min_w_0().overflow_hidden().whitespace_nowrap().child(type_label.max_w_full()).child(
                                    div()
                                        .flex_none()
                                        .text_color(theme::text_faint())
                                        .debug_selector(move || format!("grid-header-null-{column}"))
                                        .child(share.label.clone()),
                                ),
                            };
                            let share_tooltip = null_share.map(|share| share.tooltip.clone());
                            under_sticky(&view.grid_horizontal_scroll, edge_shift, type_line
                                .id(("grid-header-type", column))
                                .text_size(px(10.0))
                                .when(tooltip_text.is_some() || share_tooltip.is_some(), |this| {
                                    this.tooltip(move |window, cx| {
                                        let text: gpui::SharedString = match (&tooltip_text, &share_tooltip) {
                                            (Some(type_text), Some(share)) => format!("{type_text}\n{share}").into(),
                                            (text, share) => text.as_ref().or(share.as_ref()).cloned().unwrap_or_default(),
                                        };
                                        gpui_component::tooltip::Tooltip::new(text).build(window, cx)
                                    })
                                }))
                        })
                        .child(resize_handle)
                        .when_some(column_tints.get(column_name.as_str()), |this, tint| {
                            this.child(
                                div()
                                    .debug_selector(move || format!("grid-header-tint-{column}"))
                                    .absolute()
                                    .left_0()
                                    .right_0()
                                    .bottom_0()
                                    .h(px(2.0))
                                    .bg(tint.strip()),
                            )
                        })
                        .when_some(picked_columns.as_ref().filter(|_| picked), |this, pick| {
                            let (left, right) = pick.edges(column);
                            this.child(
                                div()
                                    .debug_selector(move || format!("grid-header-outline-{column}"))
                                    .absolute()
                                    .inset_0()
                                    .border_t_1()
                                    .when(left, |this| this.border_l_1())
                                    .when(right, |this| this.border_r_1())
                                    .border_color(theme::accent()),
                            )
                        })
                        .debug_selector(move || format!("grid-header-cell-{column}"));
                    if column < frozen {
                        (header, sticky.map(|block| block.child(header_cell)))
                    } else {
                        (header.child(header_cell), sticky)
                    }
                })
            },
        );
        // One right-click handler and one menu for the whole header row (the
        // target column is hit-tested, like the body's cells).
        let header = header
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    let source_columns = this.grid(tab_id).column_count();
                    let column = this.view(tab_id).header_column_at(event.position, source_columns);
                    this.view_mut(tab_id).grid_ui.context_header = column;
                    if let Some(column) = column {
                        // The grid takes the keyboard, so the menu's Refresh (an action) reaches it.
                        this.view_mut(tab_id).grid_focus(cx).focus(window, cx);
                        this.context_click_header_column(tab_id, column, cx);
                    }
                }),
            )
            .context_menu({
                let root = menu_root.clone();
                move |menu, window, cx| {
                    // Read when the menu opens, not on every render.
                    let model = root.read_with(&*cx, |this, _| this.column_menu(tab_id, root.clone())).ok().flatten();
                    match model {
                        Some(model) => {
                            let shown = cx.entity();
                            let _ = root.update(cx, |this, cx| this.hold_refresh_for_menu(&shown, cx));
                            model.build(crate::ui::fit_menu_to_window(menu, window), window, cx)
                        }
                        None => menu,
                    }
                }
            });
        let header = match sticky_header {
            Some(cells) => header.child(
                super::sticky::StickyLeft::new(
                    &view.grid_horizontal_scroll,
                    div()
                        .absolute()
                        .left_0()
                        .top_0()
                        .h_full()
                        .w(px(sticky_width))
                        .bg(theme::grid_header())
                        .child(cells)
                        .when(frozen > 0, |this| this.child(sticky_divider())),
                ),
            ),
            None => header,
        };
        let mut rows = uniform_list(
            "query-results",
            // The loaded rows and the staged inserts among them.
            grid.row_count(),
            cx.processor(move |this, range: Range<usize>, _window, cx| {
                let view = this.view(tab_id);
                let selection = view.grid_ui.selection.borrow().clone();
                range
                    .map(|row| {
                        this.render_result_row(
                            tab_id,
                            row,
                            &view.grid_ui.layout,
                            &selection,
                            &columns,
                            cx,
                        )
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .w(px(content_width))
        .flex_1()
        .min_h_0()
        .track_scroll(&view.grid_scroll);
        rows.interactivity().base_style.overflow.x = Some(gpui::Overflow::Scroll);

        let body = self.render_grid_body(
            tab_id,
            rows,
            content_width,
            GridRowActions {
                can_pin: self.pinning_available(tab_id),
                pin_locked: self.pinning_locked(tab_id),
                can_stage_row,
                sql_connected,
                can_sql_sort,
                sql_connection: self.sql_copy_offered(tab_id),
            },
            cx,
        );
        let horizontal_scrollbar = div()
            .debug_selector(|| "grid-horizontal-scrollbar".into())
            .h(px(10.0))
            .flex_shrink_0()
            .bg(theme::background())
            .relative()
            // The bar is laid out on the strip (on the scroll handle's bounds it would lie over the last row and take
            // its clicks), with a track as thin as the strip: its thumb fits, 4 pt off the bottom.
            .child(
                Scrollbar::horizontal(&view.grid_horizontal_scroll)
                    .mode(ScrollbarMode::Always)
                    .viewport_from_layout()
                    .styles(|style| style.track(|track| track.width(px(10.0)))),
            );
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .overflow_hidden()
            .bg(theme::background())
            .relative()
            .child(
                div()
                    .id("grid-scroll")
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .overflow_hidden()
                    .key_context("grid")
                    .track_focus(&grid_focus)
                    .debug_selector(|| "grid-scroll-area".into())
                    .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, _, cx| {
                        let view = this.view(tab_id);
                        if view.grid_ui.inline_edit.is_some() {
                            return;
                        }
                        let selection = view.grid_ui.selection.borrow();
                        let Some(range) = selection.range else {
                            return;
                        };
                        let current = range.end;
                        // Paging and the ends of a row / column: PageUp / PageDown
                        // move a screenful of rows, Home / End the first / last
                        // column of the row, and with Ctrl (Cmd on macOS) the
                        // first / last row of the column.
                        let page = view.grid_page_rows();
                        let last_row = this.grid(tab_id).row_count().saturating_sub(1);
                        let last_column = this.display_column_count(tab_id).saturating_sub(1);
                        let secondary = event.keystroke.modifiers.secondary(cx);
                        let next = match event.keystroke.key.as_str() {
                            "pageup" => Some(CellPosition {
                                row: current.row.saturating_sub(page),
                                column: current.column,
                            }),
                            "pagedown" => Some(CellPosition {
                                row: (current.row + page).min(last_row),
                                column: current.column,
                            }),
                            "home" if secondary => Some(CellPosition {
                                row: 0,
                                column: current.column,
                            }),
                            "end" if secondary => Some(CellPosition {
                                row: last_row,
                                column: current.column,
                            }),
                            "home" => Some(CellPosition {
                                row: current.row,
                                column: 0,
                            }),
                            "end" => Some(CellPosition {
                                row: current.row,
                                column: last_column,
                            }),
                            "up" => current.row.checked_sub(1).map(|row| CellPosition {
                                row,
                                column: current.column,
                            }),
                            "down" => {
                                (current.row + 1 < this.grid(tab_id).row_count()).then_some(CellPosition {
                                    row: current.row + 1,
                                    column: current.column,
                                })
                            }
                            "left" => current.column.checked_sub(1).map(|column| CellPosition {
                                row: current.row,
                                column,
                            }),
                            "right" => (current.column + 1 < this.display_column_count(tab_id))
                                .then_some(CellPosition {
                                    row: current.row,
                                    column: current.column + 1,
                                }),
                            _ => return,
                        };
                        drop(selection);
                        let Some(next) = next else {
                            return;
                        };
                        let view = this.view_mut(tab_id);
                        let mut selection = view.grid_ui.selection.borrow_mut();
                        if event.keystroke.modifiers.shift {
                            selection.extend_to(next);
                        } else {
                            selection.select(next);
                        }
                        drop(selection);
                        view.grid_scroll
                            .scroll_to_item(next.row, gpui::ScrollStrategy::Nearest);
                        view.scroll_to_column(next.column);
                        // The panel follows the cursor cell, as it does for a click. A move that
                        // stays on the cell (PageDown on the last row) leaves it as it is.
                        if next != current {
                            this.refresh_cell_detail_target(tab_id, next);
                        }
                        this.follow_panel_compare(tab_id, cx);
                        cx.stop_propagation();
                        this.notify_tab(tab_id, cx);
                    }))
                    .on_action(cx.listener(move |this, _: &CopyGridSelection, _, cx| {
                        this.copy_grid_selection(tab_id, cx);
                    }))
                    // Edit > Copy (the OS copy action): an inline cell editor is
                    // a deeper context and keeps handling it for its own text.
                    .on_action(cx.listener(move |this, _: &gpui_component::input::Copy, _, cx| {
                        this.copy_grid_selection(tab_id, cx);
                    }))
                    // Select All (Ctrl/Cmd+A, the Edit menu): every cell of the page. A
                    // cell editor handles its own Select All before it gets here.
                    .on_action(cx.listener(move |this, _: &gpui_component::input::SelectAll, _, cx| {
                        if this.view(tab_id).grid_ui.inline_edit.is_some() {
                            cx.propagate();
                            return;
                        }
                        let rows = this.grid(tab_id).row_count();
                        let columns = this.display_column_count(tab_id);
                        if rows == 0 || columns == 0 {
                            return;
                        }
                        let mut selection = this.view(tab_id).grid_ui.selection.borrow_mut();
                        selection.select(CellPosition { row: 0, column: 0 });
                        selection.extend_to(CellPosition {
                            row: rows - 1,
                            column: columns - 1,
                        });
                        drop(selection);
                        this.follow_panel_compare(tab_id, cx);
                        this.notify_tab(tab_id, cx);
                    }))
                    .on_action(cx.listener(move |this, _: &EditGridCell, window, cx| {
                        this.open_cell_editor(tab_id, window, cx);
                    }))
                    .on_action(cx.listener(move |this, _: &CancelCellEdit, window, cx| {
                        this.cancel_inline_edit(tab_id, window, cx);
                    }))
                    .on_action(cx.listener(move |this, _: &ToggleRecordView, _, cx| {
                        // Tab belongs to a cell editor that is open (it indents or moves focus).
                        if this.view(tab_id).grid_ui.inline_edit.is_some() {
                            cx.propagate();
                            return;
                        }
                        this.toggle_record_view(tab_id, cx);
                    }))
                    .on_action(cx.listener(move |this, _: &RefreshGridResults, window, cx| {
                        let view = this.view(tab_id);
                        if view.grid_ui.inline_edit.is_none() && view.detail_ui.edit.is_none() {
                            this.refresh_tab_results(tab_id, window, cx);
                        }
                    }))
                    .map(|grid| super::fk_nav::with_fk_actions(grid, tab_id, cx))
                    .when(view.grid_ui.cell_drag.is_some(), |grid| grid.child(super::drag_select::cell_drag_listener(tab_id, cx)))
                    .child(
                        div()
                            .id("grid-h-scroll")
                            .h_full()
                            .overflow_x_scroll()
                            .overflow_y_scroll()
                            .track_scroll(&view.grid_horizontal_scroll)
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .w(px(content_width))
                                    .h_full()
                                    .child(header)
                                    .child(body),
                            ),
                    )
                    // The page's vertical scrollbar: a strip under the header, over the
                    // last pixels of the rows (the horizontal scroll never moves it).
                    .child(
                        div()
                            .absolute()
                            .top(px(theme::RESULT_GRID_HEADER_HEIGHT))
                            .right_0()
                            .bottom_0()
                            .w(Scrollbar::width())
                            .debug_selector(|| "grid-vertical-scrollbar".into())
                            .child(
                                Scrollbar::vertical(&view.grid_scroll)
                                    .mode(ScrollbarMode::Always)
                                    .viewport_from_layout(),
                            ),
                    )
                    .when(grid.row_count() == 0, |this| {
                        this.child(
                            div()
                                .absolute()
                                .top(px(theme::RESULT_GRID_HEADER_HEIGHT))
                                .bottom_0()
                                .left_0()
                                .right_0()
                                .child(self.render_result_empty_state(tab_id, cx)),
                        )
                    }),
            )
            .child(horizontal_scrollbar)
            .when_some(find_bar, |this, bar| this.child(bar))
    }

    /// A Mongo find tab showing the document/JSON view instead of the table.
    pub(in crate::app) fn mongo_documents_view_active(&self, tab_id: u64) -> bool {
        self.workspace
            .tab(tab_id)
            .and_then(|tab| {
                (tab.query_mode.is_mongo_find() || tab.query_mode.is_mongo_aggregate()).then(|| {
                    self.workspace
                        .runtime(tab.id)
                        .map(|runtime| runtime.mongo.view)
                })
            })
            .flatten()
            .is_some_and(|view| view != crate::mongo_result::MongoResultView::Table)
    }

    /// Connection state of the tab for the results area, with whether it
    /// holds a result (banner over it) or not (full placeholder).
    pub(in crate::app) fn tab_result_connection(
        &self,
        tab_id: u64,
    ) -> Option<(String, super::super::connection_ui::ResultConnectionState, bool)> {
        let tab = self.workspace.tab(tab_id)?;
        let state = self.result_connection_state(tab)?;
        Some((tab.connection_id.clone(), state, self.tab_holds_results(tab.id)))
    }

    /// The reconnect card standing in for the results while the tab's
    /// connection is not usable and it has no result to keep showing.
    pub(in crate::app) fn render_connection_state_placeholder(
        &mut self,
        tab_id: u64,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (connection, state, holds_results) = self.tab_result_connection(tab_id)?;
        (!holds_results)
            .then(|| self.render_result_connection_state(tab_id, &connection, state, cx))
    }

    /// The slim banner over a stale result, when the tab has one.
    pub(in crate::app) fn render_connection_state_banner(
        &mut self,
        tab_id: u64,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (connection, state, holds_results) = self.tab_result_connection(tab_id)?;
        holds_results
            .then(|| self.render_result_connection_banner(tab_id, &connection, state, cx))
    }

    pub(in crate::app) fn render_results_body(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.redis_string_view_active(tab_id) {
            return self.render_redis_string(tab_id, window, cx);
        }
        if self.plan_presentation_active(tab_id) {
            return self.render_plan_view(tab_id, cx);
        }
        if self.shell_text_active(tab_id) {
            return self.render_shell_text(tab_id, cx);
        }
        if let Some(stats) = self
            .script_stats_active(tab_id)
            .then(|| self.render_script_stats(tab_id))
            .flatten()
        {
            return stats;
        }
        let grid = self.grid(tab_id);
        if grid.row_count() == 0 && grid.column_count() == 0 {
            return self.render_result_empty_state(tab_id, cx);
        }
        if !self.columns_presentation_active(tab_id) && self.mongo_documents_view_active(tab_id) {
            self.view_mut(tab_id).grid_focus(cx);
            self.view_mut(tab_id).mongo_list_focus(cx);
            return self.render_mongo_documents(tab_id, cx);
        }
        let grid_pane = if self.diagram_presentation_active(tab_id) {
            self.render_diagram(tab_id, cx)
        } else if self.columns_presentation_active(tab_id) {
            self.render_columns_view(tab_id, cx)
        } else if self.chart_presentation_active(tab_id) {
            self.render_chart_pane(tab_id, cx)
        } else if self.map_presentation_active(tab_id) {
            self.render_map_pane(tab_id, cx)
        } else if self.record_view_active(tab_id) {
            self.render_record_pane(tab_id, cx)
        } else {
            self.render_grid_pane(tab_id, window, cx)
        };
        let rail = self.render_cell_detail_rail(tab_id, cx);
        // Layout: grid | panel | rail. The rail is always the far-right edge column.
        let with_rail = |content: AnyElement, rail: AnyElement| {
            div()
                .flex()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .child(div().flex_1().min_h_0().min_w_0().child(content))
                .child(rail)
                .into_any_element()
        };
        let closed_layout = |grid_pane: Div, rail: AnyElement| {
            div()
                .flex()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .child(grid_pane.flex_1().min_w_0())
                .child(rail)
                .into_any_element()
        };

        let Some(state) = self.tab_cell_detail(tab_id).cloned() else {
            return closed_layout(grid_pane, rail);
        };
        if !state.open {
            return closed_layout(grid_pane, rail);
        }
        // The panel is in a window or a tab of its own: the grid keeps the whole area.
        if matches!(state.placement, CellDetailPlacement::Window | CellDetailPlacement::Tab) {
            return closed_layout(grid_pane, rail);
        }
        // Open without a target (nothing selected yet): tabs show empty states.
        let detail = state.detail.as_ref();
        if state.placement == CellDetailPlacement::Popup {
            // The grid keeps the whole area; the panel floats above it.
            let popup =
                self.render_cell_detail_popup(tab_id, &state, detail, window.viewport_size(), cx);
            return div()
                .flex()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .child(grid_pane.flex_1().min_w_0())
                .child(rail)
                .child(popup)
                .into_any_element();
        }
        let detail_panel = self.render_cell_detail_panel(tab_id, &state, detail, cx);
        let layout = match state.placement {
            CellDetailPlacement::Right => {
                let root = cx.entity().downgrade();
                gpui_component::resizable::h_resizable(("cell-detail-layout", tab_id))
                    .on_resize(move |resize_state, _, app| {
                        let Some(size) = resize_state.read(app).sizes().get(1).copied() else {
                            return;
                        };
                        let _ = root.update(app, |this, cx| {
                            if let Some(runtime) = this.workspace.runtime_mut(tab_id) {
                                runtime.cell_detail.set_panel_size(f32::from(size));
                            }
                            this.notify_tab(tab_id, cx);
                        });
                    })
                    .child(
                        gpui_component::resizable::resizable_panel()
                            // With the detail's own least width this still fits the smallest results pane; more
                            // would push the detail's close button out of it.
                            .size_range(px(160.0)..gpui::Pixels::MAX)
                            .child(grid_pane),
                    )
                    .child(
                        gpui_component::resizable::resizable_panel()
                            .size(px(state.panel_size()))
                            .size_range(px(240.0)..px(640.0))
                            .child(detail_panel),
                    )
            }
            CellDetailPlacement::Popup | CellDetailPlacement::Window | CellDetailPlacement::Tab => {
                unreachable!("popup, window and tab return before the docked layouts")
            }
            CellDetailPlacement::Bottom => {
                let root = cx.entity().downgrade();
                gpui_component::resizable::v_resizable(("cell-detail-layout", tab_id))
                    .on_resize(move |resize_state, _, app| {
                        let Some(size) = resize_state.read(app).sizes().get(1).copied() else {
                            return;
                        };
                        let _ = root.update(app, |this, cx| {
                            if let Some(runtime) = this.workspace.runtime_mut(tab_id) {
                                runtime.cell_detail.set_panel_size(f32::from(size));
                            }
                            this.notify_tab(tab_id, cx);
                        });
                    })
                    .child(
                        gpui_component::resizable::resizable_panel()
                            .size_range(px(140.0)..gpui::Pixels::MAX)
                            .child(grid_pane),
                    )
                    .child(
                        gpui_component::resizable::resizable_panel()
                            .size(px(state.panel_size()))
                            .size_range(px(150.0)..px(420.0))
                            .child(detail_panel),
                    )
            }
        };
        with_rail(layout.into_any_element(), rail)
    }
}

/// Grid body text color: SQL NULLs are drawn muted so they read as
/// "no value" and differ from a literal `'NULL'` string, which keeps the
/// normal text color.
pub(in crate::app) fn grid_cell_text_color(is_null: bool) -> gpui::Rgba {
    if is_null {
        theme::text_faint()
    } else {
        theme::text()
    }
}

impl AppRoot {
    /// Copies the selected cells (the grid shortcut and Edit > Copy).
    pub(in crate::app) fn copy_grid_selection(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if self.view(tab_id).grid_ui.selection.borrow().range.is_some() {
            self.copy_format_to_clipboard(tab_id, super::copy::CopyFormat::Smart, cx);
        }
    }
}

#[cfg(test)]
mod null_color_tests {
    #[test]
    fn null_cells_are_muted_but_text_null_is_not() {
        assert_eq!(
            super::grid_cell_text_color(true),
            crate::theme::text_faint()
        );
        assert_eq!(super::grid_cell_text_color(false), crate::theme::text());
        assert_ne!(
            super::grid_cell_text_color(true),
            super::grid_cell_text_color(false)
        );
    }
}
