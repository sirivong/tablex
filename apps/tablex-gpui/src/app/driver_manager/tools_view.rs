//! The Tools tab of the Driver Manager (a filter tab beside the driver ones): one row per free-standing tool of the catalog (the
//! MCP server, the SQL formatter; an add-on of a driver has its own row under that driver): name,
//! what it is, installed / available version, Install / Update / Uninstall with the same progress,
//! cancel and error presentation as a driver row, the licence and source when the catalog names them,
//! and what the tool is for. The MCP server also shows its stable path as selectable text with the
//! two copy buttons. Plain official components: `Button`, `Progress`, `TextView`. The debug
//! selectors of a row end in `:<tool id>`.

use super::tools::{
    addon_actions, tool_actions, tool_description, tool_note, tool_version_lines,
    ToolAction, ToolJob, keychain_note,
};
use super::view::{
    addon_action_width, badge_element, tool_logo, ACTION_GAP, ACTION_WIDTH,
    LIST_MIN_WIDTH_FOR_STATE_COLUMN, MORE_WIDTH, ROW_HEIGHT, ROW_PAD,
};
use super::*;
use engine_driver_host::{ToolCatalogItem, ToolCatalogState, ToolKind};
use gpui_component::progress::Progress;
use gpui_component::scroll::ScrollableElement;

/// Whether the search text (trimmed, lower-cased) is in the tool's name or description.
pub(super) fn tool_matches(item: &ToolCatalogItem, query: &str) -> bool {
    query.is_empty()
        || item.display_name.to_lowercase().contains(query)
        || tool_description(item).to_lowercase().contains(query)
}

/// The selector of a part of a tool's row in the driver list.
fn list_selector(part: &str, id: &str, addon: bool) -> String {
    if addon {
        format!("addon-{part}")
    } else {
        format!("tool-list-{part}:{id}")
    }
}

impl AppRoot {
    /// The Tools tab: the tools matching the search text, scrollable.
    pub(super) fn render_driver_tools(&self, cx: &mut Context<Self>) -> AnyElement {
        let ui = &self.driver_ui;
        let query = ui.model.query();
        let rows: Vec<AnyElement> = ui
            .tools
            .standalone()
            .filter(|item| tool_matches(item, query))
            .enumerate()
            .map(|(position, item)| self.render_tool_item(position, item, ui.tools.job_of(&item.id), cx))
            .collect();
        if rows.is_empty() {
            return div()
                .debug_selector(|| "driver-tools-empty".into())
                .pt(px(10.0))
                .text_color(theme::text_muted())
                .child(if !ui.installed_loaded || ui.catalog_task.is_some() {
                    t!("driver_manager.tools_loading")
                } else if ui.tools.standalone().next().is_none() {
                    t!("driver_manager.tools_none")
                } else {
                    t!("driver_manager.tools_none_match")
                })
                .into_any_element();
        }
        // The list reaches into the panel's right padding: its scrollbar lies there and the cards keep their width.
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .mr(-crate::ui::SCROLLBAR_GUTTER)
            .child(
                div()
                    .debug_selector(|| "driver-tools".into())
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .pt(px(10.0))
                    .pr(crate::ui::SCROLLBAR_GUTTER)
                    .overflow_y_scrollbar()
                    .children(rows)
                    // Room under the last card when scrolled to the end.
                    .child(div().flex_shrink_0().h(px(10.0))),
            )
            .into_any_element()
    }

    fn render_tool_item(
        &self,
        position: usize,
        item: &ToolCatalogItem,
        job: Option<&ToolJob>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (installed_line, available_line) = tool_version_lines(item);
        // Selectors end in the tool's id (more than one row can be on screen), and are built only
        // when asked for: each closure shares this one id.
        let tool_id: gpui::SharedString = item.id.clone().into();
        let selector_of = |base: &'static str| {
            let id = tool_id.clone();
            move || format!("{base}:{id}")
        };
        let badge = match &item.state {
            ToolCatalogState::Installed { .. } => Some(Badge::Installed),
            ToolCatalogState::UpdateAvailable { .. } => Some(Badge::Update),
            ToolCatalogState::Unavailable { reason } => Some(Badge::Unavailable(reason.clone())),
            ToolCatalogState::Available => None,
        };
        let update = matches!(item.state, ToolCatalogState::UpdateAvailable { .. });

        let middle = match job.map(|job| &job.state) {
            Some(state) if state.is_running() => {
                let (done, total) = match state {
                    InstallState::Downloading { bytes, total } => (*bytes, *total),
                    _ => {
                        let total = item
                            .entry
                            .as_ref()
                            .and_then(|entry| {
                                entry.artifact_for_target(&crate::drivers::current_target())
                            })
                            .map_or(0, |artifact| artifact.size_bytes);
                        (total, total)
                    }
                };
                let step = if job.is_some_and(ToolJob::cancelling) {
                    t!("driver_manager.step_cancelling")
                } else {
                    state.step_label()
                };
                div()
                    .debug_selector(selector_of("tool-progress"))
                    .w(px(260.0))
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .child(Progress::new(("tool-bar", position)).value(state.fraction() * 100.0))
                    .child(
                        div()
                            .truncate()
                            .text_size(px(11.0))
                            .text_color(theme::text_muted())
                            .child(format!(
                                "{}% \u{00B7} {} \u{00B7} {step}",
                                (state.fraction() * 100.0).round() as u32,
                                format_size_pair(done, total)
                            )),
                    )
                    .into_any_element()
            }
            _ => div()
                .debug_selector(selector_of("tool-versions"))
                .w(px(260.0))
                .flex_shrink_0()
                .flex()
                .flex_col()
                .text_size(px(12.0))
                .child(div().text_color(theme::text()).child(installed_line))
                .children(available_line.map(|line| {
                    div()
                        .text_color(if update {
                            theme::accent()
                        } else {
                            theme::text_muted()
                        })
                        .child(line)
                }))
                .into_any_element(),
        };

        let buttons = tool_actions(item, job).into_iter().map(|action| {
            let (base, button) = match action {
                ToolAction::Install => ("tool-action-install", Button::new(("tool-action-install", position)).label(t!("driver_manager.action_install")).primary()),
                ToolAction::Update => ("tool-action-update", Button::new(("tool-action-update", position)).label(t!("driver_manager.action_update")).primary()),
                ToolAction::Retry => ("tool-action-retry", Button::new(("tool-action-retry", position)).label(t!("driver_manager.action_retry")).primary()),
                ToolAction::Uninstall => ("tool-action-uninstall", Button::new(("tool-action-uninstall", position)).label(t!("driver_manager.action_uninstall"))),
                // A free-standing tool never offers these (they belong to add-ons).
                ToolAction::InstallDriverFirst | ToolAction::UpdateDriverFirst => {
                    ("tool-action-install", Button::new(("tool-action-install", position)).label(t!("driver_manager.action_install")).primary())
                }
                ToolAction::Cancel => (
                    "tool-action-cancel",
                    Button::new(("tool-action-cancel", position))
                        .icon(Icon::default().path("icons/close.svg").size(px(12.0)))
                        .ghost(),
                ),
            };
            let id = tool_id.clone();
            button
                .debug_selector(selector_of(base))
                .compact()
                .on_click(cx.listener(move |this, _, _, cx| this.run_tool_action_of(&id, action, cx)))
        });

        // An install that failed, else the last uninstall that did.
        let failure = self.driver_ui.tools.row_failure(&item.id);
        let problem = item
            .problem
            .as_ref()
            .filter(|_| !matches!(item.state, ToolCatalogState::Unavailable { .. }));
        let origin = item.entry.as_ref().and_then(|entry| {
            match (entry.license.as_deref(), entry.source_repo.as_deref()) {
                (None, None) => None,
                (Some(license), None) => Some(t!("driver_manager.origin_license", license = license).into_owned()),
                (None, Some(source)) => Some(t!("driver_manager.origin_source", source = source).into_owned()),
                (Some(license), Some(source)) => {
                    Some(t!("driver_manager.origin_both", license = license, source = source).into_owned())
                }
            }
        });

        div()
            .debug_selector(selector_of("tool-row"))
            // In a scrolling column a card keeps its height (it would shrink and clip its own content otherwise).
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .p(px(12.0))
            .rounded(px(6.0))
            .border_1()
            .border_color(theme::border())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(13.0))
                                    .text_color(theme::text())
                                    .child(item.display_name.clone()),
                            )
                            .child(
                                div()
                                    .debug_selector(selector_of("tool-description"))
                                    .truncate()
                                    .text_size(px(11.0))
                                    .text_color(theme::text_muted())
                                    .child(tool_description(item).to_string()),
                            ),
                    )
                    .child(middle)
                    .child(
                        div()
                            .w(px(110.0))
                            .flex_shrink_0()
                            .flex()
                            .overflow_hidden()
                            .children(badge.as_ref().map(|badge| {
                                badge_element(badge).debug_selector(selector_of("tool-badge"))
                            })),
                    )
                    // A slot of the width of a button, right-aligned, the second button (Update and Uninstall) under the
                    // first: every card has the same room left of it, so the name and version columns line up from
                    // card to card without the name giving up room for a second button on every card.
                    .child(
                        div()
                            .debug_selector(selector_of("tool-actions"))
                            .w(px(ACTION_WIDTH))
                            .flex_shrink_0()
                            .flex()
                            .flex_col()
                            .items_end()
                            .gap(px(6.0))
                            .children(buttons),
                    ),
            )
            .children(failure.map(|failure| {
                div()
                    .debug_selector(selector_of("tool-error"))
                    .text_size(px(11.0))
                    .text_color(theme::danger())
                    .child(format!("{}: {}", failure.code, failure.message))
            }))
            .children(problem.map(|problem| {
                div()
                    .debug_selector(selector_of("tool-problem"))
                    .text_size(px(11.0))
                    .text_color(theme::warning())
                    .child(problem.clone())
            }))
            .children(origin.map(|origin| {
                div()
                    .debug_selector(selector_of("tool-origin"))
                    .text_size(px(11.0))
                    .text_color(theme::text_muted())
                    .child(origin)
            }))
            .children(
                (item.kind == ToolKind::McpServer && item.installed.is_some())
                    .then(|| self.render_tool_install_line(item, &tool_id, cx)),
            )
            .children(
                (cfg!(target_os = "macos") && item.kind == ToolKind::McpServer && item.installed.is_some())
                    .then(|| {
                        div()
                            .debug_selector(selector_of("tool-keychain-note"))
                            .text_size(px(11.0))
                            .text_color(theme::text_muted())
                            .child(keychain_note())
                    }),
            )
            .child(
                div()
                    .debug_selector(selector_of("tool-note"))
                    .text_size(px(12.0))
                    .text_color(theme::text_muted())
                    .child(tool_note(item.kind)),
            )
            .into_any_element()
    }

    /// The stable path (selectable) and the two copy buttons, for the tool an MCP client is
    /// configured with.
    fn render_tool_install_line(
        &self,
        item: &ToolCatalogItem,
        tool_id: &gpui::SharedString,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let path = gpui::SharedString::from(item.path.display().to_string());
        let (copy_path, tip_path) = (path.clone(), path.clone());
        div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(12.0))
                            .text_color(theme::text_muted())
                            .child(t!("driver_manager.path_label")),
                    )
                    // One line, cut in the middle (the file name at the end stays): the whole path is in the
                    // tooltip and a click copies it.
                    .child(
                        div()
                            .id(gpui::SharedString::from(format!("tool-path-text:{tool_id}")))
                            .debug_selector({
                                let id = tool_id.clone();
                                move || format!("tool-path:{id}")
                            })
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis_middle()
                            .font_family(gpui_component::theme::Theme::global(cx).mono_font_family.clone())
                            .text_size(px(12.0))
                            .text_color(theme::text())
                            .cursor_pointer()
                            .tooltip(move |window, cx| {
                                gpui_component::tooltip::Tooltip::new(t!("driver_manager.path_tooltip", path = tip_path).into_owned()).build(window, cx)
                            })
                            .on_click(move |_, window, cx| {
                                cx.write_to_clipboard(gpui::ClipboardItem::new_string(copy_path.to_string()));
                                window.push_notification(t!("driver_manager.path_copied"), cx);
                            })
                            .child(path),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        Button::new("tool-copy-config")
                            .debug_selector({
                                let id = tool_id.clone();
                                move || format!("tool-copy-config:{id}")
                            })
                            .label(t!("driver_manager.copy_config"))
                            .compact()
                            .on_click(cx.listener(|this, _, window, cx| this.copy_tool_client_config(window, cx))),
                    )
                    .child(
                        Button::new("tool-copy-command")
                            .debug_selector({
                                let id = tool_id.clone();
                                move || format!("tool-copy-command:{id}")
                            })
                            .label(t!("driver_manager.copy_command"))
                            .compact()
                            .on_click(cx.listener(|this, _, window, cx| this.copy_tool_claude_command(window, cx))),
                    )
                    .children(cfg!(target_os = "macos").then(|| {
                        Button::new("tool-allow-keychain")
                            .debug_selector({
                                let id = tool_id.clone();
                                move || format!("tool-allow-keychain:{id}")
                            })
                            .label(t!("driver_manager.allow_keychain"))
                            .compact()
                            .loading(self.driver_ui.tools.keychain_running())
                            .on_click(cx.listener(|this, _, _, cx| this.start_keychain_authorization(cx)))
                    })),
            )
            .into_any_element()
    }
}

impl AppRoot {
    /// A tool as one fixed-height row of the driver list: the MongoDB Shell add-on right under the
    /// MongoDB driver, a free-standing tool in the list's Tools section. Version, size, state,
    /// progress, Install / Update / Retry / cancel, and Remove in its menu. While the driver of an
    /// add-on is missing or too old the row says what it needs and the button installs (or
    /// updates) the driver first. Selectors: `addon-<part>` for the add-on, `tool-list-<part>:<id>`.
    pub(super) fn render_tool_row(
        &self,
        position: usize,
        item: &ToolCatalogItem,
        root: &gpui::WeakEntity<Self>,
    ) -> AnyElement {
        let tools = &self.driver_ui.tools;
        let job = tools.job_of(&item.id);
        let addon = item.kind.is_addon();
        let need = if addon { self.addon_need(item) } else { None };
        let tool_id: gpui::SharedString = item.id.clone().into();
        let sel = |part: &'static str| {
            let id = tool_id.clone();
            move || list_selector(part, &id, addon)
        };
        let installed = item.installed.is_some();
        let state_column = self.driver_ui.list_width >= LIST_MIN_WIDTH_FOR_STATE_COLUMN;
        let size = item
            .entry
            .as_ref()
            .and_then(|entry| entry.artifact_for_target(&crate::drivers::current_target()))
            .map(|artifact| artifact.size_bytes)
            .or_else(|| item.installed.as_ref().map(|record| record.size_bytes));

        let badge = match (&need, &item.state) {
            (Some(need), _) if installed => Some(Badge::Unavailable(need.short_reason())),
            (_, ToolCatalogState::Installed { .. }) => Some(Badge::Installed),
            (_, ToolCatalogState::UpdateAvailable { .. }) => Some(Badge::Update),
            (_, ToolCatalogState::Unavailable { reason }) => Some(Badge::Unavailable(reason.clone())),
            (_, ToolCatalogState::Available) => None,
        };
        let failure = tools.row_failure(&item.id);
        let sub = match (failure, &need) {
            (Some(failure), _) => div()
                .debug_selector(sel("error"))
                .truncate()
                .text_size(px(11.0))
                .text_color(theme::danger())
                .child(format!("{}: {}", failure.code, failure.message)),
            (None, _) => div()
                .truncate()
                .text_size(px(11.0))
                .text_color(theme::text_muted())
                .child(if addon {
                    t!("driver_manager.addon_of_driver").into_owned()
                } else {
                    tool_description(item).into_owned()
                }),
        };

        let middle = match job.map(|job| &job.state) {
            Some(state) if state.is_running() => {
                let total = size.unwrap_or(0);
                let (done, total) = match state {
                    InstallState::Downloading { bytes, total } => (*bytes, *total),
                    _ => (total, total),
                };
                let step = if job.is_some_and(ToolJob::cancelling) {
                    t!("driver_manager.step_cancelling")
                } else {
                    state.step_label()
                };
                div()
                    .debug_selector(sel("progress"))
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .child(Progress::new(("addon-bar", position)).value(state.fraction() * 100.0))
                    .child(
                        div()
                            .truncate()
                            .text_size(px(11.0))
                            .text_color(theme::text_muted())
                            .child(format!(
                                "{}% \u{00B7} {} \u{00B7} {step}",
                                (state.fraction() * 100.0).round() as u32,
                                format_size_pair(done, total)
                            )),
                    )
                    .into_any_element()
            }
            _ => {
                let (installed_text, available) = match (&item.installed, &item.entry) {
                    (Some(record), Some(entry)) if record.version != entry.version => {
                        (record.version.clone(), Some(entry.version.clone()))
                    }
                    (Some(record), _) => (record.version.clone(), None),
                    (None, Some(entry)) => ("\u{2014}".to_string(), Some(entry.version.clone())),
                    (None, None) => ("\u{2014}".to_string(), None),
                };
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .debug_selector(sel("version"))
                            .w(px(112.0))
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_size(px(12.0))
                            .text_color(theme::text())
                            .child(installed_text)
                            .children(available.map(|target| {
                                div().text_color(theme::accent()).child(format!("\u{2192} {target}"))
                            })),
                    )
                    .child(
                        div()
                            .debug_selector(sel("size"))
                            .w(px(52.0))
                            .flex_shrink_0()
                            .text_size(px(12.0))
                            .text_color(theme::text_muted())
                            .child(size.map_or(String::new(), format_size)),
                    )
                    .when(state_column && need.is_none(), |this| {
                        this.child(
                            div()
                                .w(px(100.0))
                                .flex_shrink_0()
                                .flex()
                                .overflow_hidden()
                                .children(badge.as_ref().map(|badge| {
                                    badge_element(badge).debug_selector(sel("badge"))
                                })),
                        )
                    })
                    // What it needs from its driver, in the room the chips take on a driver row.
                    .children(need.as_ref().map(|need| {
                        let full = need.reason();
                        div()
                            .id("addon-reason")
                            .debug_selector(sel("reason"))
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(11.0))
                            .text_color(theme::warning())
                            // The button beside it can leave little room: the whole sentence is the tooltip.
                            .tooltip({
                                let full = full.clone();
                                move |window, cx| {
                                    gpui_component::tooltip::Tooltip::new(full.clone()).build(window, cx)
                                }
                            })
                            .child(need.short_reason())
                    }))
                    .into_any_element()
            }
        };

        let actions = addon_actions(item, job, need.as_ref());
        let primary = actions.iter().copied().find(|action| *action != ToolAction::Uninstall);
        let action_width = primary.map_or(ACTION_WIDTH, addon_action_width);
        let action = match primary {
            Some(action) => {
                let button = Button::new(("addon-action", position)).compact();
                let button = match action {
                    ToolAction::Install => button.label(t!("driver_manager.action_install")).primary(),
                    ToolAction::Update => button.label(t!("driver_manager.action_update")).primary(),
                    ToolAction::Retry => button.label(t!("driver_manager.action_retry")).primary(),
                    // Short, so the reason beside it fits; the driver is named in the reason.
                    ToolAction::InstallDriverFirst => button.label(t!("driver_manager.action_install_driver_first")).primary(),
                    ToolAction::UpdateDriverFirst => button.label(t!("driver_manager.action_update_driver_first")).primary(),
                    ToolAction::Cancel => button
                        .icon(Icon::default().path("icons/close.svg").size(px(12.0)))
                        .ghost(),
                    ToolAction::Uninstall => button.label(t!("driver_manager.action_remove")),
                };
                div()
                    .debug_selector(sel("action"))
                    .w(px(action_width))
                    .flex_shrink_0()
                    .flex()
                    .justify_end()
                    .child(button.w(px(action_width)))
                    .into_any_element()
            }
            None => div().w(px(ACTION_WIDTH)).flex_shrink_0().into_any_element(),
        };
        let can_remove = installed && actions.contains(&ToolAction::Uninstall);
        let more = if installed {
            let (root, id) = (root.clone(), item.id.clone());
            div()
                .w(px(MORE_WIDTH))
                .flex_shrink_0()
                .child(
                    Button::new(("addon-more", position))
                        .debug_selector(sel("more"))
                        .label("\u{22EF}")
                        .compact()
                        .ghost()
                        .w(px(MORE_WIDTH))
                        .dropdown_menu(move |menu, _, _| {
                            let (root, id) = (root.clone(), id.clone());
                            menu.item(
                                PopupMenuItem::new(t!("driver_manager.action_remove"))
                                    .icon(menu_icon(Lucide::Trash))
                                    .disabled(!can_remove)
                                    .on_click(move |_, _, app| {
                                        let _ = root.update(app, |this, cx| {
                                            this.run_tool_action_of(&id, ToolAction::Uninstall, cx)
                                        });
                                    }),
                            )
                        }),
                )
                .into_any_element()
        } else {
            div().w(px(MORE_WIDTH)).flex_shrink_0().into_any_element()
        };
        div()
            .debug_selector(sel("row"))
            .w_full()
            .h(px(ROW_HEIGHT))
            .px(px(ROW_PAD))
            .pr(crate::ui::SCROLLBAR_GUTTER)
            .flex()
            .items_center()
            .gap(px(8.0))
            .border_b_1()
            .border_color(theme::border())
            // The add-on is under the MongoDB row, indented past its logo; a tool has its own icon.
            .child(if addon {
                div()
                    .w(px(28.0))
                    .flex_shrink_0()
                    .flex()
                    .justify_end()
                    .text_color(theme::text_faint())
                    .child("\u{21B3}")
                    .into_any_element()
            } else {
                tool_logo(item.kind)
            })
            .child(
                div()
                    .w(px(140.0))
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .truncate()
                            .text_size(px(13.0))
                            .text_color(theme::text())
                            .child(item.display_name.clone()),
                    )
                    .child(sub),
            )
            .child(middle)
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(ACTION_GAP))
                    .child(action)
                    .child(more),
            )
            .into_any_element()
    }
}
