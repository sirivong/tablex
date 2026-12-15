//! The menu of a grid header's right-click. It acts on the picked columns when the click was on one of them (the
//! picked columns of `column_select`), else on the clicked column alone; the labels carry the count where it
//! helps. Every entry is the app's own implementation of it (the copy scopes, the pin model, the column
//! visibility of the table and MongoDB bars, the bulk edit, the export and the image export of the cell menu), and
//! an entry a result cannot do is disabled with the reason under its group.
//!
//! Groups, in order: copy, highlight, hide and freeze, the column's display (time zone, profile), edit, output,
//! refresh.

use super::super::*;
use super::grid::cell_menu_icon;
use crate::app::column_time::TimeMenu;
use gpui::SharedString;
use gpui_component::menu::PopupMenu;

/// Width of a line that says why an entry is disabled: it wraps inside the menu.
const REASON_WIDTH: f32 = 240.0;

/// The cells a loaded column is read for in the scan for identical values, over every column, before the scan gives up:
/// a column it did not finish is not offered for hiding.
const IDENTICAL_SCAN_READS: usize = 2_000_000;

/// How a highlighted column's cells are tinted: a few theme colours, per tab and for the session only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum ColumnTint {
    Blue,
    Green,
    Yellow,
    Red,
    Purple,
}

impl ColumnTint {
    pub(in crate::app) const ALL: [ColumnTint; 5] = [Self::Blue, Self::Green, Self::Yellow, Self::Red, Self::Purple];

    fn color(self) -> gpui::Rgba {
        match self {
            Self::Blue => theme::accent(),
            Self::Green => theme::success(),
            Self::Yellow => theme::warning(),
            Self::Red => theme::danger(),
            Self::Purple => theme::palette().chart_4,
        }
    }

    /// The tint of a cell: translucent, so the text and the row stripes read through it.
    pub(in crate::app) fn cell(self) -> gpui::Rgba {
        gpui::Rgba { a: 0.16, ..self.color() }
    }

    /// The solid colour of the strip under a highlighted header.
    pub(in crate::app) fn strip(self) -> gpui::Rgba {
        self.color()
    }

    fn label(self) -> std::borrow::Cow<'static, str> {
        match self {
            Self::Blue => t!("grid.highlight_blue"),
            Self::Green => t!("grid.highlight_green"),
            Self::Yellow => t!("grid.highlight_yellow"),
            Self::Red => t!("grid.highlight_red"),
            Self::Purple => t!("grid.highlight_purple"),
        }
    }
}

/// The picked display columns as runs of neighbours: `(first, last)` of each.
pub(in crate::app) fn column_spans(columns: &[usize]) -> Vec<(usize, usize)> {
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for column in columns {
        match spans.last_mut() {
            Some(last) if last.1 + 1 == *column => last.1 = *column,
            _ => spans.push((*column, *column)),
        }
    }
    spans
}

/// What pinning allows in this result now.
#[derive(Clone, Copy)]
struct FreezeState {
    available: bool,
    locked: bool,
    /// Number of pinned leading columns.
    pinned: usize,
    /// The result's first column is pinned ("Freeze First Column" is on).
    first_frozen: bool,
}

/// Everything the menu needs, read once when it opens.
pub(in crate::app) struct ColumnMenu {
    tab_id: u64,
    root: gpui::WeakEntity<AppRoot>,
    /// The display columns the menu acts on, in order: the picked ones, or the clicked one.
    columns: Vec<usize>,
    clicked: usize,
    /// The shown columns count: hiding never takes the last one.
    shown: usize,
    /// Whether the result lets its columns be hidden (a table's data tab, a MongoDB collection), else why not.
    hide: Result<(), String>,
    /// The display columns whose loaded values are all the same (and can go, leaving one column).
    identical: Vec<usize>,
    freeze: FreezeState,
    /// Why Bulk Edit and Generate Value cannot work on this result.
    edit_blocker: Option<String>,
    sql_export: bool,
    time: Option<TimeMenu>,
    profile: bool,
    /// The highlight the clicked column has.
    tint: Option<ColumnTint>,
}

impl AppRoot {
    /// The menu of the header that was right-clicked, from the state now.
    pub(in crate::app) fn column_menu(&self, tab_id: u64, root: gpui::WeakEntity<AppRoot>) -> Option<ColumnMenu> {
        let clicked = self.view(tab_id).grid_ui.context_header?;
        let picked: Vec<usize> = self
            .view(tab_id)
            .grid_ui
            .selection
            .borrow()
            .columns
            .as_ref()
            .filter(|pick| pick.contains(clicked))
            .map(|pick| pick.columns().collect())
            .unwrap_or_default();
        let columns = if picked.is_empty() { vec![clicked] } else { picked };
        let shown = self.display_column_count(tab_id);
        let tab = self.workspace.tab(tab_id)?;
        let hide = if tab.query_mode.is_table_data() {
            if self.sql_columns_locked(tab_id) {
                Err(super::pinning::PIN_LOCKED_HINT.to_owned())
            } else {
                Ok(())
            }
        } else if tab.query_mode.is_mongo_find() {
            Ok(())
        } else {
            Err(t!("grid.hide_unavailable").into_owned())
        };
        let identical = if hide.is_ok() { self.identical_value_columns(tab_id) } else { Vec::new() };
        let tint = self.column_name_of(tab_id, clicked).and_then(|name| self.view(tab_id).grid_ui.column_tints.get(&name).copied());
        Some(ColumnMenu {
            tab_id,
            root,
            columns,
            clicked,
            shown,
            hide,
            identical,
            freeze: FreezeState {
                available: self.pinning_available(tab_id),
                locked: self.pinning_locked(tab_id),
                pinned: self.view(tab_id).grid_ui.pinned,
                first_frozen: self.first_column_frozen(tab_id),
            },
            edit_blocker: self.column_edit_blocker(tab_id),
            sql_export: self.sql_sort_available(tab_id),
            time: self.time_menu_of(tab_id, clicked),
            profile: self.profile_target_of_tab(tab_id).is_some(),
            tint,
        })
    }

    fn column_name_of(&self, tab_id: u64, display: usize) -> Option<String> {
        let source = self.source_column_for_display(tab_id, display)?;
        self.grid(tab_id).column_name(source).map(str::to_owned)
    }

    /// Why a bulk edit or a generated value cannot be staged on this result, if it cannot: a read-only connection, a
    /// Redis element list, a result with no single key to address its rows by.
    fn column_edit_blocker(&self, tab_id: u64) -> Option<String> {
        let tab = self.workspace.tab(tab_id)?;
        if let Some(message) = self.read_only_edit_message(tab_id) {
            return Some(message);
        }
        if tab.query_mode.is_redis() {
            return Some(t!("grid.edit_unavailable_redis").into_owned());
        }
        if tab.query_mode.is_mongo_find() {
            return None;
        }
        if tab.query_mode.is_mongo() {
            return Some(t!("grid.edit_unavailable_read_only").into_owned());
        }
        self.sql_edit_key(tab_id).err().map(|error| error.to_string())
    }

    /// The shown columns whose loaded rows all hold the same value (all NULL counts as one), without the first of them
    /// when they are every shown column. The scan stops reading a column at its first different value, and gives up
    /// on the columns it did not finish after [`IDENTICAL_SCAN_READS`] reads (they are not offered), so opening the
    /// menu on a huge result costs a bounded few milliseconds.
    pub(in crate::app) fn identical_value_columns(&self, tab_id: u64) -> Vec<usize> {
        let grid = self.grid(tab_id);
        // Rows staged for insert hold no loaded values.
        let rows: Vec<usize> = if grid.staged_rows().is_empty() {
            Vec::new()
        } else {
            (0..grid.row_count()).filter(|row| !grid.is_staged_row(*row)).collect()
        };
        let row_count = if grid.staged_rows().is_empty() { grid.row_count() } else { rows.len() };
        if row_count < 2 {
            return Vec::new();
        }
        let row_at = |index: usize| if rows.is_empty() { index } else { rows[index] };
        let mut reads = 0usize;
        let mut identical = Vec::new();
        let shown = self.display_column_count(tab_id);
        for display in 0..shown {
            let Some(source) = self.source_column_for_display(tab_id, display) else {
                continue;
            };
            let first = CellPosition { row: row_at(0), column: source };
            let first_state = grid.cell_state(first);
            let first_text = (first_state == crate::grid::CellState::Value).then(|| grid.full_cell_text(first)).flatten();
            let mut same = true;
            for index in 1..row_count {
                reads += 1;
                if reads > IDENTICAL_SCAN_READS {
                    same = false;
                    break;
                }
                let position = CellPosition { row: row_at(index), column: source };
                if grid.cell_state(position) != first_state {
                    same = false;
                    break;
                }
                if first_state == crate::grid::CellState::Value {
                    let equal = match (grid.cell_str(position), first_text.as_deref()) {
                        (Some(text), Some(first)) => text == first,
                        _ => grid.full_cell_text(position) == first_text,
                    };
                    if !equal {
                        same = false;
                        break;
                    }
                }
            }
            if same {
                identical.push(display);
            }
            if reads > IDENTICAL_SCAN_READS {
                break;
            }
        }
        // One column always stays.
        if identical.len() == shown {
            identical.remove(0);
        }
        identical
    }

    /// The text Copy Column Metadata puts on the clipboard: for each column what the column details view shows (name, type,
    /// nullable, key, generated, auto increment, default) and its comment, a blank line between columns.
    pub(in crate::app) fn column_metadata_text(&self, tab_id: u64, columns: &[usize]) -> String {
        let Some(tab) = self.workspace.tab(tab_id) else {
            return String::new();
        };
        let comments = self.column_comments(tab_id);
        columns
            .iter()
            .filter_map(|column| {
                let detail = self.build_column_detail(tab, CellPosition { row: 0, column: *column })?;
                let mut lines: Vec<String> = detail.property_rows().into_iter().map(|(label, value)| format!("{label}: {value}")).collect();
                if let Some(comment) = comments.get(detail.name.as_str()) {
                    lines.push(format!("Comment: {comment}"));
                }
                Some(lines.join("\n"))
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// Highlights the columns shown at `columns` with `tint` (`None` clears it).
    pub(in crate::app) fn set_column_tint(&mut self, tab_id: u64, columns: &[usize], tint: Option<ColumnTint>, cx: &mut Context<Self>) {
        let names: Vec<String> = columns.iter().filter_map(|column| self.column_name_of(tab_id, *column)).collect();
        let tints = &mut self.view_mut(tab_id).grid_ui.column_tints;
        for name in names {
            match tint {
                Some(tint) => {
                    tints.insert(name, tint);
                }
                None => {
                    tints.remove(&name);
                }
            }
        }
        self.notify_tab(tab_id, cx);
    }

    /// Hides the columns shown at `columns`.
    pub(in crate::app) fn hide_header_columns(&mut self, tab_id: u64, columns: &[usize], cx: &mut Context<Self>) {
        let names: Vec<String> = columns.iter().filter_map(|column| self.column_name_of(tab_id, *column)).collect();
        let Some(tab) = self.workspace.tab(tab_id) else {
            return;
        };
        if tab.query_mode.is_table_data() {
            self.hide_sql_columns(tab_id, names, cx);
        } else if tab.query_mode.is_mongo_find() {
            self.hide_mongo_columns(tab_id, &names, cx);
        }
    }

    /// Open Column Details: the Column tab of the details panel, on the clicked column.
    fn open_header_column_details(&mut self, tab_id: u64, column: usize, cx: &mut Context<Self>) {
        self.open_cell_detail_tab_at(tab_id, CellDetailTab::Column, Some(CellPosition { row: 0, column }), cx);
    }
}

/// A menu entry that runs `run` on the app: an element, so it has a selector the tests click.
fn entry(
    menu: &ColumnMenu,
    selector: &'static str,
    label: impl Into<SharedString>,
    icon: Icon,
    disabled: bool,
    run: impl Fn(&mut AppRoot, &mut Window, &mut Context<AppRoot>) + 'static,
) -> PopupMenuItem {
    let (label, root) = (label.into(), menu.root.clone());
    PopupMenuItem::element(move |_, _| div().debug_selector(move || selector.into()).child(label.clone()))
        .icon(icon)
        .disabled(disabled)
        .on_click(move |_, window, app| {
            let _ = root.update(app, |this, cx| run(this, window, cx));
        })
}

/// A line under a group that says why one of its entries is disabled.
fn reason(selector: &'static str, text: impl Into<SharedString>) -> PopupMenuItem {
    let text = text.into();
    PopupMenuItem::element(move |_, _| {
        div()
            .debug_selector(move || selector.into())
            .w(px(REASON_WIDTH))
            .py_1()
            .text_xs()
            .text_color(theme::text_muted())
            .whitespace_normal()
            .child(text.clone())
    })
    .disabled(true)
}

impl ColumnMenu {
    /// The whole menu, on `menu` (which the caller made fit the window).
    pub(in crate::app) fn build(self, menu: PopupMenu, window: &mut Window, cx: &mut Context<PopupMenu>) -> PopupMenu {
        let menu = menu.min_w(px(260.0));
        let menu = self.copy_group(menu, window, cx);
        let menu = self.highlight_group(menu, window, cx);
        let menu = self.hide_and_freeze_group(menu);
        let menu = self.display_group(menu);
        let menu = self.edit_group(menu, window, cx);
        let menu = self.output_group(menu, window, cx);
        menu.separator().menu_with_icon(t!("grid.refresh"), cell_menu_icon("icons/refresh-cw.svg"), Box::new(RefreshGridResults))
    }

    fn copy_group(&self, menu: PopupMenu, _window: &mut Window, _cx: &mut Context<PopupMenu>) -> PopupMenu {
        let (tab_id, count) = (self.tab_id, self.columns.len());
        let (clicked, columns) = (self.clicked, self.columns.clone());
        let menu = menu.item(entry(
            self,
            "header-menu-copy-name",
            t!("grid.copy_column_name"),
            menu_icon(Lucide::Copy),
            false,
            move |this, _, cx| {
                if let Ok(text) = this.column_names_text(tab_id, &[clicked]) {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
                }
            },
        ));
        let metadata_columns = columns.clone();
        let menu = menu.item(entry(
            self,
            "header-menu-copy-metadata",
            if count > 1 { t!("grid.copy_column_metadata_count", count = count) } else { t!("grid.copy_column_metadata") },
            menu_icon(Lucide::FileText),
            false,
            move |this, _, cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(this.column_metadata_text(tab_id, &metadata_columns)));
            },
        ));
        let menu = if count > 1 {
            let names_columns = columns.clone();
            menu.item(entry(
                self,
                "header-menu-copy-names",
                t!("grid.copy_column_names_count", count = count),
                menu_icon(Lucide::Columns3),
                false,
                move |this, _, cx| {
                    if let Ok(text) = this.column_names_text(tab_id, &names_columns) {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
                    }
                },
            ))
        } else {
            menu
        };
        menu.item(entry(
            self,
            "header-menu-details",
            t!("grid.open_column_details"),
            cell_menu_icon("icons/columns-3.svg"),
            false,
            move |this, _, cx| this.open_header_column_details(tab_id, clicked, cx),
        ))
    }

    fn highlight_group(&self, menu: PopupMenu, window: &mut Window, cx: &mut Context<PopupMenu>) -> PopupMenu {
        let (tab_id, root, columns, current) = (self.tab_id, self.root.clone(), self.columns.clone(), self.tint);
        menu.separator().submenu_with_icon(Some(menu_icon(Lucide::Palette)), t!("grid.highlight"), window, cx, move |submenu, _, _| {
            let choice = |selector: &'static str, label: SharedString, dot: Option<gpui::Rgba>, tint: Option<ColumnTint>| {
                let (root, columns) = (root.clone(), columns.clone());
                PopupMenuItem::element(move |_, _| {
                    div()
                        .debug_selector(move || selector.into())
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .size(px(10.0))
                                .rounded_full()
                                .flex_shrink_0()
                                .border_1()
                                .border_color(theme::border_strong())
                                .when_some(dot, |this, color| this.bg(color)),
                        )
                        .child(label.clone())
                })
                .checked(current == tint)
                .on_click(move |_, _, app| {
                    let _ = root.update(app, |this, cx| this.set_column_tint(tab_id, &columns, tint, cx));
                })
            };
            let selectors = ["header-menu-tint-blue", "header-menu-tint-green", "header-menu-tint-yellow", "header-menu-tint-red", "header-menu-tint-purple"];
            let submenu = ColumnTint::ALL.iter().zip(selectors).fold(submenu, |submenu, (tint, selector)| {
                submenu.item(choice(selector, tint.label().into_owned().into(), Some(tint.strip()), Some(*tint)))
            });
            submenu.separator().item(choice("header-menu-tint-none", t!("grid.highlight_none").into_owned().into(), None, None))
        })
    }

    fn hide_and_freeze_group(&self, menu: PopupMenu) -> PopupMenu {
        let (tab_id, count) = (self.tab_id, self.columns.len());
        let menu = menu.separator();
        // Hide.
        let hide_columns = self.columns.clone();
        let can_hide = self.hide.is_ok() && self.shown > count;
        let menu = menu.item(entry(
            self,
            "header-menu-hide",
            if count > 1 { t!("grid.hide_columns_count", count = count) } else { t!("grid.hide_column") },
            cell_menu_icon("icons/eye-off.svg"),
            !can_hide,
            move |this, _, cx| this.hide_header_columns(tab_id, &hide_columns, cx),
        ));
        let identical = self.identical.clone();
        let identical_count = identical.len();
        let label = t!("grid.hide_identical_columns", count = identical_count).into_owned();
        let note = t!("grid.identical_based_on_loaded").into_owned();
        let root = self.root.clone();
        let disabled = self.hide.is_err() || identical_count == 0;
        let menu = menu.item(
            PopupMenuItem::element(move |_, _| {
                div()
                    .debug_selector(|| "header-menu-hide-identical".into())
                    .flex()
                    .flex_col()
                    .child(label.clone())
                    .child(div().text_xs().text_color(theme::text_muted()).child(note.clone()))
            })
            .icon(cell_menu_icon("icons/eye-off.svg"))
            .disabled(disabled)
            .on_click(move |_, _, app| {
                let _ = root.update(app, |this, cx| this.hide_header_columns(tab_id, &identical, cx));
            }),
        );
        let menu = match &self.hide {
            Err(why) => menu.item(reason("header-menu-hide-reason", why.clone())),
            Ok(_) if !can_hide => menu.item(reason("header-menu-hide-reason", t!("grid.keep_one_column").into_owned())),
            Ok(_) => menu,
        };
        // Freeze.
        let freeze = self.freeze;
        let off = !freeze.available || freeze.locked;
        let menu = menu.separator();
        let menu = if count > 1 {
            let pin_columns = self.columns.clone();
            menu.item(entry(
                self,
                "header-menu-freeze-selected",
                t!("grid.freeze_selected_columns", count = count),
                cell_menu_icon("icons/pin.svg"),
                off,
                move |this, _, cx| this.pin_columns(tab_id, &pin_columns, cx),
            ))
        } else {
            menu
        };
        let clicked = self.clicked;
        let menu = menu.item(if clicked < freeze.pinned {
            entry(self, "header-menu-pin", t!("grid.unpin_column_2"), cell_menu_icon("icons/pin.svg"), off, move |this, _, cx| this.unpin_column(tab_id, clicked, cx))
        } else {
            entry(self, "header-menu-pin", t!("grid.freeze_current_column"), cell_menu_icon("icons/pin.svg"), off, move |this, _, cx| this.pin_column(tab_id, clicked, cx))
        });
        let menu = menu.item(entry(
            self,
            "header-menu-freeze-to",
            t!("grid.freeze_to_column"),
            cell_menu_icon("icons/pin.svg"),
            off || freeze.pinned == clicked + 1,
            move |this, _, cx| this.freeze_to_column(tab_id, clicked, cx),
        ));
        let menu = menu.item(
            entry(
                self,
                "header-menu-freeze-first",
                t!("grid.freeze_first_column"),
                cell_menu_icon("icons/pin.svg"),
                off,
                move |this, _, cx| this.toggle_freeze_first_column(tab_id, cx),
            )
            .checked(freeze.first_frozen),
        );
        let menu = if freeze.pinned > 0 {
            menu.item(entry(
                self,
                "header-menu-unpin-all",
                t!("grid.unpin_all_columns"),
                cell_menu_icon("icons/pin.svg"),
                off,
                move |this, _, cx| this.unpin_all_columns(tab_id, cx),
            ))
        } else {
            menu
        };
        if !freeze.available {
            menu.item(reason("header-menu-freeze-reason", t!("grid.freeze_unavailable").into_owned()))
        } else if freeze.locked {
            menu.item(reason("header-menu-freeze-reason", super::pinning::PIN_LOCKED_HINT))
        } else {
            menu
        }
    }

    /// How the clicked column's values read, and its profile (the entries the header menu already had).
    fn display_group(&self, menu: PopupMenu) -> PopupMenu {
        if self.time.is_none() && !self.profile {
            return menu;
        }
        let (tab_id, clicked) = (self.tab_id, self.clicked);
        let mut menu = menu.separator();
        if let Some(kind) = self.time {
            menu = menu.item(entry(
                self,
                "header-menu-time-format",
                match kind {
                    TimeMenu::Integer => t!("time_zone.menu_show_as_date_time"),
                    TimeMenu::DateTime => t!("time_zone.menu_time_zone"),
                },
                cell_menu_icon("icons/calendar-clock.svg"),
                false,
                move |this, window, cx| this.open_column_time_dialog(tab_id, clicked, window, cx),
            ));
        }
        if self.profile {
            menu = menu.item(entry(
                self,
                "header-menu-profile",
                t!("profile.menu_column"),
                cell_menu_icon("icons/chart-column-big.svg"),
                false,
                move |this, _, cx| this.profile_column_of_tab(tab_id, clicked, cx),
            ));
        }
        menu
    }

    fn edit_group(&self, menu: PopupMenu, window: &mut Window, cx: &mut Context<PopupMenu>) -> PopupMenu {
        let tab_id = self.tab_id;
        let blocked = self.edit_blocker.is_some();
        let menu = menu.separator().item(entry(
            self,
            "header-menu-bulk-edit",
            t!("grid.bulk_edit_selection"),
            cell_menu_icon("icons/pencil.svg"),
            blocked,
            move |this, window, cx| this.open_context_bulk_edit(tab_id, window, cx),
        ));
        let menu = if blocked {
            menu.item(
                PopupMenuItem::new(t!("grid.generate_value")).icon(cell_menu_icon("icons/wand-sparkles.svg")).disabled(true),
            )
        } else {
            menu.submenu_with_icon(
                Some(cell_menu_icon("icons/wand-sparkles.svg")),
                t!("grid.generate_value"),
                window,
                cx,
                super::grid::generate_value_submenu(self.root.clone(), tab_id),
            )
        };
        let menu = menu.item(entry(
            self,
            "header-menu-clear-selection",
            t!("grid.clear_selection"),
            cell_menu_icon("icons/square-dashed.svg"),
            false,
            move |this, _, cx| {
                this.view(tab_id).grid_ui.selection.borrow_mut().clear();
                this.notify_tab(tab_id, cx);
            },
        ));
        match &self.edit_blocker {
            Some(why) => menu.item(reason("header-menu-edit-reason", why.clone())),
            None => menu,
        }
    }

    fn output_group(&self, menu: PopupMenu, window: &mut Window, cx: &mut Context<PopupMenu>) -> PopupMenu {
        let (tab_id, root, sql_available) = (self.tab_id, self.root.clone(), self.sql_export);
        let columns = self.columns.clone();
        let menu = menu.separator().item(entry(
            self,
            "header-menu-screenshot",
            t!("grid.screenshot_selected_columns"),
            cell_menu_icon("icons/camera.svg"),
            false,
            move |this, _, cx| this.copy_columns_snapshot_image(tab_id, &columns, cx),
        ));
        menu.submenu_with_icon(Some(cell_menu_icon("icons/download.svg")), t!("grid.export"), window, cx, move |submenu, window, _| {
            use super::export::ContextExportFormat;
            let submenu = crate::ui::fit_menu_to_window(submenu, window).label(t!("grid.selected_columns"));
            ContextExportFormat::ALL.iter().fold(submenu, |submenu, (format, label)| {
                let (root, format) = (root.clone(), *format);
                submenu.item(
                    PopupMenuItem::new(format.menu_name(label))
                        .icon(format.icon())
                        .disabled(format == ContextExportFormat::Sql && !sql_available)
                        .on_click(move |_, window, app| {
                            let _ = root.update(app, |this, cx| this.export_context_selection(tab_id, format, false, window, cx));
                        }),
                )
            })
            .when(!sql_available, |submenu| {
                submenu.separator().label(t!("grid.sql_export_needs")).label(t!("grid.a_connected_table"))
            })
        })
    }
}
