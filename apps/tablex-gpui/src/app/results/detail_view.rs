use super::super::*;
use super::detail::CellDetailEditor;
use gpui_component::button::{ButtonCustomVariant, ButtonGroup};

#[cfg(test)]
thread_local! {
    /// The cell (position, type, whether it shows the JSON viewer) each drawn frame of the
    /// Details panel showed (tests only).
    pub(in crate::app) static DETAIL_FRAMES: std::cell::RefCell<Vec<(CellPosition, String, bool)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// The "View as" choice of a column follows the selection down it: every cell whose value the kind is
/// offered for shows it, the others their original value (the choice stays for the next cell that takes it).
pub(in crate::app) fn scoped_convert(
    convert: &HashMap<usize, crate::cell_value::ConvertKind>,
    source_column: usize,
    options: &[crate::cell_value::ConvertKind],
) -> Option<crate::cell_value::ConvertKind> {
    convert.get(&source_column).copied().filter(|kind| options.contains(kind))
}

impl AppRoot {
    pub(in crate::app) fn render_cell_detail_column(
        &self,
        column: Option<&CellDetailColumn>,
    ) -> AnyElement {
        let Some(column) = column else {
            return cell_detail_empty_state("cell-detail-column-panel", t!("grid.select_a_column"));
        };
        let rows = column.property_rows();
        div()
            .id("cell-detail-column-panel")
            .debug_selector(|| "cell-detail-column-panel".into())
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .p(px(12.0))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .text_size(px(11.0))
            .children(rows.into_iter().map(|(name, value)| {
                property_row(name.into(), 88.0, theme::text(), value, None)
            }))
            .into_any_element()
    }
    pub(in crate::app) fn render_cell_detail_rail(
        &self,
        tab_id: u64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let active_tab = self
            .tab_cell_detail(tab_id)
            .and_then(|state| state.open.then_some(state.tab));
        let open_tabs: Vec<CellDetailTab> = self
            .tab_cell_detail(tab_id)
            .filter(|state| state.open)
            .map(|state| state.opened_tabs.clone())
            .unwrap_or_default();
        let button = |selector: &'static str,
                      path: &'static str,
                      label: std::borrow::Cow<'static, str>,
                      tab: CellDetailTab,
                      cell_height: f32| {
            let active = active_tab == Some(tab);
            let open = open_tabs.contains(&tab);
            let control = Button::new((selector, tab_id))
                .icon(Icon::empty().path(path).size(px(16.0)))
                .with_size(Size::Small)
                .compact()
                .custom(chrome_button_variant(open, cx))
                .rounded(px(4.0))
                .w(px(28.0))
                .h(px(28.0))
                .selected(open)
                .tooltip(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_cell_detail_tab(tab_id, tab, cx);
                }));
            div()
                .relative()
                .w_full()
                .h(px(cell_height))
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .when(active, |this| {
                    this.child(
                        div()
                            .absolute()
                            .left_0()
                            .top(px((cell_height - 20.0) / 2.0))
                            .w(px(2.0))
                            .h(px(20.0))
                            .rounded_r(px(1.0))
                            .bg(theme::accent()),
                    )
                })
                .child(div().debug_selector(move || selector.into()).child(control))
        };

        div()
            .id(("cell-detail-rail", tab_id))
            .debug_selector(|| "cell-detail-rail".into())
            .w(px(36.0))
            .h_full()
            .flex()
            .flex_col()
            .items_center()
            .flex_shrink_0()
            .bg(theme::chrome())
            .border_l_1()
            .border_color(theme::border())
            .child(
                div()
                    .debug_selector(|| "cell-detail-rail-header".into())
                    .w_full()
                    .h(px(theme::RESULT_GRID_HEADER_HEIGHT))
                    .flex()
                    .flex_col()
                    .flex_shrink_0()
                    .child(button(
                        "cell-detail-rail-details",
                        "icons/frame.svg",
                        t!("grid.cell_details"),
                        CellDetailTab::Details,
                        theme::RESULT_GRID_HEADER_HEIGHT - 1.0,
                    ))
                    .child(div().w_full().h(px(1.0)).flex_shrink_0().bg(theme::border())),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(2.0))
                    .pt(px(6.0))
                    .child(button(
                        "cell-detail-rail-column",
                        "icons/columns-3.svg",
                        t!("grid.column_details"),
                        CellDetailTab::Column,
                        32.0,
                    ))
                    .child(button(
                        "cell-detail-rail-row",
                        "icons/list-checks.svg",
                        t!("grid.row_details"),
                        CellDetailTab::Row,
                        32.0,
                    )),
            )
            .into_any_element()
    }

    pub(in crate::app) fn render_cell_detail_row(
        &self,
        tab_id: u64,
        state: &crate::cell_detail::CellDetailState,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(row) = state.row.as_ref() else {
            return div()
                .debug_selector(|| "cell-detail-row-panel".into())
                .flex_1()
                .items_center()
                .justify_center()
                .text_color(theme::text_muted())
                .child(t!("grid.select_a_row_to_inspect"))
                .into_any_element();
        };
        // Only the visible range is materialized; the flattened rows are
        // cached in the state and rebuilt on expansion/row changes.
        let rows = state.row_tree.clone();
        let tree_list = uniform_list(
            ("cell-detail-row-tree", tab_id),
            rows.len(),
            cx.processor(move |this, range: Range<usize>, _window, cx| {
                let runtime = this.workspace.runtime(tab_id);
                range
                    .map(|index| {
                        let tree_row = &rows[index];
                        let expanded = tree_row.container
                            && runtime.is_some_and(|runtime| {
                                runtime.cell_detail.row_expanded.contains(&tree_row.path)
                            });
                        let indent = tree_row.depth as f32 * ROW_TREE_INDENT;
                        let mut element = div()
                            .id(("cell-detail-tree-row", index))
                            .debug_selector(|| "cell-detail-tree-row".into())
                            .h(px(ROW_TREE_HEIGHT))
                            .w_full()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .w(px(ROW_TREE_KEY_WIDTH.max(indent + 62.0)))
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .pl(px(indent))
                                    .child(
                                        div()
                                            .w(px(16.0))
                                            .flex_shrink_0()
                                            .text_color(theme::text_muted())
                                            .when(tree_row.container, |this| {
                                                this.child(
                                                    Icon::new(if expanded {
                                                        IconName::ChevronDown
                                                    } else {
                                                        IconName::ChevronRight
                                                    })
                                                    .size(px(12.0)),
                                                )
                                            }),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.0))
                                            .truncate()
                                            .text_color(theme::accent())
                                            .child(tree_row.key.clone()),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .truncate()
                                    .text_color(row_tree_value_color(
                                        &tree_row.type_name,
                                        tree_row.container,
                                    ))
                                    .child(tree_row.value.clone()),
                            )
                            .child(
                                div()
                                    .w(px(ROW_TREE_TYPE_WIDTH))
                                    .flex_shrink_0()
                                    .truncate()
                                    .text_right()
                                    .text_size(px(10.0))
                                    .text_color(row_tree_type_color(&tree_row.type_name))
                                    .child(tree_row.type_name.to_string()),
                            );
                        if tree_row.container {
                            let path = tree_row.path.clone();
                            element = element
                                .cursor_pointer()
                                .hover(|style| style.bg(theme::hover()))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_cell_detail_row_path(tab_id, &path, cx);
                                }));
                        }
                        element.into_any_element()
                    })
                    .collect()
            }),
        )
        .flex_1()
        .min_h_0()
        .track_scroll(&self.view(tab_id).cell_detail_row_scroll);

        let is_mongo = self
            .workspace
            .tab(tab_id)
            .is_some_and(|tab| tab.query_mode.is_mongo_find());
        let view = state.row_view;
        let root = cx.entity().downgrade();
        let view_toggle = {
            use crate::cell_detail::RowView;
            let options: [(RowView, std::borrow::Cow<'static, str>, &'static str); 2] = [
                (RowView::Tree, t!("grid.tree"), "cell-detail-row-view-tree"),
                (RowView::Json, "JSON".into(), "cell-detail-row-view-json"),
            ];
            ButtonGroup::new(("cell-detail-row-view", tab_id))
                .outline()
                .compact()
                .with_size(Size::XSmall)
                .children(options.iter().enumerate().map(|(index, (option, label, selector))| {
                    Button::new(("cell-detail-row-view-option", index))
                        .label(label.clone())
                        .debug_selector(|| (*selector).into())
                        .selected(view == *option)
                }))
                .on_click({
                    let root = root.clone();
                    let options = options.clone();
                    move |selected, _, app| {
                        if let Some((option, _, _)) =
                            selected.first().and_then(|index| options.get(*index))
                        {
                            let option = *option;
                            let _ = root.update(app, |this, cx| {
                                this.set_cell_detail_row_view(tab_id, option, cx);
                            });
                        }
                    }
                })
        };
        let body: AnyElement = match view {
            crate::cell_detail::RowView::Tree => tree_list.into_any_element(),
            crate::cell_detail::RowView::Json => match self.view(tab_id).json_views.cell_json.as_ref() {
                // Official code editor (tree-sitter JSON highlighting),
                // read-only and unwrapped: virtualized, scrolls horizontally.
                Some(viewer) => div()
                    .id("cell-detail-json-panel")
                    .debug_selector(|| "cell-detail-json-panel".into())
                    .flex_1()
                    .min_h_0()
                    .child(
                        Editor::new(&viewer.state)
                            .readonly(true)
                            .appearance(false)
                            .bordered(false)
                            .h_full(),
                    )
                    .into_any_element(),
                None => div().flex_1().into_any_element(),
            },
        };
        div()
            .id("cell-detail-row-panel")
            .debug_selector(|| "cell-detail-row-panel".into())
            .size_full()
            .flex()
            .flex_col()
            .py(px(8.0))
            .font_family("Menlo")
            .text_size(px(12.0))
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .px(px(12.0))
                    .pb(px(6.0))
                    .font_family("Inter")
                    .text_size(px(11.0))
                    .text_color(theme::text_muted())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(format!("Row {} · read-only", row.row_number)),
                    )
                    .when(
                        is_mongo && view == crate::cell_detail::RowView::Json,
                        |this| {
                            this.child(div().debug_selector(|| "cell-detail-json-mode".into()).child(
                                super::json_view::ejson_mode_toggle(
                                    ("cell-detail-json-mode-toggle", tab_id),
                                    state.row_json_mode,
                                    root.clone(),
                                    move |this, mode| {
                                        if let Some(runtime) = this.workspace.runtime_mut(tab_id) {
                                            runtime.cell_detail.row_json_mode = mode;
                                        }
                                    },
                                ),
                            ))
                        },
                    )
                    .child(view_toggle),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .when(view == crate::cell_detail::RowView::Tree, |this| this.px(px(12.0)))
                    .child(body),
            )
            .children(self.render_related_rows(tab_id, cx))
            .into_any_element()
    }

    /// One header tab: label button + close button. The close
    /// button owns a reserved 16x16 slot (no layout shift), sits at least 6px
    /// from the label, and shows on the active tab and on hover; compact
    /// (icon-only) tabs show it on hover only so a click on the icon can never
    /// hit it. Middle-click closes; right-click offers Close / Close Others.
    fn render_cell_detail_tab(
        &self,
        tab_id: u64,
        tab: CellDetailTab,
        active: bool,
        compact: bool,
        lone: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (selector, close_selector, icon, label) = match tab {
            CellDetailTab::Details => (
                "cell-detail-details-tab",
                "cell-detail-details-tab-close",
                "icons/frame.svg",
                t!("grid.value"),
            ),
            CellDetailTab::Column => (
                "cell-detail-column-tab",
                "cell-detail-column-tab-close",
                "icons/columns-3.svg",
                t!("grid.column"),
            ),
            CellDetailTab::Row => (
                "cell-detail-row-tab",
                "cell-detail-row-tab-close",
                "icons/list-checks.svg",
                t!("grid.row"),
            ),
            CellDetailTab::Compare => (
                "cell-detail-compare-tab",
                "cell-detail-compare-tab-close",
                "icons/git-compare.svg",
                t!("grid.compare_tab"),
            ),
        };
        // The only open tab is the panel's title: its icon and label, no tab chrome and no close
        // button of its own (the panel's close button ends the panel).
        if lone {
            return super::placement::panel_title(
                div()
                    .debug_selector(move || selector.into())
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(Icon::empty().path(icon).size(px(13.0)))
                    .child(div().debug_selector(move || format!("{selector}-body")).child(label)),
            )
            .into_any_element();
        }
        let color = if active {
            theme::text()
        } else {
            theme::text_muted()
        };
        let close = Button::new((close_selector, tab_id))
            .icon(Icon::new(IconName::Close).size(px(10.0)))
            .with_size(Size::XSmall)
            .compact()
            .custom(chrome_button_variant(false, cx))
            .rounded(px(3.0))
            .w(px(16.0))
            .h(px(16.0))
            .tooltip(t!("grid.close_tab"))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.close_cell_detail_tab(tab_id, tab, cx);
            }));
        let show_close_at_rest = active && !compact;
        let root = cx.entity().downgrade();
        div()
            .id(("cell-detail-tab", tab as usize))
            .relative()
            .group(selector)
            .debug_selector(move || selector.into())
            .h_full()
            .flex()
            .min_w(px(32.0))
            .items_center()
            .pl(px(2.0))
            .pr(px(2.0))
            .text_size(px(12.0))
            .text_color(color)
            .when(active, |this| this.bg(theme::background()))
            .when(!active, |this| this.hover(|style| style.bg(theme::hover())))
            .on_mouse_down(
                gpui::MouseButton::Middle,
                cx.listener(move |this, _, _, cx| {
                    this.close_cell_detail_tab(tab_id, tab, cx);
                }),
            )
            .child(
                div()
                    .id((selector, tab_id))
                    .debug_selector(move || format!("{selector}-body"))
                    .flex()
                    .flex_1()
                    .min_w(px(28.0))
                    .h_full()
                    .items_center()
                    .justify_center()
                    .gap(px(4.0))
                    .px(px(5.0))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_cell_detail_tab(tab_id, tab, cx);
                    }))
                    .when(compact, |this| {
                        let label = label.clone();
                        this.tooltip(move |window, cx| {
                            gpui_component::tooltip::Tooltip::new(gpui::SharedString::from(label.clone())).build(window, cx)
                        })
                    })
                    .child(
                        Icon::empty()
                            .path(icon)
                            .size(px(13.0))
                            .text_color(if active { theme::accent() } else { color })
                            .flex_shrink_0(),
                    )
                    .when(!compact, |this| this.child(div().truncate().child(label))),
            )
            .child(
                div()
                    .debug_selector(move || close_selector.into())
                    .w(px(16.0))
                    .h(px(16.0))
                    .flex_shrink_0()
                    // Icon-only tabs have no room for a reserved slot: the
                    // close button overlays the tab's right edge on hover only.
                    .when(compact, |this| this.absolute().right(px(0.0)).top(px(9.0)))
                    .when(!compact, |this| this.ml(px(1.0)))
                    .when(!show_close_at_rest, |this| {
                        this.invisible().group_hover(selector, |style| style.visible())
                    })
                    .child(close),
            )
            .context_menu(move |menu, _, _| {
                let close_root = root.clone();
                let others_root = root.clone();
                menu.item(PopupMenuItem::new(t!("common.close")).icon(menu_icon(IconName::Close)).on_click(move |_, _, app| {
                    let _ = close_root.update(app, |this, cx| this.close_cell_detail_tab(tab_id, tab, cx));
                }))
                .item(PopupMenuItem::new(t!("grid.close_others")).icon(menu_icon(IconName::Close)).on_click(move |_, _, app| {
                    let _ = others_root
                        .update(app, |this, cx| this.close_other_cell_detail_tabs(tab_id, tab, cx));
                }))
            })
            .into_any_element()
    }

    /// The rectangle the popup must stay inside: the GRID area only. Its top is
    /// the grid header's top, its bottom the footer's top edge, and it lies
    /// between the left rail (plus the columns panel when open) and the right
    /// rail, so rails, panel and footer stay visible and clickable and the
    /// SQL editor is never covered. The whole window until the results area
    /// was measured.
    pub(in crate::app) fn cell_detail_popup_area(
        &self,
        tab_id: u64,
        viewport: gpui::Size<gpui::Pixels>,
    ) -> crate::cell_detail::PopupArea {
        let Some(bounds) = self.view(tab_id).results_bounds.get() else {
            return (0.0, 0.0, f32::from(viewport.width), f32::from(viewport.height));
        };
        (
            f32::from(bounds.left()) + RAIL_WIDTH,
            f32::from(bounds.top()),
            f32::from(bounds.right()) - RAIL_WIDTH,
            f32::from(bounds.bottom()),
        )
    }

    /// Window position of the popup: the stored one once the user moved it,
    /// otherwise the default that avoids the selected cell. Shared by rendering
    /// and drag start so a drag begins exactly where the popup is drawn.
    pub(in crate::app) fn cell_detail_popup_position(
        &self,
        tab_id: u64,
        geometry: &crate::cell_detail::PopupGeometry,
        area: crate::cell_detail::PopupArea,
    ) -> (f32, f32) {
        // The area starts at the grid's left edge; the selected cell's x comes
        // from the grid layout and its horizontal scroll.
        let grid_left = area.0;
        let view = self.view(tab_id);
        let avoid = view
            .grid_ui
            .selection
            .borrow()
            .range
            .map(|range| range.normalized().start.column)
            .filter(|column| *column < view.grid_ui.layout.widths.len())
            .map(|column| {
                let layout = &view.grid_ui.layout;
                let left = grid_left
                    + layout.gutter_width
                    + layout.offset(column)
                    + f32::from(view.grid_horizontal_scroll.offset().x);
                (left, left + layout.widths[column])
            });
        geometry.resolved_position_avoiding(area, avoid)
    }

    /// The cell detail panel as a floating, non-modal panel (`placement::floating_popup`).
    pub(in crate::app) fn render_cell_detail_popup(
        &self,
        tab_id: u64,
        state: &crate::cell_detail::CellDetailState,
        detail: Option<&CellDetail>,
        viewport: gpui::Size<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let area = self.cell_detail_popup_area(tab_id, viewport);
        let geometry = state.popup.geometry.clamped(area);
        let position = self.cell_detail_popup_position(tab_id, &geometry, area);
        let panel = self.render_cell_detail_panel(tab_id, state, detail, cx);
        super::placement::floating_popup(
            super::placement::FloatingPopup {
                selector: "cell-detail-popup",
                geometry,
                position,
                viewport,
                dragging: state.popup.drag.is_some(),
            },
            panel,
            cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                this.begin_cell_detail_popup_drag(
                    tab_id,
                    crate::cell_detail::PopupDragKind::Resize,
                    event.position,
                    window.viewport_size(),
                    cx,
                );
            }),
            cx.listener(move |this, event: &gpui::MouseMoveEvent, window, cx| {
                this.update_cell_detail_popup_drag(tab_id, event.position, window.viewport_size(), cx);
            }),
            cx.listener(move |this, _: &gpui::MouseUpEvent, _, cx| this.end_cell_detail_popup_drag(tab_id, cx)),
        )
    }

    /// The panel in a surface of its own (a window or a Value tab): all of it, following the
    /// selection of its tab.
    pub(in crate::app) fn render_cell_detail_window(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.sync_cell_detail_viewers(tab_id, window, cx);
        let Some(state) = self.tab_cell_detail(tab_id).cloned() else {
            return div().into_any_element();
        };
        div()
            .size_full()
            .child(self.render_cell_detail_panel(tab_id, &state, state.detail.as_ref(), cx))
            .into_any_element()
    }

    pub(in crate::app) fn render_cell_detail_panel(
        &self,
        tab_id: u64,
        state: &crate::cell_detail::CellDetailState,
        detail: Option<&CellDetail>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // Without a target the Details body is an empty state; the shared
        // header/chrome code below still needs a value to read from.
        let has_detail = detail.is_some();
        let placeholder;
        let detail = match detail {
            Some(detail) => detail,
            None => {
                placeholder = CellDetail::placeholder();
                &placeholder
            }
        };
        #[cfg(test)]
        if has_detail {
            DETAIL_FRAMES.with(|frames| {
                frames.borrow_mut().push((detail.position, detail.type_name.clone(), detail.formatted_json.is_some()))
            });
        }
        let panel_is_bottom = state.placement == CellDetailPlacement::Bottom;
        let panel_is_popup = state.placement == CellDetailPlacement::Popup;
        let panel_is_window = state.placement == CellDetailPlacement::Window;
        let body_padding = if panel_is_bottom { 6.0 } else { 12.0 };
        let body_gap = if panel_is_bottom { 6.0 } else { 10.0 };
        let is_details = state.tab == CellDetailTab::Details;
        let editing = is_details
            && self
                .view(tab_id)
                .detail_ui
                .edit
                .as_ref()
                .is_some_and(|edit| edit.position == detail.position);
        // A geometry value on its Map view: the drawing needs room.
        let geo_shown = !editing && has_detail && self.geo_map_shown(tab_id, detail);
        // About three lines of the value and its border, in every placement.
        let value_min_height: f32 = if geo_shown { 220.0 } else { 64.0 };

        let placement_root = cx.entity().downgrade();
        let placement = super::placement::panel_place_button(
            ("cell-detail-placement", tab_id),
            "cell-detail-placement",
            &CELL_DETAIL_PLACES,
            panel_place_of(state.placement),
            t!("grid.panel_placement").into_owned(),
            cx,
            move |place, app| {
                let _ = placement_root.update(app, |this, cx| {
                    this.move_panel(crate::app::panel_drag::DraggedPanel::CellDetail(tab_id), place, cx);
                });
            },
        );
        let close = super::placement::panel_icon_button(
            ("cell-detail-close", tab_id),
            Icon::new(IconName::Close),
            chrome_button_variant(false, cx),
        )
        .tooltip(t!("grid.close_panel"))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.close_cell_detail_panel(tab_id, cx);
        }));

        let wrap = |selector: &'static str, button: Button| {
            div()
                .debug_selector(move || selector.into())
                .flex_shrink_0()
                .child(button)
        };
        // Labels stay unless the panel is too narrow to fit them.
        let measured = self.view(tab_id).cell_detail_width.get();
        let compact_tabs = state.placement == CellDetailPlacement::Right
            && crate::cell_detail::tabs_are_compact(if measured > 0.0 {
                measured
            } else {
                state.right_width
            });
        let tab_strip = div()
            .debug_selector(|| "cell-detail-tab-strip".into())
            .flex()
            .min_w_0()
            .h_full()
            .items_center()
            .overflow_hidden()
            .children(state.opened_tabs.iter().map(|tab| {
                self.render_cell_detail_tab(tab_id, *tab, *tab == state.tab, compact_tabs, state.opened_tabs.len() == 1, cx)
            }));
        // The tabs need the width: no gaps between them and the buttons, as before.
        let header = super::placement::panel_header("cell-detail-header", panel_place_of(state.placement))
            .gap(px(0.0))
            .pr(px(4.0))
            .child(tab_strip)
            // Spacer between tabs and controls; in popup mode it is the
            // title-bar drag handle, and in a window of its own on Linux it moves the window.
            .child(
                super::placement::move_window_on_linux(
                    div()
                        .debug_selector(|| "cell-detail-drag-handle".into())
                        .flex_1()
                        .min_w(px(8.0))
                        .h_full(),
                    self.cell_detail_in_window(tab_id),
                )
                    .when(panel_is_popup, |this| {
                        this.cursor_grab().on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                                this.begin_cell_detail_popup_drag(
                                    tab_id,
                                    crate::cell_detail::PopupDragKind::Move,
                                    event.position,
                                    window.viewport_size(),
                                    cx,
                                );
                            }),
                        )
                    })
                    // Docked, or in a tab, the empty part drags the panel to another place (a popup
                    // and a window have their own move).
                    .id(("cell-detail-drag", tab_id))
                    .when(!panel_is_popup && !panel_is_window, |this| {
                        crate::app::panel_drag::panel_drag_source(
                            this,
                            cx.entity().downgrade(),
                            crate::app::panel_drag::DraggedPanel::CellDetail(tab_id),
                        )
                    }),
            )
            // The compare's own controls (the panel's place, Tab included, is the menu after them).
            .when(state.tab == CellDetailTab::Compare, |this| this.children(self.panel_compare_actions(tab_id, cx)))
            .child(div().flex_shrink_0().child(placement))
            // In a tab the tab's own x closes the panel: a second x in the header would be one too many.
            .when(!self.cell_detail_in_tab(tab_id), |this| this.child(wrap("cell-detail-close", close)));

        let metadata_label_width = if panel_is_bottom { 44.0 } else { 64.0 };
        let metadata_row = |selector: &'static str,
                            value_selector: &'static str,
                            label: std::borrow::Cow<'static, str>,
                            value: String,
                            color: gpui::Rgba| {
            property_row(label, metadata_label_width, color, value, Some(value_selector))
                .debug_selector(move || selector.into())
        };
        let row_row = metadata_row(
            "cell-detail-row",
            "cell-detail-row-value",
            t!("grid.row"),
            detail.row_number.to_string(),
            theme::text(),
        );
        let length_row = metadata_row(
            "cell-detail-length",
            "cell-detail-length-value",
            t!("grid.length"),
            detail.length.to_string(),
            theme::text(),
        );
        let null_row = metadata_row(
            "cell-detail-null",
            "cell-detail-null-value",
            "NULL".into(),
            detail.is_null.to_string(),
            if detail.is_null {
                theme::warning()
            } else {
                theme::text_muted()
            },
        );
        let comment_row = (!detail.comment.is_empty()).then(|| {
            metadata_row(
                "cell-detail-comment",
                "cell-detail-comment-value",
                t!("grid.comment"),
                detail.comment.clone(),
                theme::text(),
            )
        });
        let metadata = div()
            .debug_selector(|| "cell-detail-metadata".into())
            .w_full()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .flex_shrink_0()
            .text_size(px(11.0));
        // The column name leads the Details body (replaces the old header
        // suffix and the "Column" metadata row), with its type next to it.
        let column_title = div()
            .debug_selector(|| "cell-detail-column".into())
            .flex_shrink_0()
            .flex()
            .items_baseline()
            .gap(px(8.0))
            .min_w_0()
            .child(
                div()
                    .debug_selector(|| "cell-detail-column-value".into())
                    .min_w_0()
                    .truncate()
                    .text_size(px(13.0))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme::text())
                    .child(detail.column_name.clone()),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(px(11.0))
                    .text_color(grid_column_type_color(&detail.type_name))
                    .child(detail.type_name.clone()),
            )
            .children(detail.cell_class.map(|class| {
                div()
                    .debug_selector(|| "cell-detail-cell-class".into())
                    .flex_shrink_0()
                    .text_size(px(11.0))
                    .text_color(theme::text_muted())
                    .child(class)
            }));
        let metadata = if panel_is_bottom {
            metadata.child(
                div()
                    .flex()
                    .gap(px(12.0))
                    .child(row_row.flex_1())
                    .child(length_row.flex_1())
                    .child(null_row.flex_1()),
            )
        } else {
            metadata
                .child(
                    div()
                        .flex()
                        .gap(px(12.0))
                        .child(row_row.flex_1())
                        .child(length_row.flex_1()),
                )
                .child(null_row)
        }
        .children(comment_row);

        let is_mongo = self
            .workspace
            .tab(tab_id)
            .is_some_and(|tab| tab.query_mode.is_mongo_find());
        let json_like = detail.formatted_json.is_some();
        let mode = self.view(tab_id).detail_ui.value_mode;
        let binary = detail.binary.as_ref().filter(|_| !editing);
        // The viewer already shows the pretty JSON in Formatted mode: "JSON pretty" would repeat it.
        let viewer_shows_pretty_json = json_like && !is_mongo && mode == crate::cell_value::ValueMode::Formatted;
        let convert_options: Vec<_> = if editing {
            Vec::new()
        } else {
            detail
                .convert_options
                .iter()
                .copied()
                .filter(|kind| !(viewer_shows_pretty_json && *kind == crate::cell_value::ConvertKind::JsonPretty))
                .collect()
        };
        let source_column = detail.source_column;
        let active_convert = scoped_convert(
            &self.view(tab_id).detail_ui.convert,
            detail.source_column,
            &convert_options,
        );
        let display_zone = active_convert
            .filter(|kind| *kind == crate::cell_value::ConvertKind::UnixTimestamp)
            .and_then(|_| self.view_as_display_zone(tab_id, detail.source_column));
        let convert_preview = active_convert
            .filter(|kind| *kind != crate::cell_value::ConvertKind::TimeZone)
            .and_then(|kind| self.converted_preview(tab_id, detail, kind, display_zone.as_ref()).map(|text| (kind, text)));
        // A JSON viewer above a preview keeps room for about ten lines: the panel body scrolls instead of
        // squeezing the viewer to two.
        let value_min_height = if json_like && convert_preview.is_some() { value_min_height.max(180.0) } else { value_min_height };
        // A Base64 value viewed as an image: the picture goes in the value box, as a binary value's does.
        let converted_image = active_convert
            .filter(|kind| kind.is_image())
            .and_then(|_| self.converted_image(tab_id, detail));
        // The time zone conversion: its controls and what they make of the value.
        let time_zone_view = self
            .view(tab_id)
            .detail_ui
            .time
            .as_ref()
            .filter(|_| active_convert == Some(crate::cell_value::ConvertKind::TimeZone))
            .map(|form| {
                let shape = crate::time_zone::shape(&detail.value);
                let result = crate::cell_value::time_zone_preview(&detail.value, &form.format.borrow());
                let controls = form.controls(
                    "cell-detail-time",
                    shape == crate::time_zone::Shape::Epoch,
                    shape == crate::time_zone::Shape::Naive,
                );
                (controls, result)
            });

        let panel_width = match self.view(tab_id).cell_detail_width.get() {
            measured if measured > 0.0 => measured,
            _ => state.right_width,
        };
        let value_box_child = if editing {
            let editor = self
                .view(tab_id)
                .detail_ui
                .edit
                .as_ref()
                .expect("cell detail editor should exist while editing")
                .editor
                .clone();
            let is_text = matches!(editor, CellDetailEditor::Text(_));
            div()
                .size_full()
                .capture_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, _, cx| {
                    if event.is_held {
                        return;
                    }
                    if event.keystroke.key == "escape" {
                        cx.stop_propagation();
                        this.cancel_cell_detail_editor(tab_id, cx);
                    } else if event.keystroke.key == "enter"
                        && !event.keystroke.modifiers.shift
                        && is_text
                    {
                        cx.stop_propagation();
                        this.commit_cell_detail_editor(tab_id, cx);
                    }
                }))
                .child(match &editor {
                    CellDetailEditor::Text(state) => {
                        Textarea::new(state).appearance(true).h_full().into_any_element()
                    }
                    CellDetailEditor::Code(state) => {
                        Editor::new(state).appearance(true).h_full().into_any_element()
                    }
                })
                .into_any_element()
        } else if geo_shown {
            self.render_geo_value(tab_id)
        } else if let Some(binary) = binary {
            self.render_binary_value(tab_id, detail, binary, panel_width, cx)
        } else if let Some(image) = &converted_image {
            self.render_binary_value(tab_id, detail, image, panel_width, cx)
        } else if let (true, Some(viewer)) =
            (json_like, self.view(tab_id).json_views.cell_value.as_ref())
        {
            // Official code editor: tree-sitter JSON highlighting, read-only.
            div()
                .debug_selector(|| "cell-detail-json-value".into())
                .size_full()
                .child(Editor::new(&viewer.state).readonly(true).appearance(false).bordered(false).h_full())
                .into_any_element()
        } else {
            div()
                .size_full()
                .overflow_y_scrollbar()
                .child(
                    div()
                        .child(
                            // A NULL reads muted, as in the grid, so it never
                            // passes for the text `NULL`.
                            div()
                                .text_color(super::grid::grid_cell_text_color(detail.is_null))
                                .child(match &detail.shown_in {
                                    Some(shown) => shown.text.clone(),
                                    None => detail.value_preview.clone(),
                                }),
                        )
                        .children(detail.shown_in.as_ref().map(|shown| {
                            div()
                                .debug_selector(|| "cell-detail-shown-in".into())
                                .pt(px(6.0))
                                .font_family("Inter")
                                .text_size(px(10.0))
                                .text_color(theme::text_muted())
                                .whitespace_normal()
                                .child(t!("time_zone.detail_shown_in", zone = shown.zone, value = detail.value).to_string())
                        }))
                        .when(detail.value_preview_truncated, |this| {
                            this.child(
                                div()
                                    .pt(px(6.0))
                                    .font_family("Inter")
                                    .text_size(px(10.0))
                                    .text_color(theme::text_muted())
                                    .child(t!("grid.preview_truncated_edit_to_inspect_the_full_value")),
                            )
                        })
                        .when(detail.json_unformatted, |this| {
                            this.child(
                                div()
                                    .debug_selector(|| "cell-detail-json-unformatted".into())
                                    .pt(px(6.0))
                                    .font_family("Inter")
                                    .text_size(px(10.0))
                                    .text_color(theme::text_muted())
                                    .child(format!(
                                        "Too large to format ({} characters): shown as stored.",
                                        detail.length
                                    )),
                            )
                        })
                        .children(detail.read_only_reason.map(|reason| {
                            div()
                                .debug_selector(|| "cell-detail-read-only-reason".into())
                                .pt(px(6.0))
                                .font_family("Inter")
                                .text_size(px(10.0))
                                .text_color(theme::text_muted())
                                .child(reason)
                        })),
                )
                .into_any_element()
        };
        let value_body = div()
            .debug_selector(|| "cell-detail-value-box".into())
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(value_min_height))
            .min_w(px(0.0))
            .p(px(if geo_shown {
                0.0
            } else if json_like || editing || binary.is_some() || converted_image.is_some() {
                2.0
            } else {
                8.0
            }))
            .bg(theme::surface())
            .border_1()
            .border_color(theme::border())
            .rounded(px(4.0))
            .overflow_hidden()
            .text_size(px(12.0))
            .font_family("Menlo")
            .child(value_box_child);

        let root = cx.entity().downgrade();
        let mode_options: Vec<(crate::cell_value::ValueMode, std::borrow::Cow<'static, str>)> = if is_mongo {
            vec![
                (crate::cell_value::ValueMode::Formatted, t!("grid.formatted")),
                (crate::cell_value::ValueMode::Canonical, t!("grid.canonical")),
                (crate::cell_value::ValueMode::Raw, t!("grid.raw")),
            ]
        } else {
            vec![
                (crate::cell_value::ValueMode::Formatted, t!("grid.formatted_json")),
                (crate::cell_value::ValueMode::Raw, t!("grid.raw")),
            ]
        };
        let mode_toggle = ButtonGroup::new(("cell-detail-value-mode", tab_id))
            .outline()
            .compact()
            .with_size(Size::XSmall)
            .children(mode_options.iter().enumerate().map(|(index, (option, label))| {
                Button::new(("cell-detail-value-mode-option", index))
                    .label(label.clone())
                    .selected(mode == *option)
            }))
            .on_click({
                let root = root.clone();
                let options = mode_options.clone();
                move |selected, _, app| {
                    if let Some((option, _)) = selected.first().and_then(|index| options.get(*index)) {
                        let option = *option;
                        let _ = root.update(app, |this, cx| {
                            this.view_mut(tab_id).detail_ui.value_mode = option;
                            this.notify_tab(tab_id, cx);
                        });
                    }
                }
            });
        // A geometry in a text cell (hex WKB, WKT): the value as it is, or drawn. A binary cell has the Map
        // option in its own Hex / Text / Image switch.
        let geo_modes = ButtonGroup::new(("cell-detail-geo-mode", tab_id))
            .outline()
            .compact()
            .with_size(Size::XSmall)
            .children([(false, tstatic!("map.mode_text")), (true, tstatic!("map.mode_map"))].into_iter().enumerate().map(
                |(index, (map, label))| {
                    Button::new(("cell-detail-geo-mode-option", index))
                        .debug_selector(move || format!("cell-detail-geo-mode-{}", if map { "map" } else { "text" }))
                        .label(label)
                        .selected(geo_shown == map)
                },
            ))
            .on_click({
                let root = root.clone();
                let position = detail.position;
                move |selected, _, app| {
                    if let Some(index) = selected.first() {
                        let mode = if *index == 1 {
                            super::binary_view::BinaryMode::Map
                        } else {
                            super::binary_view::BinaryMode::Text
                        };
                        let _ = root.update(app, |this, cx| this.set_binary_mode(tab_id, position, mode, cx));
                    }
                }
            });
        let convert_menu = Button::new(("cell-detail-convert", tab_id))
            .icon(Icon::empty().path("icons/arrow-left-right.svg").size(px(12.0)))
            .label(t!("grid.convert_preview"))
            .with_size(Size::XSmall)
            .compact()
            .ghost()
            .dropdown_caret(true)
            // Right-aligned to the trigger so the menu grows leftwards and
            // stays inside the panel (the trigger sits at the panel's right edge).
            .dropdown_menu_with_anchor(gpui::Anchor::TopRight, {
                let root = root.clone();
                let options = convert_options.clone();
                move |menu, _, _| {
                    let mut menu = menu.min_w(px(220.0)).item(
                        PopupMenuItem::new(t!("grid.original_value"))
                            .checked(active_convert.is_none())
                            .on_click({
                                let root = root.clone();
                                move |_, _, app| {
                                    let _ = root.update(app, |this, cx| {
                                        this.view_mut(tab_id).detail_ui.convert.remove(&source_column);
                                        this.notify_tab(tab_id, cx);
                                    });
                                }
                            }),
                    );
                    for kind in options.iter().copied() {
                        let root = root.clone();
                        menu = menu.item(
                            PopupMenuItem::new(kind.label())
                                .checked(active_convert == Some(kind))
                                .on_click(move |_, window, app| {
                                    let _ = root.update(app, |this, cx| {
                                        if kind == crate::cell_value::ConvertKind::TimeZone
                                            && this.view(tab_id).detail_ui.time.is_none()
                                        {
                                            let form = super::super::time_format_form::TimeFormatForm::new(
                                                &crate::time_zone::TimeFormat::default(),
                                                window,
                                                cx,
                                            );
                                            this.view_mut(tab_id).detail_ui.time = Some(form);
                                        }
                                        this.view_mut(tab_id).detail_ui.convert.insert(source_column, kind);
                                        this.notify_tab(tab_id, cx);
                                    });
                                }),
                        );
                    }
                    menu
                }
            });
        let icon_action = |selector: &'static str,
                           path: &'static str,
                           label: std::borrow::Cow<'static, str>,
                           cx: &mut Context<Self>| {
            Button::new((selector, tab_id))
                .icon(Icon::empty().path(path).size(px(13.0)))
                .with_size(Size::XSmall)
                .compact()
                .custom(chrome_button_variant(false, cx))
                .rounded(px(4.0))
                .tooltip(label)
        };
        // The label never shrinks or wraps; when the panel is too narrow for
        // the label and every control on one line, the controls wrap onto
        // further right-aligned lines instead of squeezing the label.
        let draft_differs = editing && self.draft_differs_from_original(tab_id, cx);
        let value_controls = div()
            .debug_selector(|| "cell-detail-value-controls".into())
            .ml_auto()
            .min_w_0()
            .flex()
            .flex_wrap()
            .justify_end()
            .items_center()
            .gap(px(4.0))
            .when(json_like && !editing, |this| {
                this.child(div().debug_selector(|| "cell-detail-value-mode".into()).child(mode_toggle))
            })
            .when(!editing && detail.binary.is_none() && detail.geo.is_some(), |this| {
                this.child(div().debug_selector(|| "cell-detail-geo-modes".into()).child(geo_modes))
            })
            .when(
                !editing && detail.binary.is_none() && detail.binary_form.is_some() && detail.editable,
                |this| {
                    this.child(div().debug_selector(|| "cell-detail-binary-load".into()).child(
                        super::binary_view::binary_icon_button(
                            "cell-detail-binary-load",
                            tab_id,
                            "icons/upload.svg",
                            t!("grid.load_from_file"),
                            chrome_button_variant(false, cx),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| this.load_cell_binary(tab_id, cx))),
                    ))
                },
            )
            .when_some(binary, |this, binary| {
                let variant = chrome_button_variant(false, cx);
                this.child(
                    div()
                        .debug_selector(|| "cell-detail-binary-modes".into())
                        .child(self.render_binary_mode_switch(tab_id, detail, binary, cx)),
                )
                .child(div().debug_selector(|| "cell-detail-binary-save".into()).child(
                    super::binary_view::binary_icon_button(
                        "cell-detail-binary-save",
                        tab_id,
                        "icons/download.svg",
                        t!("grid.save_to_file"),
                        variant,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.save_cell_binary(tab_id, cx))),
                ))
                .when(detail.editable && detail.binary_form.is_some(), |this| {
                    this.child(div().debug_selector(|| "cell-detail-binary-load".into()).child(
                        super::binary_view::binary_icon_button(
                            "cell-detail-binary-load",
                            tab_id,
                            "icons/upload.svg",
                            t!("grid.load_from_file"),
                            variant,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| this.load_cell_binary(tab_id, cx))),
                    ))
                })
            })
            .when(!convert_options.is_empty(), |this| {
                this.child(div().debug_selector(|| "cell-detail-convert".into()).child(convert_menu))
            })
            .when(
                !editing
                    && detail.editable
                    && binary.is_none_or(crate::cell_detail::BinaryDetail::text_editable),
                |this| {
                this.child(div().debug_selector(|| "cell-detail-edit".into()).child(
                    icon_action("cell-detail-edit", "icons/pencil.svg", t!("grid.edit_value"), cx).on_click(
                        cx.listener(move |this, _, window, cx| {
                            this.open_cell_detail_editor(tab_id, window, cx);
                        }),
                    ),
                ))
                },
            )
            .when(!editing, |this| {
                this.child(div().debug_selector(|| "cell-detail-copy-value".into()).child(
                    icon_action("cell-detail-copy-value", "icons/copy.svg", t!("grid.copy_value"), cx)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.copy_cell_detail_value(tab_id, cx);
                        })),
                ))
            })
            .when(editing && draft_differs, |this| {
                this.child(div().debug_selector(|| "cell-detail-compare-original".into()).child(
                    icon_action("cell-detail-compare-original", "icons/git-compare.svg", t!("grid.compare_with_original"), cx)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.compare_draft_with_original(tab_id, cx);
                        })),
                ))
            })
            .when(!editing, |this| {
                this.child(div().debug_selector(|| "cell-detail-compare-clipboard".into()).child(
                    icon_action("cell-detail-compare-clipboard", "icons/git-compare.svg", t!("grid.compare_with_clipboard"), cx)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let position = this.selected_cell_detail(tab_id).map(|detail| detail.position);
                            this.compare_grid_with_clipboard(tab_id, position, cx);
                        })),
                ))
            });
        let value_header = div()
            .debug_selector(|| "cell-detail-value-header".into())
            .flex_shrink_0()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(4.0))
            .min_h(px(22.0))
            .child(
                div()
                    .debug_selector(|| "cell-detail-value-label".into())
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .text_size(px(11.0))
                    .text_color(theme::text_muted())
                    .child(t!("grid.value")),
            )
            .child(value_controls);
        let editing_controls = div()
            .flex()
            .justify_end()
            .gap(px(4.0))
            .flex_shrink_0()
            .child(
                div().debug_selector(|| "cell-detail-cancel".into()).child(
                    Button::new(("cell-detail-cancel", tab_id))
                        .label(t!("common.cancel"))
                        .with_size(Size::Small)
                        .compact()
                        .outline()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.cancel_cell_detail_editor(tab_id, cx);
                        })),
                ),
            )
            .child(
                div().debug_selector(|| "cell-detail-confirm".into()).child(
                    Button::new(("cell-detail-confirm", tab_id))
                        .label(t!("grid.confirm"))
                        .with_size(Size::Small)
                        .compact()
                        .primary()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.commit_cell_detail_editor(tab_id, cx);
                        })),
                ),
            );
        let value = div()
            .debug_selector(|| "cell-detail-value".into())
            .flex()
            .flex_col()
            .flex_1()
            // The header row, the gap and the least box: below this the box would run into what follows.
            .min_h(px(value_min_height + 22.0 + 4.0))
            .gap(px(4.0))
            .child(value_header)
            .child(value_body)
            .when_some(binary, |this, binary| {
                this.child(self.render_binary_subbar(tab_id, detail, binary, cx))
            })
            .when_some(convert_preview, |this, (kind, text)| {
                this.child(
                    div()
                        .debug_selector(|| "cell-detail-convert-preview".into())
                        .flex_shrink_0()
                        .px(px(8.0))
                        .py(px(4.0))
                        .rounded(px(4.0))
                        .bg(theme::accent_surface())
                        .text_size(px(11.0))
                        .child(
                            div()
                                .text_color(theme::text_muted())
                                .child(t!("grid.view_as_preview", kind = kind.label()).to_string()),
                        )
                        .child(
                            // A long or many-lined conversion (pretty JSON, XML) scrolls inside the chip; the
                            // clipboard gets the whole text.
                            div()
                                .debug_selector(|| "cell-detail-convert-text".into())
                                .max_h(px(220.0))
                                // The panel's body around it is a `Scrollable`, whose `ScrollBounce` takes every
                                // wheel event over a plain scroll area while the body overflows.
                                .overflow_y_scrollbar()
                                .id(("cell-detail-convert-text", tab_id))
                                .font_family("Menlo")
                                .text_color(theme::text())
                                .whitespace_normal()
                                .child(crate::cell_detail::preview_value(&text).0.into_owned()),
                        ),
                )
            })
            .when_some(time_zone_view, |this, (controls, result)| {
                this.child(
                    div()
                        .debug_selector(|| "cell-detail-time-zone".into())
                        .flex_shrink_0()
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .px(px(8.0))
                        .py(px(6.0))
                        .rounded(px(4.0))
                        .bg(theme::accent_surface())
                        .text_size(px(11.0))
                        .child(
                            div()
                                .text_color(theme::text_muted())
                                .child(t!("grid.view_as_preview", kind = crate::cell_value::ConvertKind::TimeZone.label()).to_string()),
                        )
                        .child(match result {
                            Ok(converted) => div()
                                .debug_selector(|| "cell-detail-time-zone-result".into())
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .font_family("Menlo")
                                        .text_color(theme::text())
                                        .whitespace_normal()
                                        .child(converted.text),
                                )
                                .children(converted.later.map(|later| {
                                    div()
                                        .text_color(theme::text_muted())
                                        .child(t!("time_zone.fold_note", later = later).to_string())
                                })),
                            Err(error) => div()
                                .debug_selector(|| "cell-detail-time-zone-error".into())
                                .text_color(theme::danger())
                                .whitespace_normal()
                                .child(crate::time_zone::error_text(&error)),
                        })
                        .child(controls),
                )
            })
            .when(editing, |this| this.child(editing_controls));

        let action_row = |selector: &'static str, path: &'static str, label: std::borrow::Cow<'static, str>| {
            div()
                .id((selector, tab_id))
                .debug_selector(move || selector.into())
                .h(px(26.0))
                .px(px(8.0))
                .flex()
                .items_center()
                .gap(px(8.0))
                .rounded(px(4.0))
                .cursor_pointer()
                .text_size(px(12.0))
                .text_color(theme::text())
                .hover(|style| style.bg(theme::hover()))
                .child(
                    Icon::empty()
                        .path(path)
                        .size(px(13.0))
                        .text_color(theme::text_muted())
                        .flex_shrink_0(),
                )
                .child(div().truncate().child(label))
        };
        let actions = div()
            .debug_selector(|| "cell-detail-actions".into())
            .flex_shrink_0()
            .w_full()
            .flex()
            .flex_col()
            .p(px(4.0))
            .border_t_1()
            .border_color(theme::border())
            .when(
                !editing && detail.nullable && detail.editable && !detail.is_null,
                |this| {
                    this.child(
                        action_row("cell-detail-set-null", "icons/eraser.svg", t!("grid.set_null"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.set_cell_detail_null(tab_id, window, cx);
                            })),
                    )
                },
            )
            .child(
                action_row("cell-detail-copy-column", "icons/copy.svg", t!("grid.copy_column_name"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.copy_cell_detail_column_name(tab_id, cx);
                    })),
            )
            .child(
                action_row(
                    "cell-detail-copy-sql-condition",
                    "icons/filter.svg",
                    t!("grid.copy_sql_condition"),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.copy_cell_detail_sql_condition(tab_id, cx);
                })),
            );

        let body_content = match state.tab {
            CellDetailTab::Details if !has_detail => {
                cell_detail_empty_state("cell-detail-empty", t!("grid.select_a_cell_in_the_grid"))
            }
            // Docked at the bottom the panel is short and wide: the title, the metadata and the actions
            // sit in a column on the left and the value gets the whole height on the right.
            CellDetailTab::Details if panel_is_bottom => div()
                .debug_selector(|| "cell-detail-body-content".into())
                .w_full()
                .h_full()
                .min_h_0()
                .overflow_hidden()
                .flex()
                .flex_row()
                .gap(px(12.0))
                // The value's column keeps the right margin inside its scroll area, for its scrollbar.
                .pl(px(12.0))
                .py(px(body_padding))
                .child(
                    div()
                        .id(("cell-detail-body-scroll", tab_id))
                        .debug_selector(|| "cell-detail-body-side".into())
                        .w(px(300.0))
                        .flex_shrink_0()
                        .h_full()
                        .flex()
                        .flex_col()
                        .gap(px(body_gap))
                        .overflow_y_scrollbar()
                        .child(column_title)
                        .child(metadata)
                        .child(actions),
                )
                .child(
                    div()
                        .id(("cell-detail-value-scroll", tab_id))
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .flex()
                        .flex_col()
                        .gap(px(body_gap))
                        .pr(crate::ui::SCROLLBAR_GUTTER)
                        .overflow_y_scrollbar()
                        // Holding a gesture rides on the bounce, which is off by default outside macOS, iOS and
                        // Android: the value's editor would take a gesture that began above it.
                        .scroll_bounce(true)
                        .child(value)
                        .when_some(self.detail_message(tab_id), |this, error| {
                            this.child(
                                div()
                                    .debug_selector(|| "cell-detail-error".into())
                                    .flex_shrink_0()
                                    .text_size(px(10.0))
                                    .text_color(theme::danger())
                                    .child(error),
                            )
                        }),
                )
                .into_any_element(),
            // A panel too short for the title, the metadata, a value box and the actions scrolls them
            // all in here, so the box is never covered by the actions.
            CellDetailTab::Details => div()
                .debug_selector(|| "cell-detail-body-content".into())
                .w_full()
                .h_full()
                .min_h_0()
                .overflow_hidden()
                .child(
                    div()
                        .id(("cell-detail-body-scroll", tab_id))
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap(px(body_gap))
                        .p(px(body_padding))
                        .pl(px(12.0))
                        .pr(crate::ui::SCROLLBAR_GUTTER)
                        .overflow_y_scrollbar()
                        // As above: the value's editor must not take a gesture that began on the metadata.
                        .scroll_bounce(true)
                        .child(column_title)
                        .child(metadata)
                        .child(value)
                        .when_some(self.detail_message(tab_id), |this, error| {
                            this.child(
                                div()
                                    .debug_selector(|| "cell-detail-error".into())
                                    .flex_shrink_0()
                                    .text_size(px(10.0))
                                    .text_color(theme::danger())
                                    .child(error),
                            )
                        })
                        .child(actions),
                )
                .into_any_element(),
            CellDetailTab::Column => self.render_cell_detail_column(state.column.as_ref()),
            CellDetailTab::Row if state.target.is_none() => {
                cell_detail_empty_state("cell-detail-empty", t!("grid.select_a_cell_in_the_grid"))
            }
            CellDetailTab::Row => self.render_cell_detail_row(tab_id, state, cx),
            CellDetailTab::Compare if !self.panel_compares.contains_key(&tab_id) => {
                cell_detail_empty_state("cell-detail-compare-empty", t!("grid.compare_select_two_cells"))
            }
            CellDetailTab::Compare => div()
                .debug_selector(|| "cell-detail-compare".into())
                .size_full()
                .flex()
                .child(self.compare_body(super::super::ddl_compare::CompareKey::Panel(tab_id), cx))
                .into_any_element(),
                    };
        let body = div().flex_1().min_h_0().child(body_content);
        // Measures the rendered panel width (layout-driven: window size, left
        // panel, resizing) once per frame in prepaint; a refresh is requested
        // only when that flips the compact-tab threshold.
        let width_cell = self.view(tab_id).cell_detail_width.clone();
        let stored_width = state.right_width;
        let width_probe = gpui::canvas(
            move |bounds, window, _| {
                let width = f32::from(bounds.size.width);
                // Before the first measurement the stored width was used.
                let previous = match width_cell.replace(width) {
                    previous if previous > 0.0 => previous,
                    _ => stored_width,
                };
                if crate::cell_detail::tabs_are_compact(previous)
                    != crate::cell_detail::tabs_are_compact(width)
                {
                    window.refresh();
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();

        div()
            .id(("cell-detail-panel", tab_id))
            .debug_selector(|| "cell-detail-panel".into())
            .h_full()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(theme::background())
            .when(!panel_is_bottom && !panel_is_popup && !panel_is_window, |this| this.border_l_1())
            .when(panel_is_bottom, |this| this.border_t_1())
            .border_color(theme::border())
            .child(width_probe)
            .child(header)
            .child(body)
            .into_any_element()
    }
}

/// Width of the left/right rails flanking the results area.
const RAIL_WIDTH: f32 = 36.0;
const ROW_TREE_HEIGHT: f32 = 24.0;
const ROW_TREE_INDENT: f32 = 14.0;
const ROW_TREE_KEY_WIDTH: f32 = 100.0;
const ROW_TREE_TYPE_WIDTH: f32 = 62.0;

/// Type badge tint: reuses the grid palette, plus `document` (Mongo/JSON
/// object) which the grid palette does not name explicitly.
fn row_tree_type_color(type_name: &str) -> gpui::Rgba {
    if type_name == "document" {
        return theme::type_object();
    }
    grid_column_type_color(type_name)
}

pub(in crate::app) fn row_tree_value_color(type_name: &str, container: bool) -> gpui::Rgba {
    if container {
        return theme::text_muted();
    }
    match type_name {
        "null" => theme::text_faint(),
        "string" => theme::success(),
        "boolean" => theme::accent(),
        _ => match row_tree_type_color(type_name) {
            color if color == theme::type_number() => theme::warning(),
            _ => theme::text(),
        },
    }
}

/// The places the Value panel's menu offers (the order the three side panels share).
const CELL_DETAIL_PLACES: [super::placement::PanelPlace; 5] = {
    use super::placement::PanelPlace;
    [PanelPlace::Right, PanelPlace::Bottom, PanelPlace::Popup, PanelPlace::Window, PanelPlace::Tab]
};

pub(in crate::app) fn panel_place_of(placement: CellDetailPlacement) -> super::placement::PanelPlace {
    use super::placement::PanelPlace;
    match placement {
        CellDetailPlacement::Right => PanelPlace::Right,
        CellDetailPlacement::Bottom => PanelPlace::Bottom,
        CellDetailPlacement::Popup => PanelPlace::Popup,
        CellDetailPlacement::Window => PanelPlace::Window,
        CellDetailPlacement::Tab => PanelPlace::Tab,
    }
}

pub(in crate::app) fn cell_detail_placement_of(place: super::placement::PanelPlace) -> CellDetailPlacement {
    use super::placement::PanelPlace;
    match place {
        PanelPlace::Right => CellDetailPlacement::Right,
        PanelPlace::Bottom => CellDetailPlacement::Bottom,
        PanelPlace::Popup => CellDetailPlacement::Popup,
        PanelPlace::Window => CellDetailPlacement::Window,
        PanelPlace::Tab => CellDetailPlacement::Tab,
    }
}

/// Ghost-style chrome button colors for the cell-detail rail and header.
/// `Button::custom` is the official themed-variant hook in gpui-component.
pub(in crate::app) fn chrome_button_variant(active: bool, cx: &gpui::App) -> ButtonCustomVariant {
    let (bg, fg) = if active {
        (theme::accent_surface(), theme::accent())
    } else {
        (gpui::rgba(0x00000000), theme::text_muted())
    };
    ButtonCustomVariant::new(cx)
        .color(bg.into())
        .foreground(fg.into())
        .hover(if active {
            theme::accent_surface().into()
        } else {
            theme::hover().into()
        })
        .active(if active {
            theme::accent_surface().into()
        } else {
            theme::selected().into()
        })
}

/// Muted, centered placeholder for a panel tab with nothing to show yet.
fn cell_detail_empty_state(selector: &'static str, message: std::borrow::Cow<'static, str>) -> AnyElement {
    div()
        .debug_selector(move || selector.into())
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .p(px(12.0))
        .text_size(px(12.0))
        .text_color(theme::text_muted())
        .child(message)
        .into_any_element()
}

/// One row of a compact properties table: fixed-width muted label + value.
fn property_row(
    label: std::borrow::Cow<'static, str>,
    label_width: f32,
    value_color: gpui::Rgba,
    value: impl Into<gpui::SharedString>,
    value_selector: Option<&'static str>,
) -> Div {
    div()
        .flex()
        .items_start()
        .gap(px(8.0))
        .min_w(px(0.0))
        .child(
            div()
                .w(px(label_width))
                .flex_shrink_0()
                .whitespace_nowrap()
                .text_size(px(11.0))
                .text_color(theme::text_muted())
                .child(label),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .whitespace_normal()
                .text_color(value_color)
                .when_some(value_selector, |this, selector| {
                    this.debug_selector(move || selector.into())
                })
                .child(value.into()),
        )
}
