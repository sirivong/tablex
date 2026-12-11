use super::super::super::*;

/// How much of the Filter / Sort lane a narrow pane keeps, from the lane's measured width: the
/// inputs always keep a usable width, so what gives way first is the expand and clear buttons,
/// then the labels and the splitter.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(in crate::app) enum MongoBarFit {
    Full,
    /// No expand or clear buttons.
    Compact,
    /// No labels, no divider and no splitter either.
    Tight,
}

impl MongoBarFit {
    /// Widths of the lane that hold both fields with all they show in that tier.
    const FULL_LANE: f32 = 380.0;
    const COMPACT_LANE: f32 = 280.0;
    /// The least an input shrinks to in any tier: a few characters of `{}` or `{"_id":1}`.
    const INPUT_MIN: f32 = 44.0;

    /// 0 (not measured yet) is the full bar.
    pub(in crate::app) fn for_lane(width: f32) -> Self {
        if width <= 0.0 || width >= Self::FULL_LANE {
            Self::Full
        } else if width >= Self::COMPACT_LANE {
            Self::Compact
        } else {
            Self::Tight
        }
    }

    fn filter_min(self) -> f32 {
        match self {
            Self::Full => 200.0,
            Self::Compact => 150.0,
            Self::Tight => 80.0,
        }
    }

    fn sort_min(self) -> f32 {
        match self {
            Self::Full => 150.0,
            Self::Compact => 100.0,
            Self::Tight => 60.0,
        }
    }
}

impl AppRoot {
    pub(in crate::app) fn render_mongo_result_toolbar(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let collection = self
            .workspace
            .tab(tab_id)
            .map(|tab| tab.collection.clone())
            .unwrap_or_default();
        let (
            view,
            pending,
            filter,
            sort,
            known_columns,
            visible_columns,
            projection_draft_columns,
            column_open,
            column_tab,
            column_search,
            find_expanded,
            sort_expanded,
            query_preview_open,
            project,
            filter_sort_ratio,
            filter_open,
            filter_count,
            filter_error,
            window_applied,
        ) = self
            .workspace
            .runtime(tab_id)
            .map(|runtime| {
                (
                    runtime.mongo.view,
                    runtime.mongo.mutations.len(),
                    runtime.mongo.filter.clone(),
                    runtime.mongo.sort.clone(),
                    runtime.mongo.known_columns.clone(),
                    runtime.mongo.visible_columns.clone(),
                    runtime.mongo.projection_draft_columns.clone(),
                    runtime.mongo.column_open,
                    runtime.mongo.column_tab,
                    runtime.mongo.column_search.clone(),
                    runtime.mongo.find_expanded,
                    runtime.mongo.sort_expanded,
                    runtime.mongo.query_preview_open,
                    runtime.mongo.project.clone(),
                    runtime.mongo.filter_sort_ratio_clamped(),
                    runtime.mongo.filter_open,
                    if runtime.mongo.applied_filter.is_some() {
                        crate::mongo_result::MongoFilterRule::count_active(&runtime.mongo.filter_rules)
                    } else {
                        0
                    },
                    runtime.mongo.filter_error.clone(),
                    runtime.mongo.window,
                )
            })
            .unwrap_or_else(|| {
                (
                    crate::mongo_result::MongoResultView::Table,
                    0,
                    "{}".into(),
                    r#"{"_id":1}"#.into(),
                    Vec::new(),
                    HashSet::new(),
                    HashSet::new(),
                    false,
                    crate::mongo_result::MongoColumnTab::Visible,
                    String::new(),
                    false,
                    false,
                    false,
                    String::new(),
                    0.5,
                    false,
                    0,
                    None,
                    Default::default(),
                )
            });
        let filter_input = self.mongo_filter_editor(tab_id, window, cx);
        let sort_input = self.mongo_sort_editor(tab_id, window, cx);
        let expanded_find_editor =
            find_expanded.then(|| self.mongo_expanded_find_editor(tab_id, window, cx));
        // Why Run cannot run, from the checks of the text (one parse per change, not per frame).
        let run_block = self.mongo_run_block(tab_id);
        let can_run = run_block.is_none();
        let (filter_text_error, sort_text_error, run_refused) = self
            .workspace
            .runtime_mut(tab_id)
            .map(|runtime| {
                if can_run {
                    runtime.mongo.run_refused = false;
                }
                (
                    runtime.mongo.filter_check.error().map(str::to_string),
                    runtime.mongo.sort_check.error().map(str::to_string),
                    runtime.mongo.run_refused,
                )
            })
            .unwrap_or_default();
        let lane_width = self.view(tab_id).mongo_lane_width.clone();
        let fit = MongoBarFit::for_lane(lane_width.get());
        // The funnel opens the filter builder, as in a SQL table's bar.
        let filter_label_button = Button::new(("mongo-filter-options", tab_id))
            .icon(
                Icon::empty()
                    .path("icons/filter.svg")
                    .size(px(12.0))
                    .when(filter_count > 0, |icon| icon.text_color(theme::accent())),
            )
            .compact()
            .ghost()
            // Grey only while the builder is open: an applied filter shows in the icon and badge.
            .selected(filter_open)
            .tooltip(t!("editor.build_filter"));
        let filter_popover = self.render_mongo_filter_popover(
            tab_id,
            filter_error,
            filter_open,
            filter_label_button,
            window,
            cx,
        );
        let filter_trigger = div()
            .debug_selector(|| "mongo-filter-label".into())
            .relative()
            .flex_shrink_0()
            .h(px(24.0))
            .flex()
            .items_center()
            .child(filter_popover)
            .when(filter_count > 0, |this| {
                this.child(
                    div()
                        .absolute()
                        .right(px(-3.0))
                        .top(px(-3.0))
                        .min_w(px(13.0))
                        .h(px(13.0))
                        .px(px(3.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(7.0))
                        // A ring in the bar's color keeps the badge off the icon's outline.
                        .border_1()
                        .border_color(theme::background())
                        .bg(theme::accent())
                        .text_size(px(8.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme::background())
                        .child(filter_count.to_string()),
                )
            });
        let query_preview_button = Button::new(("mongo-query-preview-button", tab_id))
            .compact()
            .text()
            .selected(query_preview_open)
            .child(
                div()
                    .debug_selector(|| "mongo-query-toolbar-text".into())
                    .text_size(px(11.0))
                    .line_height(px(14.0))
                    .child(t!("editor.query")),
            )
            .tooltip(t!("editor.show_generated_mongo_query"));
        let query_preview_popover = self.render_mongo_query_preview_popover(
            tab_id,
            collection,
            filter.clone(),
            sort.clone(),
            project.clone(),
            window_applied,
            query_preview_open,
            query_preview_button,
            cx,
        );
        let query_preview_control = div()
            .debug_selector(|| "mongo-query-preview".into())
            .flex()
            .flex_shrink_0()
            .h(px(24.0))
            .items_center()
            .child(query_preview_popover);
        let column_search_editor = self.mongo_column_search_editor(tab_id, window, cx);
        let column_button = Button::new(("mongo-columns", tab_id))
            .debug_selector(|| "mongo-columns-button".into())
            .icon(Icon::empty().path("icons/list-checks.svg").size(px(13.0)))
            .label(mongo_columns_button_label(&visible_columns, &known_columns))
            .xsmall()
            .compact()
            .selected(column_open)
            .disabled(known_columns.is_empty())
            .tooltip(t!("editor.columns"));
        let column_popover = self.render_mongo_column_popover(
            tab_id,
            known_columns,
            visible_columns,
            projection_draft_columns,
            column_tab,
            column_search,
            pending,
            column_open,
            column_button,
            column_search_editor,
            cx,
        );
        let column_control = div()
            .debug_selector(|| "mongo-columns".into())
            .flex()
            .flex_shrink_0()
            .h(px(24.0))
            .items_center()
            .child(column_popover);
        let find_expand_button = Button::new(("mongo-find-expand", tab_id))
            .icon(Icon::new(IconName::Maximize).size(px(12.0)))
            .compact()
            .ghost()
            .selected(find_expanded)
            .tooltip(t!("editor.expand_find_query"));
        let find_popover = self.render_mongo_find_popover(
            tab_id,
            find_expanded,
            can_run,
            expanded_find_editor,
            find_expand_button,
            cx,
        );
        let can_clear_find =
            filter_count > 0 || (!filter.trim().is_empty() && filter.trim() != "{}");
        let clear_find = Button::new(("mongo-find-clear", tab_id))
            .icon(Icon::new(IconName::Close).size(px(11.0)))
            .compact()
            .ghost()
            .tooltip(t!("editor.clear_find_query"))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.clear_mongo_filters(tab_id, false, window, cx);
            }));
        let find_control = div()
            .debug_selector(|| "mongo-find-expand".into())
            .flex()
            .flex_shrink_0()
            .h(px(24.0))
            .items_center()
            .when(can_clear_find, |this| this.child(clear_find))
            .child(find_popover);
        let expanded_sort_editor =
            sort_expanded.then(|| self.mongo_expanded_sort_editor(tab_id, window, cx));
        let sort_expand_button = Button::new(("mongo-sort-expand-button", tab_id))
            .icon(Icon::new(IconName::Maximize).size(px(12.0)))
            .compact()
            .ghost()
            .selected(sort_expanded)
            .tooltip(t!("editor.expand_sort_query"));
        let sort_popover = self.render_mongo_sort_popover(
            tab_id,
            sort_expanded,
            can_run,
            expanded_sort_editor,
            sort_expand_button,
            cx,
        );
        let can_clear_sort = !sort.trim().is_empty();
        let clear_sort = Button::new(("mongo-sort-clear", tab_id))
            .debug_selector(|| "mongo-sort-clear".into())
            .icon(Icon::new(IconName::Close).size(px(11.0)))
            .compact()
            .ghost()
            .tooltip(t!("editor.clear_sort_query"))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.clear_mongo_sort(tab_id, window, cx);
            }));
        let sort_control = div()
            .debug_selector(|| "mongo-sort-expand".into())
            .flex()
            .flex_shrink_0()
            .h(px(24.0))
            .items_center()
            .when(can_clear_sort, |this| this.child(clear_sort))
            .child(sort_popover);
        // View switch: a bordered, rounded segmented group of two
        // 20x20 buttons with 12px icons, Document (Braces) first, Table
        // (Table2) second; the active one is `selected` (accent background and icon).
        let view_button = |id: &'static str,
                           icon: &'static str,
                           selected: bool,
                           view: crate::mongo_result::MongoResultView| {
            Button::new((id, tab_id))
                .debug_selector(move || id.into())
                .icon(Icon::empty().path(icon).size(px(12.0)))
                .xsmall()
                .compact()
                .custom(super::super::detail_view::chrome_button_variant(selected, cx))
                .rounded(px(0.0))
                .w(px(20.0))
                .h(px(20.0))
                .selected(selected)
                .tooltip(match view {
                    crate::mongo_result::MongoResultView::Table => t!("mongo_view.table_view"),
                    crate::mongo_result::MongoResultView::Document => t!("mongo_view.document_view"),
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_mongo_view(tab_id, view, cx);
                }))
        };
        let view_switch = div()
            .debug_selector(|| "mongo-view-switch".into())
            .flex()
            .flex_shrink_0()
            .items_center()
            .h(px(22.0))
            .rounded(px(6.0))
            .overflow_hidden()
            .border_1()
            .border_color(theme::border())
            .child(view_button(
                "mongo-view-document",
                "icons/braces.svg",
                view == crate::mongo_result::MongoResultView::Document,
                crate::mongo_result::MongoResultView::Document,
            ))
            .child(div().w(px(1.0)).h_full().flex_shrink_0().bg(theme::border()))
            .child(view_button(
                "mongo-view-table",
                "icons/table-2.svg",
                view == crate::mongo_result::MongoResultView::Table,
                crate::mongo_result::MongoResultView::Table,
            ));
        let filter_ratio = filter_sort_ratio as f32;
        let filter_field = div()
            .debug_selector(|| "mongo-filter-field".into())
            .flex()
            .flex_grow(1.0)
            .flex_basis(gpui::relative(filter_ratio))
            .min_w(px(fit.filter_min()))
            // What does not fit is clipped here, never drawn over the sort field.
            .overflow_hidden()
            .h(px(24.0))
            .items_center()
            .gap(px(4.0))
            .child(filter_trigger)
            // Sets the buttons apart from the filter text they act on.
            .when(fit != MongoBarFit::Tight, |this| {
                this.child(
                    div()
                        .debug_selector(|| "mongo-filter-divider".into())
                        .flex_shrink_0()
                        .w(px(1.0))
                        .h(px(16.0))
                        .mx(px(2.0))
                        .bg(theme::border()),
                )
                .child(
                    div()
                        .debug_selector(|| "mongo-filter-toolbar-text".into())
                        .flex_shrink_0()
                        .px(px(4.0))
                        .text_size(px(11.0))
                        .line_height(px(14.0))
                        .text_color(theme::accent())
                        .child(t!("editor.filter")),
                )
            })
            .child(
                div()
                    .id(("mongo-filter-input-tip", tab_id))
                    .relative()
                    .flex()
                    .flex_1()
                    .min_w(px(MongoBarFit::INPUT_MIN))
                    .h(px(24.0))
                    // Why Run is off, on hover; the line under the text is the whole mark (no layout shift).
                    .when_some(filter_text_error.clone(), |this, message| {
                        this.tooltip(move |window, cx| {
                            gpui_component::tooltip::Tooltip::new(message.clone()).build(window, cx)
                        })
                    })
                    .child(
                        super::editors::single_line_keys(
                            div()
                                .debug_selector(|| "mongo-filter-input".into())
                                .relative()
                                .flex_1()
                                .min_w(px(MongoBarFit::INPUT_MIN))
                                .h(px(24.0))
                                .overflow_hidden(),
                            &filter_input,
                            tab_id,
                            AppRoot::run_mongo_find_bar,
                            cx,
                        )
                        .child(
                            super::editors::inline_editor(&filter_input, find_expanded, cx),
                        )
                        .children(super::editors::empty_hint(&filter_input, super::editors::FILTER_HINT, "mongo-filter-hint", cx)),
                    )
                    .when(filter_text_error.is_some(), |this| {
                        this.child(
                            div()
                                .debug_selector(|| "mongo-filter-error".into())
                                .absolute()
                                .bottom_0()
                                .left_0()
                                .right_0()
                                .h(px(1.0))
                                .bg(theme::danger()),
                        )
                    }),
            )
            .when(fit == MongoBarFit::Full || find_expanded, |this| this.child(find_control));
        let sort_field = div()
            .debug_selector(|| "mongo-sort-field".into())
            .flex()
            .flex_grow(1.0)
            .flex_basis(gpui::relative(1.0 - filter_ratio))
            .min_w(px(fit.sort_min()))
            .overflow_hidden()
            .h(px(24.0))
            .items_center()
            .gap(px(4.0))
            .when(fit != MongoBarFit::Tight, |this| {
                this.child(
                    div()
                        .debug_selector(|| "mongo-sort-toolbar-text".into())
                        .flex_shrink_0()
                        .px(px(4.0))
                        .text_size(px(11.0))
                        .text_color(theme::warning())
                        .child(t!("editor.sort")),
                )
            })
            .child(
                div()
                    .id(("mongo-sort-input-tip", tab_id))
                    .relative()
                    .flex()
                    .flex_1()
                    .min_w(px(MongoBarFit::INPUT_MIN))
                    .h(px(24.0))
                    // Why Run is off, on hover; the line under the text is the whole mark (no layout shift).
                    .when_some(sort_text_error.clone(), |this, message| {
                        this.tooltip(move |window, cx| {
                            gpui_component::tooltip::Tooltip::new(message.clone()).build(window, cx)
                        })
                    })
                    .child(
                        super::editors::single_line_keys(
                            div()
                                .debug_selector(|| "mongo-sort-input".into())
                                .relative()
                                .flex_1()
                                .min_w(px(MongoBarFit::INPUT_MIN))
                                .h(px(24.0))
                                .overflow_hidden(),
                            &sort_input,
                            tab_id,
                            AppRoot::run_mongo_find_bar,
                            cx,
                        )
                        .child(
                            super::editors::inline_editor(&sort_input, sort_expanded, cx),
                        )
                        .children(super::editors::empty_hint(&sort_input, super::editors::SORT_HINT, "mongo-sort-hint", cx)),
                    )
                    .when(sort_text_error.is_some(), |this| {
                        this.child(
                            div()
                                .debug_selector(|| "mongo-sort-error".into())
                                .absolute()
                                .bottom_0()
                                .left_0()
                                .right_0()
                                .h(px(1.0))
                                .bg(theme::danger()),
                        )
                    }),
            )
            .when(fit == MongoBarFit::Full || sort_expanded, |this| this.child(sort_control));
        let filter_sort_handle = div()
            .id(("mongo-filter-sort-handle-drag", tab_id))
            .debug_selector(|| "mongo-filter-sort-handle".into())
            .w(px(12.0))
            .h(px(24.0))
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .cursor_col_resize()
            .child(div().w(px(1.0)).h(px(22.0)).bg(theme::border()))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &gpui::MouseDownEvent, window, _| {
                    this.begin_filter_sort_resize(tab_id, event.position.x, window);
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(move |this, _, _, _| this.end_filter_sort_resize(tab_id)),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(move |this, _, _, _| this.end_filter_sort_resize(tab_id)),
            )
            .on_drag(tab_id, |_, _, _, cx| cx.new(|_| ColumnResizeGhost))
            .on_drag_move(
                cx.listener(move |this, event: &gpui::DragMoveEvent<u64>, _, cx| {
                    if *event.drag(cx) == tab_id && this.view(tab_id).mongo.filter_sort_drag.is_some()
                    {
                        this.update_filter_sort_resize(tab_id, event.event.position.x);
                        this.notify_tab(tab_id, cx);
                    }
                }),
            );
        let query_divider = || div().w(px(1.0)).h(px(22.0)).bg(theme::border());
        let run_button = Button::new(("mongo-run", tab_id))
            .icon(Icon::empty().path("icons/play.svg").size(px(11.0)))
            .small()
            .compact()
            .tooltip(match &run_block {
                Some(block) => block.message.clone(),
                None => t!("editor.execute_query").into_owned(),
            })
            .disabled(!can_run)
            .on_click(cx.listener(move |this, _, _, cx| this.run_tab_query_explicit(tab_id, cx)));
        // While a run is live Run is the editor's Cancel (an Enter or a click on a page still replaces the run).
        let running = self.workspace.runtime(tab_id).is_some_and(|runtime| !runtime.query.can_run());
        let run_control = div()
            .debug_selector(|| "mongo-run".into())
            .flex()
            .flex_shrink_0()
            .h(px(24.0))
            .items_center()
            .child(if running { self.render_run_split(tab_id, false, None, true, cx) } else { run_button.into_any_element() });
        let refused_message = run_block.as_ref().filter(|_| run_refused).map(|block| block.message.clone());
        let query_capsule = div()
            .id(("mongo-query-capsule", tab_id))
            .debug_selector(|| "mongo-query-capsule".into())
            .flex()
            .flex_1()
            .min_w(px(0.0))
            .h(px(30.0))
            .items_center()
            .gap(px(8.0))
            .px(px(8.0))
            .rounded(px(7.0))
            .bg(theme::background())
            .border_1()
            .border_color(if refused_message.is_some() { theme::danger() } else { theme::border() })
            .when_some(refused_message, |this, message| {
                this.tooltip(move |window, cx| {
                    gpui_component::tooltip::Tooltip::new(message.clone()).build(window, cx)
                })
            })
            .child(query_preview_control)
            // Filter and sort shrink and clip inside their own lane, so a
            // narrow pane never pushes Run out of the capsule.
            .child(
                div()
                    .debug_selector(|| "mongo-query-fields".into())
                    .relative()
                    .flex()
                    .flex_1()
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .items_center()
                    .gap(px(8.0))
                    .child(filter_field)
                    .when(fit != MongoBarFit::Tight, |this| this.child(filter_sort_handle))
                    .child(sort_field)
                    // Measures the lane; a refresh is requested only when that changes the tier.
                    .child(
                        gpui::canvas(
                            move |bounds, window, _| {
                                let width = f32::from(bounds.size.width);
                                let previous = lane_width.replace(width);
                                if MongoBarFit::for_lane(previous) != MongoBarFit::for_lane(width) {
                                    window.refresh();
                                }
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .size_full(),
                    ),
            )
            .child(query_divider().flex_shrink_0())
            .child(run_control);
        let toolbar = div()
            .debug_selector(|| "mongo-result-toolbar".into())
            .h(px(theme::RESULT_TOOLBAR_HEIGHT))
            .relative()
            .flex()
            .items_center()
            .gap(px(8.0))
            .px(px(8.0))
            .flex_shrink_0()
            .bg(theme::chrome())
            .border_b_1()
            .border_color(theme::border())
            .child(view_switch)
            .child(query_capsule)
            .child(div().flex_shrink_0().child(column_control));
        toolbar.into_any_element()
    }
}

/// What keeps a Mongo collection tab from running its query.
pub(in crate::app) struct RunBlock {
    /// Said on Run's tooltip and, when Enter is pressed, in the bar.
    pub message: String,
    /// The FILTER or SORT text does not parse: pressing Enter also puts the message in the Error Log.
    pub in_text: bool,
}

impl AppRoot {
    /// The fields the filter builder offers: the columns known from the results so far, as the Columns list
    /// has them (the grid itself is empty while a run replaces its page); the grid's own before any are known.
    pub(in crate::app) fn mongo_filter_fields(&self, tab_id: u64) -> Vec<String> {
        if let Some(runtime) = self.workspace.runtime(tab_id).filter(|runtime| !runtime.mongo.known_columns.is_empty()) {
            return runtime.mongo.known_columns.clone();
        }
        let grid = self.grid(tab_id);
        (0..grid.column_count())
            .filter_map(|column| grid.column_name(column).map(str::to_string))
            .collect()
    }

    /// Why `tab_id`'s query cannot run now; `None` when it can. Checks the FILTER and SORT text only
    /// when it changed.
    pub(in crate::app) fn mongo_run_block(&mut self, tab_id: u64) -> Option<RunBlock> {
        let runtime = self.workspace.runtime_mut(tab_id)?;
        runtime.mongo.refresh_text_checks(&t!("editor.filter"), &t!("editor.sort"));
        let mongo = &runtime.mongo;
        let pending = mongo.mutations.len();
        let (message, in_text) = if mongo.commit_status == crate::mongo_result::MongoCommitStatus::Running {
            (t!("mongo_view.run_blocked_saving").into_owned(), false)
        } else if pending > 0 {
            (
                t!("mongo_view.run_blocked_staged", count = pending, s = crate::i18n::inflect(pending, "", "s"))
                    .into_owned(),
                false,
            )
        } else if let Some(error) = mongo.filter_check.error().or_else(|| mongo.sort_check.error()) {
            (error.to_string(), true)
        } else if let Some(error) = &mongo.filter_error {
            (error.clone(), false)
        } else {
            return None;
        };
        Some(RunBlock { message, in_text })
    }

    /// Enter in FILTER or SORT: runs the query, or says in the bar why it cannot. An invalid text is
    /// also an Error Log entry, as a run the server refused would be.
    pub(in crate::app) fn run_mongo_find_bar(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(block) = self.mongo_run_block(tab_id) else {
            if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
                runtime.mongo.run_refused = false;
            }
            self.run_tab_query(tab_id, cx);
            return;
        };
        if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
            runtime.mongo.run_refused = true;
        }
        if block.in_text {
            self.report_query_failure(tab_id, &block.message);
        }
        self.notify_tab(tab_id, cx);
    }
}
