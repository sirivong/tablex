//! Rendering of the Aggregate tab: header, Text editor + output preview,
//! stage cards, Options popover and the Run output area.
//!
//! Controls are the official ones: `Editor` / `EditorState` for pipeline
//! text, `Select` for the stage operator, `Switch`, `ButtonGroup`,
//! `DropdownButton`, `Popover` and `Dialog`. Output previews are virtualized
//! `uniform_list`s over pre-flattened rows; nothing here parses, formats or
//! flattens per frame.
use super::stage_output::{self, StageControls, StagePlace};
use gpui_component::InteractiveElementExt as _;
use super::*;
use crate::mongo_result::MongoTreeRow;
use gpui_component::button::ButtonGroup;
use gpui_component::menu::PopupMenu;
use gpui_component::select::Select;

/// Passes of the editor, of its stage cards and of the tree rows they built (test builds only; the aggregate
/// benchmark reads them).
#[cfg(test)]
pub(in crate::app) mod passes {
    use std::sync::atomic::AtomicU64;
    pub static EDITOR: AtomicU64 = AtomicU64::new(0);
    pub static CARDS: AtomicU64 = AtomicU64::new(0);
    pub static TREE_ROWS: AtomicU64 = AtomicU64::new(0);
    /// Nanoseconds spent building the editor's elements, and in the edit tail (`aggregate_edited`).
    pub static EDITOR_NS: AtomicU64 = AtomicU64::new(0);
    pub static EDIT_NS: AtomicU64 = AtomicU64::new(0);
    /// Nanoseconds spent building the elements of the window root and of the pane views.
    pub static ROOT_NS: AtomicU64 = AtomicU64::new(0);
    pub static PANE_NS: AtomicU64 = AtomicU64::new(0);

    /// Bytes handed out while the editor's elements were built.
    pub static EDITOR_BYTES: AtomicU64 = AtomicU64::new(0);

    /// Adds the time (and the bytes allocated) between its creation and its drop to a counter.
    pub struct Timed(&'static AtomicU64, Option<&'static AtomicU64>, std::time::Instant, u64);

    pub fn time(counter: &'static AtomicU64) -> Timed {
        Timed(counter, None, std::time::Instant::now(), 0)
    }

    pub fn time_alloc(counter: &'static AtomicU64, bytes: &'static AtomicU64) -> Timed {
        Timed(counter, Some(bytes), std::time::Instant::now(), crate::grid_bench::allocation_bytes())
    }

    impl Drop for Timed {
        fn drop(&mut self) {
            use std::sync::atomic::Ordering::Relaxed;
            self.0.fetch_add(self.2.elapsed().as_nanos() as u64, Relaxed);
            if let Some(bytes) = self.1 {
                bytes.fetch_add(crate::grid_bench::allocation_bytes() - self.3, Relaxed);
            }
        }
    }
}

#[cfg(test)]
fn count_pass(counter: &std::sync::atomic::AtomicU64, by: u64) {
    counter.fetch_add(by, std::sync::atomic::Ordering::Relaxed);
}

/// What one stage card needs of its stage.
struct StageView {
    id: u64,
    operator: String,
    enabled: bool,
}

/// The width of the stage list from which a card puts its editor (45 %) beside its output; narrower, above it.
pub(in crate::app) const SIDE_BY_SIDE_WIDTH: f32 = 1100.0;
/// Height of a card's editor and output side by side: the documents scroll inside it.
const CARD_BODY_HEIGHT: f32 = 240.0;

/// Which documents a sample shows: what a stage gives, or what it receives (the previous enabled stage's output, as
/// `(id, operator)`, or the collection's own when it is the first).
pub(super) enum SampleOf {
    Output { operator: String },
    Input { previous: Option<(u64, String)> },
}

/// How the result of a Run is shown (the Mongo result's own view modes, see `set_aggregate_result_view`).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(in crate::app) enum AggregateResultView {
    /// The list of documents with the selected one as a tree.
    #[default]
    List,
    /// The selected document as JSON.
    Json,
    Table,
}

/// Drag payload of a stage card's grip (also its ghost).
#[derive(Clone)]
struct StageDrag {
    tab_id: u64,
    stage_id: u64,
    label: gpui::SharedString,
}

impl Render for StageDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(px(8.0))
            .h(px(24.0))
            .flex()
            .items_center()
            .rounded(px(4.0))
            .border_1()
            .border_color(theme::accent())
            .bg(theme::surface())
            .text_size(px(11.0))
            .text_color(theme::text())
            .child(self.label.clone())
    }
}

/// How much of the header a narrow pane keeps, from the header's measured width. The right group (Preview,
/// mode, Explain, Options, Run) never shrinks, so Run stays reachable at any width; what gives way is the
/// left group, then the labels of the right one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(in crate::app) enum AggHeaderFit {
    Full,
    /// Create New, Export Data and Export Code move into a "..." menu.
    Compact,
    /// Also no labels on Preview, Explain and Options (icons with tooltips).
    Tight,
}

impl AggHeaderFit {
    /// Widths of the header that hold the controls of that tier (the left group keeps the title a little room).
    const FULL_WIDTH: f32 = 960.0;
    const COMPACT_WIDTH: f32 = 640.0;

    /// 0 (not measured yet) is the full header.
    pub(in crate::app) fn for_width(width: f32) -> Self {
        if width <= 0.0 || width >= Self::FULL_WIDTH {
            Self::Full
        } else if width >= Self::COMPACT_WIDTH {
            Self::Compact
        } else {
            Self::Tight
        }
    }
}

fn menu_entry(
    selector: &'static str,
    label: &'static str,
    on_click: impl Fn(&mut Window, &mut gpui::App) + 'static,
) -> PopupMenuItem {
    PopupMenuItem::element(move |_, _| {
        div()
            .id(selector)
            .debug_selector(move || selector.to_string())
            .child(label)
    })
    .on_click(move |_, window, app| on_click(window, app))
}

/// The "..." menu of a stage: add before / after, duplicate, disable / enable, then delete (in the danger colour, after a
/// separator), with the icons and the entry style of the sidebar's menus.
pub(in crate::app) fn stage_menu(
    menu: PopupMenu,
    root: gpui::WeakEntity<AppRoot>,
    tab_id: u64,
    stage_id: u64,
    enabled: bool,
) -> PopupMenu {
    use super::super::mongo_admin_view::{entry_item, glyph, Entry};
    use super::super::navigator_ui::SidebarGlyph;
    let (before, after, duplicate, toggle, delete) = (root.clone(), root.clone(), root.clone(), root.clone(), root);
    let plain = |selector, label: std::borrow::Cow<'static, str>, icon| Entry { selector, label, icon, disabled: None, destructive: false };
    menu.item(entry_item(
        plain("agg-stage-menu-before", t!("aggregate.menu_add_before"), Icon::empty().path("icons/plus.svg").size(px(12.0))),
        move |window, app| {
            let _ = before.update(app, |this, cx| this.aggregate_add_stage_before(tab_id, stage_id, window, cx));
        },
    ))
    .item(entry_item(
        plain("agg-stage-menu-after", t!("aggregate.menu_add_after"), Icon::empty().path("icons/plus.svg").size(px(12.0))),
        move |window, app| {
            let _ = after.update(app, |this, cx| this.aggregate_add_stage(tab_id, Some(stage_id), window, cx));
        },
    ))
    .item(entry_item(
        plain("agg-stage-menu-duplicate", t!("aggregate.menu_duplicate"), glyph(SidebarGlyph::CopyPlus)),
        move |window, app| {
            let _ = duplicate.update(app, |this, cx| this.aggregate_duplicate_stage(tab_id, stage_id, window, cx));
        },
    ))
    .item(entry_item(
        plain(
            "agg-stage-menu-toggle",
            if enabled { t!("aggregate.menu_disable") } else { t!("aggregate.menu_enable") },
            Icon::empty().path(if enabled { "icons/eye-off.svg" } else { "icons/eye.svg" }).size(px(12.0)),
        ),
        move |window, app| {
            let _ = toggle.update(app, |this, cx| this.aggregate_toggle_stage(tab_id, stage_id, window, cx));
        },
    ))
    .separator()
    .item(entry_item(
        Entry {
            selector: "agg-stage-menu-delete",
            label: t!("aggregate.menu_delete"),
            icon: glyph(SidebarGlyph::Trash),
            disabled: None,
            destructive: true,
        },
        move |window, app| {
            let _ = delete.update(app, |this, cx| this.aggregate_delete_stage(tab_id, stage_id, window, cx));
        },
    ))
}

/// Said with a preview whose input limit may have left documents out.
fn input_limit_notice(limit: u64) -> gpui::Div {
    let limit = crate::app::data_import::view::grouped(limit);
    muted(t!("aggregate.preview_limited", limit = limit).into_owned()).text_color(theme::warning())
}

pub(super) fn muted(text: impl Into<gpui::SharedString>) -> gpui::Div {
    div()
        .text_size(px(11.0))
        .text_color(theme::text_muted())
        .child(text.into())
}

impl AppRoot {
    /// The editor part of an Aggregate tab: header and Text / Stages body. Its output is the tab's
    /// result view (`render_aggregate_output`), placed by `results::placement`.
    pub(in crate::app) fn render_aggregate_editor(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.aggregate_draft(tab_id).is_none() {
            return div().into_any_element();
        }
        #[cfg(test)]
        count_pass(&passes::EDITOR, 1);
        #[cfg(test)]
        let _timed = passes::time_alloc(&passes::EDITOR_NS, &passes::EDITOR_BYTES);
        self.ensure_aggregate_derived(tab_id);
        self.start_aggregate_tab(tab_id, cx);
        self.sync_aggregate_preview(tab_id, cx);
        let header = self.render_aggregate_header(tab_id, window, cx);
        let draft_mode = self.aggregate_draft(tab_id).map(|draft| draft.mode);
        let body = match draft_mode {
            Some(EditorMode::Stages) => self.render_aggregate_stages(tab_id, window, cx),
            _ => self.render_aggregate_text(tab_id, window, cx),
        };
        // In Stages mode every card holds a sample: one banner says why none of them answers. Results shown
        // beside the editor say it already.
        let said_beside = self.results_place(tab_id).is_beside() && !self.results_hidden(tab_id) && self.aggregate_ran(tab_id);
        let offline = self
            .aggregate_draft(tab_id)
            .is_some_and(|draft| draft.mode == EditorMode::Stages && draft.preview && !said_beside)
            .then(|| self.aggregate_preview_offline(tab_id))
            .flatten()
            .map(|(connection, state)| self.render_result_connection_banner(tab_id, &connection, state, cx));
        div()
            .debug_selector(|| "agg-tab".into())
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .bg(theme::background())
            .child(header)
            .children(offline)
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }

    /// Whether the tab has anything to show below its pipeline: the first run opens the output.
    pub(in crate::app) fn aggregate_ran(&self, tab_id: u64) -> bool {
        self.workspace
            .runtime(tab_id)
            .is_some_and(|runtime| !matches!(runtime.query.status(), crate::query::QueryStatus::Idle))
    }

    // ---- header -------------------------------------------------------------------

    fn render_aggregate_header(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some((title, dirty, preview_on, mode_now, allow_disk_use)) =
            self.aggregate_draft(tab_id).map(|draft| {
                (
                    draft.title().to_string(),
                    draft.dirty,
                    draft.preview,
                    draft.mode,
                    draft.options.allow_disk_use,
                )
            })
        else {
            return div().into_any_element();
        };
        let running = self
            .workspace
            .runtime(tab_id)
            .is_some_and(|runtime| !runtime.query.can_run());
        let notice = self
            .aggregate_ui
            .tab(tab_id)
            .and_then(|ui| ui.notice.clone());
        let root = cx.entity().downgrade();

        let header_width = self
            .aggregate_ui
            .tab(tab_id)
            .map(|ui| ui.header_width.clone())
            .unwrap_or_default();
        let fit = AggHeaderFit::for_width(header_width.get());
        // The title gives way first: cut with an ellipsis, never over the buttons.
        let name = div()
            .debug_selector(|| "agg-name".into())
            .flex()
            .items_center()
            .gap(px(6.0))
            .min_w(px(0.0))
            .overflow_hidden()
            .child(
                div()
                    .min_w(px(0.0))
                    .truncate()
                    .text_size(px(13.0))
                    .text_color(theme::text())
                    .child(title),
            )
            .when(dirty, |this| {
                this.child(
                    div()
                        .debug_selector(|| "agg-dirty".into())
                        .flex_shrink_0()
                        .whitespace_nowrap()
                        .text_size(px(10.0))
                        .text_color(theme::text_muted())
                        .child(t!("aggregate.unsaved")),
                )
            });

        let save_root = root.clone();
        let save = gpui_component::button::DropdownButton::new(("agg-save-group", tab_id))
            .small()
            .button(
                Button::new(("agg-save-action", tab_id))
                    .small()
                    .debug_selector(|| "agg-save".into())
                    .label(t!("aggregate.save"))
                    .compact()
                    .ghost()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.save_aggregate(tab_id, window, cx);
                    })),
            )
            .ghost()
            .dropdown_menu(move |menu, _, _| {
                let save = save_root.clone();
                let save_as = save_root.clone();
                let create_view = save_root.clone();
                menu.item(menu_entry("agg-menu-save", tstatic!("aggregate.save"), move |window, app| {
                    let _ = save.update(app, |this, cx| this.save_aggregate(tab_id, window, cx));
                }))
                .item(menu_entry(
                    "agg-menu-save-as",
                    tstatic!("aggregate.save_as"),
                    move |window, app| {
                        let _ = save_as.update(app, |this, cx| {
                            this.open_aggregate_save_dialog(tab_id, true, window, cx)
                        });
                    },
                ))
                .item(menu_entry(
                    "agg-menu-create-view",
                    tstatic!("aggregate.create_view"),
                    move |window, app| {
                        let _ = create_view.update(app, |this, cx| {
                            this.open_aggregate_view_dialog(tab_id, window, cx)
                        });
                    },
                ))
            });

        let create_new = Button::new(("agg-create-new", tab_id))
            .small()
            .debug_selector(|| "agg-create-new".into())
            .label(t!("aggregate.create_new"))
            .compact()
            .ghost()
            .on_click(cx.listener(move |this, _, _, cx| this.create_new_aggregate(tab_id, cx)));

        let export_root = root.clone();
        let export_data = Button::new(("agg-export-data", tab_id))
            .small()
            .debug_selector(|| "agg-export-data".into())
            .label(t!("aggregate.export_data"))
            .dropdown_caret(true)
            .compact()
            .ghost()
            .dropdown_menu(move |menu, _, _| {
                [("agg-export-csv", "CSV", "csv"), ("agg-export-json", "JSON", "json"), ("agg-export-xlsx", "XLSX", "xlsx")]
                    .into_iter()
                    .fold(menu, |menu, (selector, label, format)| {
                        let root = export_root.clone();
                        menu.item(menu_entry(selector, label, move |window, app| {
                            let _ = root.update(app, |this, cx| {
                                this.export_aggregate_data(tab_id, format, window, cx)
                            });
                        }))
                    })
            });

        let export_code = Button::new(("agg-export-code", tab_id))
            .small()
            .debug_selector(|| "agg-export-code".into())
            .label(t!("aggregate.export_code"))
            .compact()
            .ghost()
            .on_click(cx.listener(move |this, _, _, cx| this.export_aggregate_code(tab_id, cx)));

        let preview_toggle = div()
            .id(("agg-preview-toggle", tab_id))
            .debug_selector(|| "agg-preview-toggle".into())
            .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new(ts!("aggregate.preview")).build(window, cx))
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(6.0))
            .when(fit != AggHeaderFit::Tight, |this| this.child(muted(t!("aggregate.preview"))))
            .child(
                Switch::new(("agg-preview-switch", tab_id))
                    .small()
                    .checked(preview_on)
                    .accessibility_label(t!("aggregate.preview"))
                    .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                        this.set_aggregate_preview_enabled(tab_id, *checked, cx);
                    })),
            );

        let modes: [(EditorMode, &str, &str); 2] = [
            (EditorMode::Stages, "stages", tstatic!("aggregate.stages")),
            (EditorMode::Text, "text", tstatic!("aggregate.text")),
        ];
        let mode_root = root.clone();
        let mode = div().debug_selector(|| "agg-mode".into()).child(
            ButtonGroup::new(("agg-mode-group", tab_id))
                .outline()
                .compact()
                .with_size(Size::XSmall)
                .children(modes.iter().enumerate().map(|(index, (option, slug, label))| {
                    Button::new(("agg-mode-option", index))
                        .debug_selector({
                            let slug = *slug;
                            move || format!("agg-mode-{slug}")
                        })
                        .label(*label)
                        .selected(mode_now == *option)
                }))
                .on_click(move |selected, window, app| {
                    if let Some((option, _, _)) = selected.first().and_then(|index| modes.get(*index)) {
                        let option = *option;
                        let _ = mode_root.update(app, |this, cx| {
                            this.set_aggregate_mode(tab_id, option, window, cx);
                        });
                    }
                }),
        );

        let explain_root = root.clone();
        let explain = gpui_component::button::DropdownButton::new(("agg-explain-group", tab_id))
            .small()
            .button(
                Button::new(("agg-explain-action", tab_id))
                    .small()
                    .debug_selector(|| "agg-explain".into())
                    .when(fit == AggHeaderFit::Tight, |button| {
                        button.icon(Icon::empty().path("icons/search.svg").size(px(12.0))).tooltip(t!("aggregate.explain"))
                    })
                    .when(fit != AggHeaderFit::Tight, |button| button.label(t!("aggregate.explain")))
                    .compact()
                    .ghost()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.explain_aggregate(
                            tab_id,
                            engine::ExplainVerbosity::QueryPlanner,
                            window,
                            cx,
                        );
                    })),
            )
            .ghost()
            .dropdown_menu(move |menu, _, _| {
                [
                    ("agg-explain-planner", tstatic!("aggregate.explain_planner"), engine::ExplainVerbosity::QueryPlanner),
                    ("agg-explain-stats", tstatic!("aggregate.explain_stats"), engine::ExplainVerbosity::ExecutionStats),
                    ("agg-explain-all", tstatic!("aggregate.explain_all"), engine::ExplainVerbosity::AllPlansExecution),
                ]
                .into_iter()
                .fold(menu, |menu, (selector, label, verbosity)| {
                    let root = explain_root.clone();
                    menu.item(menu_entry(selector, label, move |window, app| {
                        let _ = root.update(app, |this, cx| {
                            this.explain_aggregate(tab_id, verbosity, window, cx)
                        });
                    }))
                })
            });

        let options = self.render_aggregate_options(tab_id, allow_disk_use, fit, window, cx);

        let run = Button::new(("agg-run", tab_id))
            .small()
            .debug_selector(|| "agg-run".into())
            .icon(Icon::empty().path("icons/play.svg").size(px(12.0)))
            .label(if running { t!("aggregate.cancel") } else { t!("aggregate.run") })
            .compact()
            .primary()
            .on_click(cx.listener(move |this, _, window, cx| {
                if this
                    .workspace
                    .runtime(tab_id)
                    .is_some_and(|runtime| !runtime.query.can_run())
                {
                    this.cancel_tab_query(tab_id, cx);
                    cx.notify();
                } else {
                    this.run_aggregate(tab_id, window, cx);
                }
            }));

        // "..." takes the left group's secondary controls when the pane is short.
        let more = (fit != AggHeaderFit::Full).then(|| {
            let more_root = root.clone();
            Button::new(("agg-more", tab_id))
                .small()
                .debug_selector(|| "agg-more".into())
                .icon(Icon::new(IconName::Ellipsis).size(px(12.0)))
                .compact()
                .ghost()
                .tooltip(t!("aggregate.more"))
                .dropdown_menu(move |menu, window, cx| {
                    let create = more_root.clone();
                    let code = more_root.clone();
                    let data = more_root.clone();
                    menu.item(menu_entry("agg-create-new", tstatic!("aggregate.create_new"), move |_, app| {
                        let _ = create.update(app, |this, cx| this.create_new_aggregate(tab_id, cx));
                    }))
                    .submenu(t!("aggregate.export_data"), window, cx, move |submenu, _, _| {
                        [("agg-export-csv", "CSV", "csv"), ("agg-export-json", "JSON", "json"), ("agg-export-xlsx", "XLSX", "xlsx")]
                            .into_iter()
                            .fold(submenu, |submenu, (selector, label, format)| {
                                let root = data.clone();
                                submenu.item(menu_entry(selector, label, move |window, app| {
                                    let _ = root.update(app, |this, cx| this.export_aggregate_data(tab_id, format, window, cx));
                                }))
                            })
                    })
                    .item(menu_entry("agg-export-code", tstatic!("aggregate.export_code"), move |_, app| {
                        let _ = code.update(app, |this, cx| this.export_aggregate_code(tab_id, cx));
                    }))
                })
        });
        let header_probe = gpui::canvas(
            move |bounds, window, _| {
                let width = f32::from(bounds.size.width);
                let previous = header_width.replace(width);
                if AggHeaderFit::for_width(previous) != AggHeaderFit::for_width(width) {
                    // A refresh asked for while drawing does nothing: the next frame takes it.
                    window.on_next_frame(|window, _| window.refresh());
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();

        div()
            .debug_selector(|| "agg-header".into())
            .flex()
            .flex_col()
            .flex_shrink_0()
            .bg(theme::chrome())
            .border_b_1()
            .border_color(theme::border())
            .child(
                div()
                    .relative()
                    .h(px(36.0))
                    .px(px(10.0))
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(header_probe)
                    // The left group clips inside its own lane; the right one keeps its width, so Run is
                    // never pushed out of the pane.
                    .child(
                        div()
                            .debug_selector(|| "agg-header-left".into())
                            .flex()
                            .flex_1()
                            .min_w(px(0.0))
                            .overflow_hidden()
                            .items_center()
                            .gap(px(6.0))
                            .child(name)
                            .child(div().debug_selector(|| "agg-save-dropdown".into()).flex_shrink_0().child(save))
                            .when(fit == AggHeaderFit::Full, |this| {
                                this.child(div().flex_shrink_0().child(create_new))
                                    .child(div().flex_shrink_0().child(export_data))
                                    .child(div().flex_shrink_0().child(export_code))
                            })
                            .children(more.map(|more| div().flex_shrink_0().child(more))),
                    )
                    .child(
                        div()
                            .debug_selector(|| "agg-header-right".into())
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap(px(6.0))
                            .child(preview_toggle)
                            .child(mode)
                            .child(div().debug_selector(|| "agg-explain-dropdown".into()).child(explain))
                            .child(options)
                            .child(run),
                    ),
            )
            .when_some(notice, |this, notice| {
                this.child(
                    div()
                        .debug_selector(|| "agg-notice".into())
                        .px(px(12.0))
                        .pb(px(6.0))
                        .child(muted(notice)),
                )
            })
            .into_any_element()
    }

    /// A new, empty pipeline on the collection of this tab.
    fn create_new_aggregate(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some((connection, database, collection)) = self
            .workspace
            .tab(tab_id)
            .map(|tab| (tab.connection_id.clone(), tab.database.clone(), tab.collection.clone()))
        else {
            return;
        };
        self.open_aggregate_tab(&connection, &database, &collection, AggregateDraft::new(), cx);
    }

    // ---- options ------------------------------------------------------------------

    fn render_aggregate_options(
        &mut self,
        tab_id: u64,
        allow_disk_use: bool,
        fit: AggHeaderFit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let open = self
            .aggregate_ui
            .tab(tab_id)
            .is_some_and(|ui| ui.options_open);
        let trigger = Button::new(("agg-options", tab_id))
            .small()
            .debug_selector(|| "agg-options".into())
            .when(fit == AggHeaderFit::Tight, |button| {
                button.icon(Icon::empty().path("icons/sliders-horizontal.svg").size(px(12.0))).tooltip(t!("aggregate.options"))
            })
            .when(fit != AggHeaderFit::Tight, |button| button.label(t!("aggregate.options")))
            .compact()
            .ghost()
            .selected(open);
        let root = cx.entity().downgrade();
        let popover = Popover::new(("agg-options-popover", tab_id))
            .trigger(trigger)
            .open(open)
            .p(px(0.0))
            .bg(theme::surface())
            .on_open_change(move |open, _, app| {
                let open = *open;
                let _ = root.update(app, |this, cx| {
                    this.aggregate_ui.tab_mut(tab_id).options_open = open;
                    cx.notify();
                });
            });
        if !open {
            return popover.into_any_element();
        }
        let inputs = self.aggregate_option_inputs(tab_id, window, cx);
        let error = self
            .aggregate_ui
            .tab(tab_id)
            .and_then(|ui| ui.options_error.clone());
        let labelled = |label: &'static str, selector: &'static str, input: &gpui::Entity<InputState>| {
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(div().w(px(110.0)).child(muted(label)))
                .child(
                    div()
                        .flex_1()
                        .debug_selector(move || selector.to_string())
                        .child(Input::new(input).appearance(true).with_size(Size::Small)),
                )
        };
        popover
            .child(
                div()
                    .debug_selector(|| "agg-options-panel".into())
                    .w(px(420.0))
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .p(px(12.0))
                    .child(div().text_size(px(13.0)).child(t!("aggregate.options_title")))
                    .child(labelled(tstatic!("aggregate.sample_size"), "agg-opt-sample", &inputs.0))
                    .child(labelled(tstatic!("aggregate.max_time"), "agg-opt-maxtime", &inputs.1))
                    .child(labelled(tstatic!("aggregate.input_limit"), "agg-opt-input-limit", &inputs.3))
                    .child(labelled(tstatic!("aggregate.collation"), "agg-opt-collation", &inputs.2))
                    .child(
                        div()
                            .debug_selector(|| "agg-opt-disk".into())
                            .child(
                                Checkbox::new(("agg-opt-disk-box", tab_id))
                                    .label(ts!("aggregate.allow_disk"))
                                    .checked(allow_disk_use)
                                    .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                        this.set_aggregate_disk_use(tab_id, *checked, cx);
                                    })),
                            ),
                    )
                    .child(muted(t!("aggregate.options_note")))
                    .when_some(error, |this, error| {
                        this.child(
                            div()
                                .debug_selector(|| "agg-opt-error".into())
                                .text_size(px(11.0))
                                .text_color(theme::danger())
                                .child(error),
                        )
                    }),
            )
            .into_any_element()
    }

    fn aggregate_option_inputs(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (
        gpui::Entity<InputState>,
        gpui::Entity<InputState>,
        gpui::Entity<InputState>,
        gpui::Entity<InputState>,
    ) {
        if let Some(inputs) = self
            .aggregate_ui
            .tab(tab_id)
            .and_then(|ui| ui.option_inputs.as_ref())
        {
            return (
                inputs.sample.clone(),
                inputs.max_time.clone(),
                inputs.collation.clone(),
                inputs.input_limit.clone(),
            );
        }
        // Created once (the popover opened for the first time): read the
        // options by reference, no copy of the draft.
        let (sample_text, max_time_text, collation_text, input_limit_text) = self
            .aggregate_draft(tab_id)
            .map(|draft| {
                (
                    draft.options.sample_size.to_string(),
                    draft.options.max_time_ms.to_string(),
                    draft.options.collation.clone(),
                    draft.options.preview_input_limit.to_string(),
                )
            })
            .unwrap_or_default();
        let sample = cx.new(|cx| InputState::new(window, cx).default_value(sample_text));
        let max_time = cx.new(|cx| InputState::new(window, cx).default_value(max_time_text));
        let collation = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("{ locale: \"en\", strength: 2 }")
                .default_value(collation_text)
        });
        let input_limit = cx.new(|cx| InputState::new(window, cx).default_value(input_limit_text));
        let mut subscriptions = Vec::new();
        for (input, field) in [(&sample, 0u8), (&max_time, 1), (&collation, 2), (&input_limit, 3)] {
            subscriptions.push(cx.subscribe_in(
                input,
                window,
                move |this: &mut Self,
                      input: &gpui::Entity<InputState>,
                      event: &InputEvent,
                      _: &mut Window,
                      cx: &mut Context<Self>| {
                    if matches!(event, InputEvent::Change) {
                        let text = input.read(cx).value().to_string();
                        this.on_aggregate_option_edit(tab_id, field, text, cx);
                    }
                },
            ));
        }
        self.aggregate_ui.tab_mut(tab_id).option_inputs = Some(OptionInputs {
            sample: sample.clone(),
            max_time: max_time.clone(),
            collation: collation.clone(),
            input_limit: input_limit.clone(),
            _subscriptions: subscriptions,
        });
        (sample, max_time, collation, input_limit)
    }

    fn on_aggregate_option_edit(&mut self, tab_id: u64, field: u8, text: String, cx: &mut Context<Self>) {
        let Some(draft) = self.aggregate_draft_mut(tab_id) else {
            return;
        };
        let mut error = None;
        match field {
            0 => match text.trim().parse::<u64>() {
                Ok(value) => draft.options.sample_size = value,
                Err(_) => error = Some(t!("aggregate.err_sample").into_owned()),
            },
            1 => match text.trim() {
                "" => draft.options.max_time_ms = 0,
                other => match other.parse::<u64>() {
                    Ok(value) => draft.options.max_time_ms = value,
                    Err(_) => error = Some(t!("aggregate.err_max_time").into_owned()),
                },
            },
            2 => draft.options.collation = text,
            _ => match text.trim() {
                "" => draft.options.preview_input_limit = 0,
                other => match other.parse::<u64>() {
                    Ok(value) => draft.options.preview_input_limit = value,
                    Err(_) => error = Some(t!("aggregate.err_input_limit").into_owned()),
                },
            },
        }
        draft.touch();
        if error.is_none() {
            error = draft.options.validate().err();
        }
        self.aggregate_ui.tab_mut(tab_id).options_error = error;
        self.aggregate_edited(tab_id, cx);
    }

    fn set_aggregate_disk_use(&mut self, tab_id: u64, enabled: bool, cx: &mut Context<Self>) {
        let Some(draft) = self.aggregate_draft_mut(tab_id) else {
            return;
        };
        draft.options.allow_disk_use = enabled;
        draft.touch();
        self.aggregate_edited(tab_id, cx);
    }

    // ---- text mode ------------------------------------------------------------------

    fn render_aggregate_text(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(preview_on) = self.aggregate_draft(tab_id).map(|draft| draft.preview) else {
            return div().into_any_element();
        };
        let editor = self.aggregate_text_editor(tab_id, window, cx);
        // Cached per draft revision: rendering never parses the pipeline.
        let (error, disabled) = self
            .aggregate_derived(tab_id)
            .map(|derived| {
                (
                    derived.check.text_error.as_ref().map(ToString::to_string),
                    derived.disabled_count,
                )
            })
            .unwrap_or_default();
        let left = div()
            .debug_selector(|| "agg-text-pane".into())
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .child(
                div()
                    .h(px(28.0))
                    .px(px(10.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .border_b_1()
                    .border_color(theme::border())
                    .child(muted(t!("aggregate.pipeline")).flex_1())
                    .child(
                        Button::new(("agg-format", tab_id))
                            .with_size(Size::XSmall)
                            .debug_selector(|| "agg-format".into())
                            .icon(Icon::empty().path("icons/wand-sparkles.svg").size(px(12.0)))
                            .label(t!("aggregate.format"))
                            .compact()
                            .ghost()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.format_aggregate_text(tab_id, window, cx);
                            })),
                    ),
            )
            .child(
                div()
                    .debug_selector(|| "agg-text-editor".into())
                    .bg(crate::app::editor_status::editor_background(cx))
                    .flex_1()
                    .min_h_0()
                    .font_family("Menlo")
                    .text_size(px(12.0))
                    .child(Editor::new(&editor).appearance(false).bordered(false).h_full()),
            )
            .child(self.render_editor_status(
                tab_id,
                &editor,
                crate::app::editor_status::EditorLanguage::Aggregation,
                false,
                cx,
            ))
            .when(disabled > 0, |this| {
                this.child(
                    div()
                        .debug_selector(|| "agg-disabled-notice".into())
                        .px(px(10.0))
                        .py(px(4.0))
                        .border_t_1()
                        .border_color(theme::border())
                        .child(muted(format!(
                            "{disabled} disabled stage{} hidden. Switch to Stages to re-enable.",
                            if disabled == 1 { "" } else { "s" }
                        ))),
                )
            })
            .when_some(error, |this, error| {
                this.child(
                    div()
                        .debug_selector(|| "agg-text-error".into())
                        .px(px(10.0))
                        .py(px(6.0))
                        .border_t_1()
                        .border_color(theme::border())
                        .bg(theme::surface())
                        .text_size(px(11.0))
                        .text_color(theme::danger())
                        .child(error),
                )
            });
        // The preview stands beside the editor only while the results are elsewhere: beside the editor, the two
        // share the output pane (`render_aggregate_output`).
        if !preview_on || self.results_place(tab_id).is_beside() {
            return left.into_any_element();
        }
        let right = self.render_aggregate_main_preview(tab_id, false, window, cx);
        gpui_component::resizable::h_resizable(("agg-text-split", tab_id))
            .child(
                gpui_component::resizable::resizable_panel()
                    .size(px(520.0))
                    .size_range(px(280.0)..gpui::Pixels::MAX)
                    .child(left),
            )
            .child(
                gpui_component::resizable::resizable_panel()
                    .size_range(px(280.0)..gpui::Pixels::MAX)
                    .child(right),
            )
            .into_any_element()
    }

    /// The first row of the output: its title (in the shared pane, Preview | Results), then the views of what is
    /// shown and where the pane goes. The two sides of the shared pane use it, so nothing moves between them.
    fn render_aggregate_output_header(
        &self,
        tab_id: u64,
        shared: bool,
        views: impl IntoElement,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let title = if shared { String::new() } else { t!("grid.results").into_owned() };
        ui::section_header(title)
            .justify_between()
            .pr(px(4.0))
            .flex_shrink_0()
            .when(shared, |header| {
                header.child(div().flex_1().min_w_0().overflow_hidden().child(self.render_aggregate_output_switch(tab_id, cx)))
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(views)
                    .child(self.render_results_place_menu(tab_id, cx)),
            )
    }

    /// Preview | Results, in place of the title of the shared output pane.
    fn render_aggregate_output_switch(&self, tab_id: u64, cx: &mut Context<Self>) -> AnyElement {
        let current = self.aggregate_ui.tab(tab_id).map(|ui| ui.output).unwrap_or_default();
        let sides = [
            (OutputPane::Preview, "preview", tstatic!("aggregate.preview")),
            (OutputPane::Results, "results", tstatic!("grid.results")),
        ];
        let root = cx.entity().downgrade();
        div()
            .debug_selector(|| "agg-output-switch".into())
            .flex()
            .child(
                ButtonGroup::new(("agg-output-group", tab_id))
                    .outline()
                    .compact()
                    .with_size(Size::XSmall)
                    .children(sides.iter().enumerate().map(|(index, (side, slug, label))| {
                        Button::new(("agg-output-option", index))
                            .debug_selector({
                                let slug = *slug;
                                move || format!("agg-output-{slug}")
                            })
                            .label(*label)
                            .selected(current == *side)
                    }))
                    .on_click(move |selected, _, app| {
                        if let Some((side, _, _)) = selected.first().and_then(|index| sides.get(*index)) {
                            let side = *side;
                            let _ = root.update(app, |this, cx| {
                                this.aggregate_ui.tab_mut(tab_id).output = side;
                                cx.notify();
                            });
                        }
                    }),
            )
            .into_any_element()
    }

    /// The sample of the Text editor: beside the editor, or (`shared`) the Preview side of the output pane.
    fn render_aggregate_main_preview(
        &mut self,
        tab_id: u64,
        shared: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (status, count, rows, revision, view, docs, elapsed, limited) = {
            let ui = self.aggregate_ui.tab(tab_id);
            let slot = ui.and_then(|ui| ui.slot(SlotKey::Main));
            (
                slot.map(|slot| slot.status.clone()).unwrap_or(PreviewStatus::Idle),
                slot.map_or(0, |slot| slot.docs.len()),
                slot.map(|slot| Arc::clone(&slot.rows)),
                slot.map_or(0, |slot| slot.revision),
                ui.map(|ui| ui.preview_view).unwrap_or_default(),
                slot.map(|slot| Arc::clone(&slot.docs)),
                slot.and_then(|slot| slot.elapsed_ms),
                slot.and_then(|slot| slot.limited),
            )
        };
        // No session and none coming: the connection stands in for the sample. A pipeline that does not parse
        // says that first.
        // A slot without a document to show (one only marked Loading or Invalid holds an empty list).
        let bare = rows.as_ref().is_none_or(|rows| rows.is_empty());
        let offline = self.aggregate_preview_offline(tab_id);
        // A sample that answers the pipeline stays, under the banner the Results side has; else the card
        // stands in, but a pipeline that does not parse says that first.
        let current = self.aggregate_sample_current(tab_id, SlotKey::Main);
        let banner = offline.clone().filter(|_| current);
        let offline = offline.filter(|_| !current && !(status == PreviewStatus::Invalid && bare));
        // Kept while the documents it is about are on screen (a newer preview loading, a pipeline that does not
        // parse), so nothing moves.
        let limited = limited.filter(|_| offline.is_none() && !matches!(status, PreviewStatus::Failed(_)));
        let subtitle = match &status {
            _ if offline.is_some() => String::new(),
            PreviewStatus::Ready => t!(
                "aggregate.sample_of",
                count = count,
                s = crate::i18n::inflect(count, "", "s"),
                elapsed = elapsed.map(|ms| format!(" · {ms} ms")).unwrap_or_default()
            )
            .into_owned(),
            PreviewStatus::Loading => t!("aggregate.loading").into_owned(),
            _ => String::new(),
        };
        let views: [(PreviewView, &str, &str); 2] = [
            (PreviewView::Tree, "tree", tstatic!("aggregate.tree")),
            (PreviewView::Json, "json", tstatic!("aggregate.json")),
        ];
        let root = cx.entity().downgrade();
        let toggle = div().debug_selector(|| "agg-preview-view".into()).child(
            ButtonGroup::new(("agg-preview-view-group", tab_id))
                .outline()
                .compact()
                .with_size(Size::XSmall)
                .children(views.iter().enumerate().map(|(index, (option, slug, label))| {
                    Button::new(("agg-preview-view-option", index))
                        .debug_selector({
                            let slug = *slug;
                            move || format!("agg-preview-view-{slug}")
                        })
                        .label(*label)
                        .selected(view == *option)
                }))
                .on_click(move |selected, _, app| {
                    if let Some((option, _, _)) = selected.first().and_then(|index| views.get(*index)) {
                        let option = *option;
                        let _ = root.update(app, |this, cx| {
                            this.aggregate_ui.tab_mut(tab_id).preview_view = option;
                            cx.notify();
                        });
                    }
                }),
        );
        let body: AnyElement = match status {
            _ if offline.is_some() => {
                let (connection, state) = offline.expect("checked by the arm");
                let card = self.render_result_connection_state(tab_id, &connection, state, cx);
                div().size_full().flex().flex_col().child(card).into_any_element()
            }
            PreviewStatus::Idle | PreviewStatus::Loading if bare => {
                muted(t!("aggregate.preview_loading"))
                    .p(px(14.0))
                    .debug_selector(|| "agg-preview-loading".into())
                    .into_any_element()
            }
            PreviewStatus::Invalid if bare => muted(t!("aggregate.preview_invalid"))
                .p(px(14.0))
                .debug_selector(|| "agg-preview-invalid".into())
                .into_any_element(),
            PreviewStatus::Failed(message) => div()
                .debug_selector(|| "agg-preview-error".into())
                .p(px(14.0))
                .text_size(px(12.0))
                .text_color(theme::danger())
                .child(crate::sessions::redact_secrets(&message))
                .into_any_element(),
            _ => {
                let docs = docs.unwrap_or_default();
                if docs.is_empty() && status == PreviewStatus::Ready {
                    muted(t!("aggregate.preview_empty"))
                        .p(px(14.0))
                        .debug_selector(|| "agg-preview-empty".into())
                        .into_any_element()
                } else if view == PreviewView::Json {
                    self.render_aggregate_json_preview(tab_id, revision, &docs, window, cx)
                } else {
                    let rows = rows.unwrap_or_default();
                    self.render_aggregate_tree(tab_id, SlotKey::Main, rows, "agg-preview-tree", false, cx)
                }
            }
        };
        let pane = div()
            .debug_selector(|| "agg-preview-pane".into())
            .flex()
            .flex_col()
            .size_full()
            .min_h_0();
        let subtitle_line = div().debug_selector(|| "agg-preview-subtitle".into());
        let notice = limited.map(|limit| input_limit_notice(limit).debug_selector(|| "agg-preview-limited".into()));
        let pane = if shared {
            // Row for row the Results side: its header, then the line its "Read-only output" note is on.
            pane.child(
                self.render_aggregate_output_header(tab_id, true, toggle, cx)
                    .debug_selector(|| "agg-preview-header".into()),
            )
            .child(
                div()
                    .debug_selector(|| "agg-preview-note".into())
                    .flex()
                    .flex_wrap()
                    .flex_shrink_0()
                    .gap_x(px(8.0))
                    .px(px(12.0))
                    .py(px(4.0))
                    .border_b_1()
                    .border_color(theme::border())
                    // Kept a line high while there is nothing to say, so the sample does not move.
                    .child(subtitle_line.child(muted(if subtitle.is_empty() { "\u{a0}".into() } else { subtitle })))
                    .children(notice),
            )
        } else {
            pane.border_l_1().border_color(theme::border()).child(
                div()
                    .px(px(12.0))
                    .py(px(6.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .border_b_1()
                    .border_color(theme::border())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .debug_selector(|| "agg-preview-title".into())
                                    .text_size(px(12.0))
                                    .text_color(theme::text())
                                    .child(t!("aggregate.preview_title")),
                            )
                            .child(subtitle_line.child(muted(subtitle)))
                            .children(notice),
                    )
                    .child(toggle),
            )
        };
        pane
            .children(banner.map(|(connection, state)| self.render_result_connection_banner(tab_id, &connection, state, cx)))
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }

    /// JSON view of the whole preview sample in one read-only editor.
    fn render_aggregate_json_preview(
        &mut self,
        tab_id: u64,
        revision: u64,
        docs: &Arc<PreviewDocs>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = results::json_view::hash_key((tab_id, revision, Arc::as_ptr(docs) as usize));
        let docs = Arc::clone(docs);
        let ui = self.aggregate_ui.tab_mut(tab_id);
        results::json_view::JsonViewer::sync(
            &mut ui.json_viewer,
            key,
            results::json_view::JsonViewerStyle {
                soft_wrap: false,
                line_numbers: true,
                folding: true,
            },
            || sample_json_text(&docs),
            window,
            cx,
        );
        let Some(viewer) = self
            .aggregate_ui
            .tab(tab_id)
            .and_then(|ui| ui.json_viewer.as_ref())
        else {
            return div().into_any_element();
        };
        div()
            .debug_selector(|| "agg-preview-json".into())
            .size_full()
            .font_family("Menlo")
            .text_size(px(12.0))
            .child(
                Editor::new(&viewer.state)
                    .readonly(true)
                    .appearance(false)
                    .bordered(false)
                    .h_full(),
            )
            .into_any_element()
    }

    /// Virtualized tree of a preview slot. With `cards`, every document is drawn as a compact card
    /// (a header row, its fields under it) instead of a bare list of keys.
    #[allow(clippy::too_many_arguments)]
    fn render_aggregate_tree(
        &self,
        tab_id: u64,
        key: SlotKey,
        rows: Arc<Vec<MongoTreeRow>>,
        selector: &'static str,
        cards: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = match key {
            SlotKey::Main => format!("agg-tree-main-{tab_id}"),
            SlotKey::Stage(stage) => format!("agg-tree-stage-{tab_id}-{stage}"),
            SlotKey::Input => format!("agg-tree-input-{tab_id}"),
        };
        let expanded: HashSet<String> = self
            .aggregate_ui
            .tab(tab_id)
            .and_then(|ui| ui.slot(key))
            .map(|slot| slot.expanded.clone())
            .unwrap_or_default();
        let scroll = self
            .aggregate_ui
            .tab(tab_id)
            .and_then(|ui| ui.slot(key))
            .map(|slot| slot.list_scroll.clone())
            .unwrap_or_default();
        let count = rows.len();
        let list = uniform_list(
            gpui::ElementId::Name(gpui::SharedString::from(id.clone())),
            count,
            cx.processor(move |_this, range: Range<usize>, _window, cx| {
                #[cfg(test)]
                count_pass(&passes::TREE_ROWS, range.len() as u64);
                range
                    .map(|index| {
                        let row = rows[index].clone();
                        let path = row.path.clone();
                        let is_expanded = expanded.contains(&path);
                        let header = cards && row.depth == 0;
                        let mut element = div()
                            .id(("agg-tree-row", index))
                            .h(px(24.0))
                            .debug_selector(|| "agg-tree-row".into())
                            // A long value ends in an ellipsis at the pane's edge.
                            .w_full()
                            .overflow_hidden()
                            .flex()
                            .items_center()
                            .pl(px((row.depth as f32) * 18.0 + 10.0))
                            .gap(px(6.0))
                            .text_size(px(12.0));
                        if header {
                            element = element
                                .pl(px(8.0))
                                .bg(theme::chrome())
                                .border_t_1()
                                .border_color(theme::border());
                        } else if cards {
                            element = element
                                .bg(theme::surface())
                                .border_l_1()
                                .border_color(theme::border());
                        }
                        if row.container {
                            element = element
                                .child(
                                    div()
                                        .w(px(12.0))
                                        .flex_shrink_0()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_color(theme::text_muted())
                                        .child(
                                            Icon::new(if is_expanded { IconName::ChevronDown } else { IconName::ChevronRight })
                                                .size(px(12.0))
                                                .text_color(theme::text_muted()),
                                        ),
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(slot) = this
                                        .aggregate_ui
                                        .tabs
                                        .get_mut(&tab_id)
                                        .and_then(|ui| match key {
                                            SlotKey::Main => ui.main.as_mut(),
                                            SlotKey::Stage(id) => ui.stage_previews.get_mut(&id),
                                            SlotKey::Input => ui.input.as_mut(),
                                        })
                                    {
                                        slot.toggle(&path);
                                    }
                                    cx.notify();
                                }));
                        } else {
                            // Keeps its width beside a long value, so the names of one level stay aligned.
                            element = element.child(div().w(px(12.0)).flex_shrink_0());
                        }
                        if header {
                            // The top level of a sample is the documents: "Document 3", not the key "2".
                            let number = row.key.parse::<usize>().map_or(0, |at| at + 1);
                            return element
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_color(theme::text())
                                        .child(t!("aggregate.document_n", number = number).into_owned()),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_color(theme::text_muted())
                                        .child(row.value),
                                )
                                .into_any_element();
                        }
                        element
                            .when(!row.key.is_empty(), |element| {
                                element.child(
                                    div()
                                        .flex_shrink_0()
                                        .text_color(theme::accent())
                                        .child(format!("{}:", row.key)),
                                )
                            })
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(mongo_tree_value_color(&row.type_name, row.container))
                                    .child(row.value),
                            )
                            .into_any_element()
                    })
                    .collect()
            }),
        )
        .track_scroll(&scroll)
        .size_full();
        // The stage list around the cards is a `Scrollable`, whose `ScrollBounce` takes every wheel event over a
        // plain scroll area; wrapped in one too, the list takes part in who owns a gesture.
        let list = gpui_base::ScrollBounce::new(gpui::SharedString::from(format!("{id}-bounce")), &scroll, list);
        div()
            .debug_selector(move || selector.to_string())
            .size_full()
            .child(list)
            .into_any_element()
    }

    // ---- stages mode ------------------------------------------------------------------

    fn render_aggregate_stages(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(total) = self.aggregate_draft(tab_id).map(|draft| draft.stages.len()) else {
            return div().into_any_element();
        };
        let focus = self
            .aggregate_ui
            .tab(tab_id)
            .and_then(|ui| ui.focus)
            .filter(|id| self.aggregate_draft(tab_id).is_some_and(|draft| draft.stage_index(*id).is_some()));
        if let Some(focus) = focus {
            return self.render_aggregate_focus(tab_id, focus, window, cx);
        }
        // The list's own width decides whether a card puts its editor beside its output.
        let width = self
            .aggregate_ui
            .tab(tab_id)
            .map(|ui| ui.stages_width.clone())
            .unwrap_or_default();
        let wide = width.get() >= SIDE_BY_SIDE_WIDTH;
        let probe = gpui::canvas(
            move |bounds, window, _| {
                let now = f32::from(bounds.size.width);
                let before = width.replace(now);
                if (before >= SIDE_BY_SIDE_WIDTH) != (now >= SIDE_BY_SIDE_WIDTH) {
                    window.on_next_frame(|window, _| window.refresh());
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        let (scroll, gesture) = {
            let ui = self.aggregate_ui.tab_mut(tab_id);
            (ui.stages_scroll.clone(), std::rc::Rc::clone(&ui.stages_gesture))
        };
        let mut list = div()
            .debug_selector(|| "agg-stages".into())
            .flex()
            .flex_col()
            .flex_none()
            .min_h_full()
            .p(px(12.0));
        if total == 0 {
            list = list.child(
                div()
                    .debug_selector(|| "agg-stages-empty".into())
                    .pb(px(10.0))
                    .child(muted(t!("aggregate.no_stages"))),
            );
        }
        let mut number = 0usize;
        for index in 0..total {
            // Only what a card shows is copied (an id, an operator name, a flag).
            let Some(stage) = self.aggregate_draft(tab_id).and_then(|draft| {
                draft.stages.get(index).map(|stage| StageView {
                    id: stage.id,
                    operator: stage.operator.clone(),
                    enabled: stage.enabled,
                })
            }) else {
                break;
            };
            if stage.enabled {
                number += 1;
            }
            if index > 0 {
                list = list.child(self.render_stage_insert(tab_id, stage.id, cx));
            }
            let card = self.render_aggregate_stage_card(
                tab_id,
                &stage,
                total,
                stage.enabled.then_some(number),
                wide,
                window,
                cx,
            );
            list = list.child(card);
        }
        list = list.child(
            div().pt(px(10.0)).child(
                Button::new(("agg-add-stage", tab_id))
                    .small()
                    .debug_selector(|| "agg-add-stage".into())
                    .icon(Icon::new(IconName::Plus).size(px(14.0)))
                    .label(t!("aggregate.add_stage"))
                    .compact()
                    .ghost()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.aggregate_add_stage(tab_id, None, window, cx);
                    })),
            ),
        );
        // What gpui-component's `overflow_y_scrollbar` builds, with the scroll position kept here: holding a
        // gesture over the cards moves the list itself.
        gesture.forget_clicked();
        let hold = stage_output::hold_stage_gesture(gesture, scroll.clone(), window.current_view());
        let area = div()
            .id(("agg-stages", tab_id))
            .size_full()
            .flex()
            .flex_col()
            .track_scroll(&scroll)
            .overflow_y_scroll()
            .lock_scroll_axis()
            .child(list);
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .child(probe)
            .child(hold)
            // The bounce is what keeps a gesture that began on the list with it while a card's editor or
            // output passes under the cursor; it is off by default outside macOS, iOS and Android.
            .child(gpui_base::ScrollBounce::new(("agg-stages-bounce", tab_id), &scroll, area).enabled(true))
            .vertical_scrollbar(&scroll)
            .into_any_element()
    }

    /// The thin gap between two cards: a "+" shows when the pointer is over it and adds a stage in front of `before`.
    fn render_stage_insert(&self, tab_id: u64, before: u64, cx: &mut Context<Self>) -> AnyElement {
        let group = gpui::SharedString::from(format!("agg-gap-{before}"));
        div()
            .id(("agg-stage-insert", before))
            .debug_selector(move || format!("agg-stage-insert-{before}"))
            .group(group.clone())
            .h(px(16.0))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new(ts!("aggregate.insert_here")).build(window, cx))
            .child(
                div()
                    .opacity(0.0)
                    .group_hover(group, |style| style.opacity(1.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(14.0))
                    .rounded_full()
                    .border_1()
                    .border_color(theme::border())
                    .bg(theme::surface())
                    .text_color(theme::text_muted())
                    .child(Icon::new(IconName::Plus).size(px(10.0))),
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                this.aggregate_add_stage_before(tab_id, before, window, cx);
            }))
            .into_any_element()
    }

    /// What a stage's header says and does, shared by the card and the focus view: the number, the operator
    /// (a `Select` with a search box and a line on each operator), the count, the enable `Switch`, the focus
    /// button and the "..." menu. `card` adds what only a card in the list has: the grip and the chevron.
    #[allow(clippy::too_many_arguments)]
    fn render_stage_controls(
        &mut self,
        tab_id: u64,
        stage: &StageView,
        total: usize,
        number: Option<usize>,
        card: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let stage_id = stage.id;
        let (_, operator, custom) = self.aggregate_stage_editors(tab_id, stage_id, window, cx)?;
        let enabled = stage.enabled;
        let (collapsed, slot_status, slot_count, elapsed) = {
            let ui = self.aggregate_ui.tab(tab_id);
            let slot = ui.and_then(|ui| ui.slot(SlotKey::Stage(stage_id)));
            (
                ui.is_some_and(|ui| ui.collapsed.contains(&stage_id)),
                slot.map(|slot| slot.status.clone()).unwrap_or(PreviewStatus::Idle),
                slot.map_or(0, |slot| slot.docs.len()),
                slot.and_then(|slot| slot.elapsed_ms),
            )
        };
        let handle = div()
            .id(("agg-stage-handle", stage_id))
            .debug_selector(move || format!("agg-stage-handle-{stage_id}"))
            .w(px(18.0))
            .h(px(28.0))
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .text_color(theme::text_faint())
            .when(total > 1, |this| {
                let drag = StageDrag {
                    tab_id,
                    stage_id,
                    label: format!("{} stage", stage.operator).into(),
                };
                this.cursor_grab()
                    .hover(|style| style.text_color(theme::text()))
                    .on_drag(drag, |drag, _, _, cx| cx.new(|_| drag.clone()))
            })
            .child(Icon::empty().path("icons/grip-vertical.svg").size(px(14.0)));
        let chevron = Button::new(("agg-stage-preview-toggle", stage_id))
            .debug_selector(move || format!("agg-stage-preview-toggle-{stage_id}"))
            .icon(
                Icon::new(if collapsed {
                    IconName::ChevronRight
                } else {
                    IconName::ChevronDown
                })
                .size(px(14.0)),
            )
            .compact()
            .ghost()
            .tooltip(if collapsed { t!("aggregate.show_output") } else { t!("aggregate.hide_output") })
            .disabled(!enabled)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.aggregate_toggle_stage_preview(tab_id, stage_id, cx);
            }));
        let is_custom = operator_choice(&stage.operator) == CUSTOM_OPERATOR;
        let switch = div()
            .debug_selector(move || format!("agg-stage-toggle-{stage_id}"))
            .flex_shrink_0()
            .child(
                Switch::new(("agg-stage-switch", stage_id))
                    .small()
                    .checked(enabled)
                    .accessibility_label(if enabled { ts!("aggregate.disable_stage") } else { ts!("aggregate.enable_stage") })
                    .on_click(cx.listener(move |this, _: &bool, window, cx| {
                        this.aggregate_toggle_stage(tab_id, stage_id, window, cx);
                    })),
            );
        let focused = self.aggregate_ui.tab(tab_id).and_then(|ui| ui.focus) == Some(stage_id);
        let focus = Button::new(("agg-stage-focus", stage_id))
            .debug_selector(move || format!("agg-stage-focus-{stage_id}"))
            .icon(Icon::empty().path("icons/maximize-2.svg").size(px(13.0)))
            .compact()
            .ghost()
            .tooltip(if focused { t!("aggregate.focus_leave") } else { t!("aggregate.stage_focus") })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.aggregate_focus_stage(tab_id, if focused { None } else { Some(stage_id) }, cx);
            }));
        let root = cx.entity().downgrade();
        let more = Button::new(("agg-stage-more", stage_id))
            .debug_selector(move || format!("agg-stage-more-{stage_id}"))
            .icon(Icon::new(IconName::Ellipsis).size(px(14.0)))
            .compact()
            .ghost()
            .tooltip(t!("aggregate.stage_more"))
            .dropdown_menu(move |menu, _, _| stage_menu(menu, root.clone(), tab_id, stage_id, enabled));
        let answers = self.aggregate_preview_offline(tab_id).is_none() || self.aggregate_sample_current(tab_id, SlotKey::Stage(stage_id));
        let count = if enabled && !collapsed && answers {
            let label = doc_count_label_for(&slot_status, slot_count);
            match (label.is_empty(), elapsed) {
                (false, Some(ms)) if slot_status == PreviewStatus::Ready => format!("{label} · {ms} ms"),
                _ => label,
            }
        } else {
            String::new()
        };
        Some(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .when(card, |this| this.child(handle).child(chevron))
                .child(
                    div()
                        .min_w(px(54.0))
                        .flex_shrink_0()
                        .whitespace_nowrap()
                        .debug_selector(move || format!("agg-stage-number-{stage_id}"))
                        .child(muted(match number {
                            Some(number) => t!("aggregate.stage_number", number = number).into_owned(),
                            None => t!("aggregate.disabled").into_owned(),
                        })),
                )
                .child(
                    div()
                        .debug_selector(move || format!("agg-stage-operator-{stage_id}"))
                        .w(px(170.0))
                        .flex_shrink_0()
                        .child(
                            Select::new(&operator)
                                .id(("agg-stage-operator-select", stage_id))
                                .with_size(Size::Small)
                                .search_placeholder(t!("aggregate.search_stages"))
                                .menu_width(px(480.0))
                                .placeholder(t!("aggregate.operator")),
                        ),
                )
                .when(is_custom, |this| {
                    this.child(
                        div()
                            .debug_selector(move || format!("agg-stage-custom-{stage_id}"))
                            .w(px(150.0))
                            .child(Input::new(&custom).appearance(true).with_size(Size::Small)),
                    )
                })
                .child(div().flex_1())
                .child(div().debug_selector(move || format!("agg-stage-count-{stage_id}")).child(muted(count)))
                .child(switch)
                .child(focus)
                .child(more)
                .into_any_element(),
        )
    }

    /// The documents a stage receives or gives, as cards, under a one-line heading that says which and how many (or
    /// why there are none: the error, "stage disabled").
    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_stage_sample(
        &mut self,
        tab_id: u64,
        stage_id: u64,
        sample: SampleOf,
        enabled: bool,
        controls: StageControls,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = match &sample {
            SampleOf::Output { .. } => SlotKey::Stage(stage_id),
            SampleOf::Input { previous: Some((id, _)) } => SlotKey::Stage(*id),
            SampleOf::Input { previous: None } => SlotKey::Input,
        };
        let (status, count, rows, limited) = {
            let slot = self.aggregate_ui.tab(tab_id).and_then(|ui| ui.slot(key));
            (
                slot.map(|slot| slot.status.clone()).unwrap_or(PreviewStatus::Idle),
                slot.map_or(0, |slot| slot.docs.len()),
                slot.map(|slot| Arc::clone(&slot.rows)),
                slot.and_then(|slot| slot.limited),
            )
        };
        let offline = status != PreviewStatus::Invalid && self.aggregate_preview_offline(tab_id).is_some() && !self.aggregate_sample_current(tab_id, key);
        let limited = limited.filter(|_| !offline && status == PreviewStatus::Ready && !(matches!(sample, SampleOf::Output { .. }) && !enabled));
        let output = matches!(sample, SampleOf::Output { .. });
        // What a stage that cannot run says: its own parse error (one line), or which earlier stage to fix.
        let subject = match &sample {
            SampleOf::Input { previous: Some((id, _)) } => *id,
            _ => stage_id,
        };
        let own_error = self
            .aggregate_derived(tab_id)
            .and_then(|derived| derived.check.stage_error(subject))
            .map(|message| message.lines().next().unwrap_or_default().to_string());
        let first_bad = self.aggregate_draft(tab_id).zip(self.aggregate_derived(tab_id)).and_then(|(draft, derived)| {
            draft.enabled_stages().position(|stage| derived.check.stage_error(stage.id).is_some())
        });
        let prefix = if output { "agg-stage" } else { "agg-focus-input" };
        let disabled = output && !enabled;
        let title = if disabled {
            t!("aggregate.stage_disabled_output").into_owned()
        } else if offline {
            t!("connection_dialog.disconnected").into_owned()
        } else {
            match (&status, &sample) {
                (PreviewStatus::Ready, SampleOf::Output { operator }) => t!(
                    "aggregate.stage_output_title",
                    operator = operator,
                    count = count,
                    s = crate::i18n::inflect(count, "", "s")
                )
                .into_owned(),
                (PreviewStatus::Ready, SampleOf::Input { previous: Some((_, operator)) }) => t!(
                    "aggregate.stage_input_title",
                    operator = operator,
                    count = count,
                    s = crate::i18n::inflect(count, "", "s")
                )
                .into_owned(),
                (PreviewStatus::Ready, SampleOf::Input { previous: None }) => t!(
                    "aggregate.stage_input_collection",
                    count = count,
                    s = crate::i18n::inflect(count, "", "s")
                )
                .into_owned(),
                (PreviewStatus::Failed(message), _) => crate::sessions::redact_secrets(message),
                (PreviewStatus::Invalid, _) => invalid_heading(own_error.as_deref(), first_bad),
                (_, SampleOf::Output { operator }) => t!("aggregate.stage_output_loading", operator = operator).into_owned(),
                _ => t!("aggregate.stage_loading").into_owned(),
            }
        };
        let failed = !disabled
            && !offline
            && (matches!(status, PreviewStatus::Failed(_)) || (status == PreviewStatus::Invalid && own_error.is_some()));
        let heading = div()
            .debug_selector(move || format!("{prefix}-title-{stage_id}"))
            .px(px(8.0))
            .py(px(4.0))
            .flex_1()
            .min_w_0()
            .text_size(px(11.0))
            .text_color(if failed { theme::danger() } else { theme::text_muted() })
            .truncate()
            .child(title);
        let heading = div()
            .flex()
            .items_center()
            .flex_shrink_0()
            .pr(px(4.0))
            .child(heading)
            .children(self.render_stage_output_controls(tab_id, stage_id, controls, cx));
        let body: AnyElement = if disabled || offline {
            div().into_any_element()
        } else {
            match &status {
                PreviewStatus::Ready if count == 0 => muted(t!("aggregate.stage_empty"))
                    .p(px(8.0))
                    .debug_selector(move || format!("{prefix}-empty-{stage_id}"))
                    .into_any_element(),
                PreviewStatus::Ready => {
                    let documents = match self.stage_view(tab_id, stage_id) {
                        AggregateResultView::List => {
                            let rows = rows.unwrap_or_default();
                            self.render_aggregate_tree(tab_id, key, rows, "agg-stage-tree", true, cx)
                        }
                        AggregateResultView::Json => self.render_stage_json(tab_id, key, prefix, stage_id, window, cx),
                        AggregateResultView::Table => self.render_stage_table(tab_id, key, prefix, stage_id, window, cx),
                    };
                    div()
                        .debug_selector(move || format!("{prefix}-docs-{stage_id}"))
                        .flex_1()
                        .min_h_0()
                        .child(documents)
                        .into_any_element()
                }
                _ => div().into_any_element(),
            }
        };
        div()
            .debug_selector(move || format!("{prefix}-pane-{stage_id}"))
            .flex()
            .flex_col()
            .min_w_0()
            .min_h_0()
            .size_full()
            .child(heading)
            .children(limited.map(|limit| {
                input_limit_notice(limit)
                    .px(px(8.0))
                    .debug_selector(move || format!("{prefix}-limited-{stage_id}"))
            }))
            .child(body)
            .into_any_element()
    }

    /// The editor of a stage and its parse error.
    fn render_stage_editor(
        &self,
        stage_id: u64,
        body: &gpui::Entity<EditorState>,
        error: Option<String>,
    ) -> AnyElement {
        div()
            .debug_selector(move || format!("agg-stage-editor-pane-{stage_id}"))
            .flex()
            .flex_col()
            .size_full()
            .min_w_0()
            .min_h_0()
            .gap(px(4.0))
            .child(
                div()
                    .debug_selector(move || format!("agg-stage-body-{stage_id}"))
                    .flex_1()
                    .min_h(px(80.0))
                    .font_family("Menlo")
                    .text_size(px(12.0))
                    .child(Editor::new(body).appearance(true).h_full()),
            )
            .when_some(error, |this, error| {
                this.child(
                    div()
                        .debug_selector(move || format!("agg-stage-error-{stage_id}"))
                        .text_size(px(11.0))
                        .text_color(theme::danger())
                        .child(error),
                )
            })
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_aggregate_stage_card(
        &mut self,
        tab_id: u64,
        stage: &StageView,
        total: usize,
        number: Option<usize>,
        wide: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let stage_id = stage.id;
        #[cfg(test)]
        count_pass(&passes::CARDS, 1);
        let Some((body, _, _)) = self.aggregate_stage_editors(tab_id, stage_id, window, cx) else {
            return div().into_any_element();
        };
        let Some(controls) = self.render_stage_controls(tab_id, stage, total, number, true, window, cx) else {
            return div().into_any_element();
        };
        let error = self
            .aggregate_derived(tab_id)
            .and_then(|derived| derived.check.stage_error(stage_id))
            .map(str::to_string);
        let enabled = stage.enabled;
        let collapsed = self.aggregate_ui.tab(tab_id).is_some_and(|ui| ui.collapsed.contains(&stage_id));
        let place = self.stage_place(tab_id);
        let in_window = place == StagePlace::Window;
        let selected = in_window && self.stage_output_target(tab_id) == Some(stage_id);
        let body_row = (!collapsed).then(|| {
            let editor = self.render_stage_editor(stage_id, &body, error);
            if in_window {
                // The output is in the window: the card keeps its editor and says where the output went.
                return div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(div().h(px(CARD_BODY_HEIGHT * 0.5)).child(editor))
                    .child(self.render_stage_window_note(tab_id, stage_id, selected, cx));
            }
            let output = self.render_stage_sample(
                tab_id,
                stage_id,
                SampleOf::Output { operator: stage.operator.clone() },
                enabled,
                StageControls::ViewAndPlace,
                window,
                cx,
            );
            if place.beside(wide) {
                div()
                    .flex()
                    .h(px(CARD_BODY_HEIGHT))
                    .gap(px(8.0))
                    .child(div().w(gpui::relative(0.45)).flex_shrink_0().h_full().child(editor))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .border_l_1()
                            .border_color(theme::border())
                            .child(output),
                    )
            } else {
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(div().h(px(110.0)).child(editor))
                    .child(
                        div()
                            .h(px(CARD_BODY_HEIGHT * 0.75))
                            .border_t_1()
                            .border_color(theme::border())
                            .child(output),
                    )
            }
        });

        let target_drag_over = |style: gpui::StyleRefinement, _: &StageDrag, _: &mut Window, _: &mut gpui::App| {
            style.bg(theme::accent_surface())
        };
        let clicked = self
            .aggregate_ui
            .tab(tab_id)
            .filter(|ui| ui.selected_stage == Some(stage_id))
            .map(|ui| std::rc::Rc::clone(&ui.stages_gesture));
        div()
            .id(("agg-stage", stage_id))
            .debug_selector(move || format!("agg-stage-{stage_id}"))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .p(px(8.0))
            .rounded(px(6.0))
            .border_1()
            .border_color(if selected { theme::accent() } else { theme::border() })
            .bg(theme::surface())
            .when(!enabled, |this| this.opacity(0.6))
            // The stage the user works in is the one the window of the outputs follows.
            .capture_any_mouse_down(cx.listener(move |this, _, _, cx| this.select_stage_output(tab_id, stage_id, cx)))
            .drag_over::<StageDrag>(target_drag_over)
            .on_drop(cx.listener(move |this, drag: &StageDrag, window, cx| {
                if drag.tab_id == tab_id && drag.stage_id != stage_id {
                    this.aggregate_move_stage(tab_id, drag.stage_id, stage_id, window, cx);
                }
            }))
            .relative()
            .children(clicked.map(stage_output::mark_clicked_card))
            .child(controls)
            .children(body_row)
            .into_any_element()
    }

    // ---- focus mode ---------------------------------------------------------------------

    /// One stage full size: the documents it receives, its editor and the documents it gives, side by side,
    /// with Previous / Next to walk the pipeline and Back (or Escape) to return to the cards.
    fn render_aggregate_focus(
        &mut self,
        tab_id: u64,
        stage_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some((index, total, stage, previous, number)) = self.aggregate_draft(tab_id).and_then(|draft| {
            let index = draft.stage_index(stage_id)?;
            let current = &draft.stages[index];
            let previous = draft.stages[..index]
                .iter()
                .rev()
                .find(|stage| stage.enabled)
                .map(|stage| (stage.id, stage.operator.clone()));
            let number = draft.stages[..=index].iter().filter(|stage| stage.enabled).count();
            Some((
                index,
                draft.stages.len(),
                StageView { id: stage_id, operator: current.operator.clone(), enabled: current.enabled },
                previous,
                number,
            ))
        }) else {
            return div().into_any_element();
        };
        let Some((body, _, _)) = self.aggregate_stage_editors(tab_id, stage_id, window, cx) else {
            return div().into_any_element();
        };
        let Some(controls) =
            self.render_stage_controls(tab_id, &stage, total, stage.enabled.then_some(number), false, window, cx)
        else {
            return div().into_any_element();
        };
        let error = self
            .aggregate_derived(tab_id)
            .and_then(|derived| derived.check.stage_error(stage_id))
            .map(str::to_string);
        let step = |id: &'static str, icon: IconName, label: &'static str, delta: isize, disabled: bool, cx: &mut Context<Self>| {
            Button::new((id, tab_id))
                .debug_selector(move || id.to_string())
                .small()
                .icon(Icon::new(icon).size(px(13.0)))
                .label(label)
                .compact()
                .ghost()
                .disabled(disabled)
                .on_click(cx.listener(move |this, _, _, cx| this.aggregate_focus_step(tab_id, delta, cx)))
        };
        let bar = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(step("agg-focus-prev", IconName::ChevronLeft, tstatic!("aggregate.focus_prev"), -1, index == 0, cx))
            .child(step("agg-focus-next", IconName::ChevronRight, tstatic!("aggregate.focus_next"), 1, index + 1 >= total, cx))
            .child(
                div()
                    .debug_selector(|| "agg-focus-position".into())
                    .child(muted(t!("aggregate.focus_position", number = index + 1, total = total).into_owned())),
            )
            .child(div().flex_1())
            .child(
                Button::new(("agg-focus-leave", tab_id))
                    .debug_selector(|| "agg-focus-leave".into())
                    .small()
                    .icon(Icon::empty().path("icons/minimize-2.svg").size(px(13.0)))
                    .label(t!("aggregate.focus_leave"))
                    .compact()
                    .ghost()
                    .on_click(cx.listener(move |this, _, _, cx| this.aggregate_focus_stage(tab_id, None, cx))),
            );
        let input = self.render_stage_sample(tab_id, stage_id, SampleOf::Input { previous }, true, StageControls::None, window, cx);
        let output = self.render_stage_sample(
            tab_id,
            stage_id,
            SampleOf::Output { operator: stage.operator.clone() },
            stage.enabled,
            StageControls::View,
            window,
            cx,
        );
        let editor = self.render_stage_editor(stage_id, &body, error);
        let focus_handle = self.aggregate_ui.tab(tab_id).and_then(|ui| ui.focus_handle.clone());
        if let Some(handle) = &focus_handle {
            if std::mem::take(&mut self.aggregate_ui.tab_mut(tab_id).focus_pending) {
                handle.focus(window, cx);
            }
        }
        let column = |content: AnyElement, border: bool| {
            let column = div().flex_1().min_w_0().h_full().child(content);
            if border { column.border_l_1().border_color(theme::border()) } else { column }
        };
        div()
            .debug_selector(|| "agg-focus".into())
            .when_some(focus_handle, |this, handle| this.track_focus(&handle))
            .flex()
            .flex_col()
            .size_full()
            .gap(px(8.0))
            .p(px(12.0))
            .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    this.aggregate_focus_stage(tab_id, None, cx);
                    cx.stop_propagation();
                }
            }))
            .child(bar)
            .child(div().when(!stage.enabled, |this| this.opacity(0.6)).child(controls))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .gap(px(8.0))
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(theme::border())
                    .bg(theme::surface())
                    .p(px(8.0))
                    .child(column(input, false))
                    .child(column(editor, true))
                    .child(column(output, true)),
            )
            .into_any_element()
    }

    // ---- run output ---------------------------------------------------------------------

    /// The output of an Aggregate tab: a Results header (with the control that places it), the
    /// editability note, the grid and its footer. Beside the Text editor the same pane also holds the
    /// preview, and Preview | Results in the header picks one (`aggregate_shares_output`).
    pub(in crate::app) fn render_aggregate_output(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // The output may show in a Results tab or window while the pipeline's tab is not drawn.
        self.ensure_aggregate_derived(tab_id);
        let shared = self.aggregate_shares_output(tab_id);
        if shared && self.aggregate_ui.tab(tab_id).is_none_or(|ui| ui.output == OutputPane::Preview) {
            return self.render_aggregate_main_preview(tab_id, true, window, cx);
        }
        // The views of the result are the Mongo result's own: the document list with a tree (List), the
        // document as JSON, and the table.
        let current = self.workspace.runtime(tab_id).map_or(AggregateResultView::Table, |runtime| {
            match (runtime.mongo.view, runtime.mongo.document_view) {
                (crate::mongo_result::MongoResultView::Table, _) => AggregateResultView::Table,
                (_, crate::mongo_result::MongoDocumentView::Tree) => AggregateResultView::List,
                (_, crate::mongo_result::MongoDocumentView::Json) => AggregateResultView::Json,
            }
        });
        let views = [
            (AggregateResultView::List, "list", tstatic!("aggregate.view_list")),
            (AggregateResultView::Json, "json", tstatic!("aggregate.json")),
            (AggregateResultView::Table, "table", tstatic!("aggregate.view_table")),
        ];
        let root = cx.entity().downgrade();
        let switch = div().debug_selector(|| "agg-result-view".into()).child(
            ButtonGroup::new(("agg-result-view-group", tab_id))
                .outline()
                .compact()
                .with_size(Size::XSmall)
                .children(views.iter().enumerate().map(|(index, (view, slug, label))| {
                    Button::new(("agg-result-view-option", index))
                        .debug_selector({
                            let slug = *slug;
                            move || format!("agg-result-view-{slug}")
                        })
                        .label(*label)
                        .selected(current == *view)
                }))
                .on_click(move |selected, _, app| {
                    if let Some((view, _, _)) = selected.first().and_then(|index| views.get(*index)) {
                        let view = *view;
                        let _ = root.update(app, |this, cx| this.set_aggregate_result_view(tab_id, view, cx));
                    }
                }),
        );
        let header = self
            .render_aggregate_output_header(tab_id, shared, switch, cx)
            .debug_selector(|| "results-header".into());
        let pane = div()
            .debug_selector(|| "agg-results".into())
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .child(header);
        // Picked before any run: there is no result to describe yet.
        if shared && !self.aggregate_ran(tab_id) {
            return pane
                .child(
                    muted(t!("aggregate.results_before_run"))
                        .p(px(14.0))
                        .debug_selector(|| "agg-results-before-run".into()),
                )
                .into_any_element();
        }
        // The pipeline's edit-safety is cached per draft revision; only the
        // "result has _id" part depends on the grid and is a column scan.
        let grid = self.grid(tab_id);
        let has_id = (0..grid.column_count()).any(|column| grid.column_name(column) == Some("_id"));
        let editability = self.aggregate_derived(tab_id).map(|derived| {
            if has_id {
                derived.editability.clone()
            } else {
                crate::mongo_aggregate::Editability {
                    editable: false,
                    reason: Some(t!("aggregate.no_id").into_owned()),
                }
            }
        });
        // Without a result (the run failed) there is nothing to say this about.
        let badge = editability.filter(|_| grid.column_count() > 0).map(|state| {
            let text = if state.editable {
                t!("aggregate.editable_note").into_owned()
            } else {
                t!("aggregate.read_only_output", reason = state.reason.unwrap_or_default()).into_owned()
            };
            div()
                .debug_selector(|| "agg-editability".into())
                .px(px(12.0))
                .py(px(4.0))
                .border_b_1()
                .border_color(theme::border())
                .child(muted(text))
        });
        pane.children(badge)
            .child(self.render_results(tab_id, window, cx))
            .child(self.render_result_footer(tab_id, window, cx))
            .into_any_element()
    }
}

/// A sample as the JSON views show it: the documents as one array, pretty-printed.
pub(super) fn sample_json_text(docs: &PreviewDocs) -> String {
    serde_json::to_string_pretty(&crate::cell_value::relaxed_ejson(&docs.as_array())).unwrap_or_default()
}

/// What the heading of a stage that cannot run says: its own error, else which (enabled, 0-based) stage to fix first.
pub(in crate::app) fn invalid_heading(own_error: Option<&str>, first_bad: Option<usize>) -> String {
    match (own_error, first_bad) {
        (Some(message), _) => message.to_string(),
        (None, Some(position)) => t!("aggregate.stage_fix_first", number = position + 1).into_owned(),
        (None, None) => t!("aggregate.stage_invalid").into_owned(),
    }
}

fn doc_count_label_for(status: &PreviewStatus, count: usize) -> String {
    match status {
        PreviewStatus::Loading => t!("aggregate.loading").into_owned(),
        PreviewStatus::Ready => t!("aggregate.documents", count = count, s = crate::i18n::inflect(count, "", "s")).into_owned(),
        _ => String::new(),
    }
}
