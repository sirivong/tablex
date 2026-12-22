//! The Driver Manager tab. The list is a `uniform_list` of fixed-height rows;
//! clicks on a row (select, primary action, cancel) are hit-tested by ONE
//! mouse-down handler from the painted list bounds and the fixed row
//! geometry, like the results grid, so rows own no listeners. The `⋯` menu is
//! the official `DropdownMenu` on a plain button (its popover state exists
//! only for the visible rows).

use super::*;
use gpui_component::input::InputEvent;
use gpui_component::menu::PopupMenu;
use std::rc::Rc;
use gpui_component::progress::Progress;

pub(super) const ROW_HEIGHT: f32 = 56.0;
pub(super) const ROW_PAD: f32 = 12.0;
pub(super) const ACTION_WIDTH: f32 = 84.0;
pub(super) const ADDON_DRIVER_ACTION_WIDTH: f32 = 136.0;
/// The Vietnamese driver-first labels are longer.
const ADDON_DRIVER_ACTION_WIDTH_VI: f32 = 168.0;
pub(super) const MORE_WIDTH: f32 = 32.0;
pub(super) const ACTION_GAP: f32 = 6.0;
const BUTTON_HEIGHT: f32 = 28.0;
const DETAIL_WIDTH: f32 = 250.0;
/// The detail pane needs a list at least this wide beside it.
const LIST_MIN_WIDTH_WITH_DETAIL: f32 = 540.0;
/// Below this the state badge leaves its column and replaces the id line.
pub(super) const LIST_MIN_WIDTH_FOR_STATE_COLUMN: f32 = 640.0;
/// Width of everything in a row but the capability chips, with the state column.
const ROW_FIXED_WIDTH: f32 = 644.0;
/// Less room than this and the chips column stays empty.
const MIN_CHIP_BUDGET: f32 = 70.0;

/// A row of the list: a driver (index among the visible rows), the MongoDB Shell add-on, the
/// header of the Tools section, or a tool (index in the tools list).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListEntry {
    Driver(usize),
    Addon,
    ToolsHeader,
    Tool(usize),
}

/// What the list shows, in order: the visible drivers (the MongoDB Shell add-on right under the
/// MongoDB row), then the Tools section (header and tools). Built once per render and per event.
struct ListLayout {
    /// Visible drivers.
    drivers: usize,
    /// Position of the add-on row, when it is listed.
    addon_slot: Option<usize>,
    /// Indexes in `ToolsUi::items` of the tools the Tools section lists.
    tools: Vec<usize>,
}

impl ListLayout {
    fn drivers_end(&self) -> usize {
        self.drivers + usize::from(self.addon_slot.is_some())
    }

    fn len(&self) -> usize {
        self.drivers_end() + if self.tools.is_empty() { 0 } else { 1 + self.tools.len() }
    }

    fn entry(&self, position: usize) -> Option<ListEntry> {
        let end = self.drivers_end();
        if position >= end {
            return match position - end {
                _ if self.tools.is_empty() => None,
                0 => Some(ListEntry::ToolsHeader),
                n => self.tools.get(n - 1).map(|index| ListEntry::Tool(*index)),
            };
        }
        match self.addon_slot {
            Some(slot) if position == slot => Some(ListEntry::Addon),
            Some(slot) if position > slot => Some(ListEntry::Driver(position - 1)),
            _ => Some(ListEntry::Driver(position)),
        }
    }
}

/// Width of the add-on row's primary button: the driver-first labels are long.
pub(super) fn addon_action_width(action: ToolAction) -> f32 {
    match action {
        ToolAction::InstallDriverFirst | ToolAction::UpdateDriverFirst
            if crate::i18n::current() == crate::i18n::Locale::Vi =>
        {
            ADDON_DRIVER_ACTION_WIDTH_VI
        }
        ToolAction::InstallDriverFirst | ToolAction::UpdateDriverFirst => ADDON_DRIVER_ACTION_WIDTH,
        _ => ACTION_WIDTH,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RowHit {
    /// Install / Update / Enable / Retry / ✕.
    Primary,
    /// The `⋯` trigger: handled by its own popover.
    More,
    /// Anywhere else on the row: selects it.
    Row,
}

/// Which part of a row of `width` a point `(x, y)` (row-local) falls on, for a primary button of
/// `action_width`.
fn row_hit(width: f32, x: f32, y: f32, action_width: f32) -> RowHit {
    let from_right = width - x - f32::from(crate::ui::SCROLLBAR_GUTTER);
    let top = (ROW_HEIGHT - BUTTON_HEIGHT) / 2.0;
    let in_button_band = (top..=top + BUTTON_HEIGHT).contains(&y);
    if from_right < 0.0 || !in_button_band {
        return RowHit::Row;
    }
    if from_right < MORE_WIDTH {
        RowHit::More
    } else if (MORE_WIDTH + ACTION_GAP..MORE_WIDTH + ACTION_GAP + action_width).contains(&from_right)
    {
        RowHit::Primary
    } else {
        RowHit::Row
    }
}

/// How many of `chips` fit in `available` px; the rest become one "+N" chip.
/// Chip widths are estimated from the text (11 px type, 6 px padding).
fn visible_chip_count(chips: &[&str], available: f32) -> usize {
    const GAP: f32 = 4.0;
    const MORE_CHIP: f32 = 34.0;
    let width = |text: &str| text.chars().count() as f32 * 6.2 + 14.0 + GAP;
    let total: f32 = chips.iter().map(|text| width(text)).sum();
    if total <= available {
        return chips.len();
    }
    let mut used = MORE_CHIP;
    chips
        .iter()
        .take_while(|text| {
            used += width(text);
            used <= available
        })
        .count()
}

/// Brand art for a driver id: the assets the sidebar tree and the New Connection picker use for the kind that
/// driver serves.
fn driver_icon(id: &str) -> Option<&'static str> {
    crate::connections::ConnectionKind::from_persisted(id)
        .and_then(crate::app::navigator_ui::connection_brand_asset)
}

/// The art of a tool's row, in the slot and size of a driver's: the icon of what the tool is.
pub(super) fn tool_logo(kind: engine_driver_host::ToolKind) -> AnyElement {
    use engine_driver_host::ToolKind;
    let path = match kind {
        ToolKind::McpServer => "icons/plug.svg",
        ToolKind::SqlFormatter => "icons/wand-sparkles.svg",
        ToolKind::MongoShell => "icons/square-terminal.svg",
    };
    div()
        .debug_selector(|| "tool-list-logo".into())
        .w(px(28.0))
        .h(px(28.0))
        .flex()
        .items_center()
        .justify_center()
        .child(Icon::empty().path(path).size(px(22.0)).text_color(theme::text_muted()))
        .into_any_element()
}

fn driver_logo(row: &DriverRow) -> AnyElement {
    if let Some(asset) = driver_icon(&row.id) {
        return crate::brand_logo::brand_logo(asset, 28.0).into_any_element();
    }
    let initials: String = row.name.chars().take(2).collect();
    div()
        .w(px(28.0))
        .h(px(28.0))
        .rounded(px(6.0))
        .flex()
        .items_center()
        .justify_center()
        .bg(theme::surface())
        .border_1()
        .border_color(theme::border())
        .text_size(px(11.0))
        .text_color(theme::text_muted())
        .child(initials)
        .into_any_element()
}

/// An RFC 3339 time from the driver store (`2026-10-08T15:42:00Z`) in the local zone, as the Error Log writes
/// times; text that is not a time is shown as it is.
pub(super) fn local_time(stored: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(stored).map_or_else(
        |_| stored.to_owned(),
        |time| time.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string(),
    )
}

pub(super) fn chip(text: impl Into<gpui::SharedString>) -> Div {
    div()
        .px(px(6.0))
        .py(px(1.0))
        .rounded(px(4.0))
        .border_1()
        .border_color(theme::border())
        .text_size(px(11.0))
        .text_color(theme::text_muted())
        .child(text.into())
}

/// The header row of the list's Tools section (a list row high, like the rows it heads).
fn tools_header() -> AnyElement {
    div()
        .debug_selector(|| "driver-tools-header".into())
        .w_full()
        .h(px(ROW_HEIGHT))
        .px(px(ROW_PAD))
        .flex()
        .items_end()
        .pb(px(6.0))
        .border_b_1()
        .border_color(theme::border())
        .text_size(px(12.0))
        .text_color(theme::text_muted())
        .child(DriverFilter::Tools.label())
        .into_any_element()
}

pub(super) fn badge_element(badge: &Badge) -> Div {
    let (text, color) = match badge {
        Badge::Queued => (t!("driver_manager.badge_queued").into_owned(), theme::text_muted()),
        Badge::Disabled => (t!("driver_manager.badge_disabled").into_owned(), theme::warning()),
        Badge::Developer => (t!("driver_manager.badge_developer").into_owned(), theme::danger()),
        Badge::Installed => (t!("driver_manager.badge_installed").into_owned(), theme::success()),
        Badge::Update => (t!("driver_manager.badge_update").into_owned(), theme::accent()),
        Badge::Unavailable(reason) => (reason.clone(), theme::warning()),
    };
    div()
        .px(px(6.0))
        .py(px(1.0))
        .rounded(px(4.0))
        .bg(theme::surface())
        .text_size(px(11.0))
        .text_color(color)
        .child(text)
}

impl AppRoot {
    /// Creates the search box on first use and keeps the model's query in step.
    fn ensure_driver_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.driver_ui.search.is_some() {
            return;
        }
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t!("driver_manager.search_placeholder"))
        });
        cx.subscribe(
            &input,
            |this: &mut Self,
             input: gpui::Entity<InputState>,
             event: &InputEvent,
             cx: &mut Context<Self>| {
                if matches!(event, InputEvent::Change) {
                    let query = input.read(cx).value().to_string();
                    this.driver_ui.model.set_query(&query);
                    cx.notify();
                }
            },
        )
        .detach();
        self.driver_ui.search = Some(input);
    }

    /// The number a filter tab shows: the drivers it admits plus the tools its list holds (the free-standing
    /// ones under All and Tools, the ones with an update under Updates).
    pub(in crate::app) fn driver_filter_count(&self, filter: DriverFilter) -> usize {
        let ui = &self.driver_ui;
        match filter {
            DriverFilter::All => ui.model.count(filter) + ui.tools.standalone().count(),
            DriverFilter::Updates => ui.model.count(filter) + ui.tools.updates_available(),
            DriverFilter::Tools => ui.tools.standalone().count(),
            _ => ui.model.count(filter),
        }
    }

    /// Row and part under a window-space point, from the painted list bounds
    /// plus its scroll offset (the scheme of `grid_cell_at`).
    fn driver_row_at(&self, layout: &ListLayout, point: gpui::Point<gpui::Pixels>) -> Option<(usize, RowHit)> {
        let (bounds, offset) = {
            let state = self.driver_ui.list_scroll.0.borrow();
            (state.base_handle.bounds(), state.base_handle.offset())
        };
        if !bounds.contains(&point) {
            return None;
        }
        let y = f32::from(point.y - bounds.origin.y - offset.y);
        let position = (y / ROW_HEIGHT) as usize;
        if y < 0.0 || position >= layout.len() {
            return None;
        }
        let x = f32::from(point.x - bounds.origin.x);
        // The add-on's button may be wider than a driver's (it can say "Install MongoDB driver first").
        let tool = match layout.entry(position) {
            Some(ListEntry::Addon) => Some(self.driver_ui.tools.shell_item()?),
            Some(ListEntry::Tool(index)) => self.driver_ui.tools.items.get(index),
            _ => None,
        };
        let action_width = tool
            .and_then(|item| self.tool_primary(item))
            .map_or(ACTION_WIDTH, addon_action_width);
        Some((
            position,
            row_hit(
                f32::from(bounds.size.width),
                x,
                y - position as f32 * ROW_HEIGHT,
                action_width,
            ),
        ))
    }

    /// Where the MongoDB Shell add-on's row sits: right under the MongoDB driver's row, when the
    /// catalog (or an install) knows the add-on and that row is listed.
    fn addon_slot(&self) -> Option<usize> {
        self.driver_ui.tools.shell_item()?;
        (0..self.driver_ui.model.visible_len())
            .find(|position| {
                self.driver_ui
                    .model
                    .visible_row(*position)
                    .is_some_and(|row| row.id == engine_driver_host::MONGODB_DRIVER_ID)
            })
            .map(|position| position + 1)
    }

    /// The rows of the list for the filter in force: the Tools section holds the free-standing
    /// tools under All, the tools with an update (add-ons too, so no add-on update is hidden)
    /// under Updates, and the add-on sits under the MongoDB row except under Updates.
    fn list_layout(&self) -> ListLayout {
        let ui = &self.driver_ui;
        let filter = ui.model.filter();
        let query = ui.model.query();
        let listed = |item: &engine_driver_host::ToolCatalogItem| match filter {
            DriverFilter::All => !item.kind.is_addon(),
            DriverFilter::Updates => ToolsUi::is_updatable(item),
            _ => false,
        };
        ListLayout {
            drivers: ui.model.visible_len(),
            addon_slot: if filter == DriverFilter::Updates { None } else { self.addon_slot() },
            tools: ui
                .tools
                .items
                .iter()
                .enumerate()
                .filter(|(_, item)| listed(item) && super::tools_view::tool_matches(item, query))
                .map(|(index, _)| index)
                .collect(),
        }
    }

    /// The button a tool's row of the list shows, if any (Remove is in its menu).
    fn tool_primary(&self, item: &engine_driver_host::ToolCatalogItem) -> Option<ToolAction> {
        let need = if item.kind.is_addon() { self.addon_need(item) } else { None };
        addon_actions(item, self.driver_ui.tools.job_of(item.id.as_str()), need.as_ref())
            .into_iter()
            .find(|action| *action != ToolAction::Uninstall)
    }

    fn run_primary_driver_action(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(row) = self.driver_ui.model.row(id) else {
            return;
        };
        let job = self.driver_ui.queue.job(id);
        let stale = self.driver_sessions(id).iter().any(|session| session.stale);
        let Some(action) = row_action(row, job, stale) else {
            return;
        };
        let entry = row.entry.clone();
        // Retry installs the catalog's CURRENT entry, never the one stored with the failed job (the
        // catalog may have been re-read under another policy or the build withdrawn since).
        let offered = entry
            .clone()
            .filter(|_| !matches!(row.status, RowStatus::Unavailable(_)));
        let retry = job.map(|job| (job.kind, offered));
        match (action, entry) {
            (PrimaryAction::Install, Some(entry)) => {
                self.enqueue_driver_install(entry, JobKind::Install, cx);
            }
            (PrimaryAction::Update, Some(entry)) => {
                self.enqueue_driver_install(entry, JobKind::Update, cx);
            }
            (PrimaryAction::Retry, _) => {
                self.driver_ui.queue.dismiss(id);
                if let Some((kind, Some(entry))) = retry {
                    self.enqueue_driver_install(entry, kind, cx);
                }
            }
            (PrimaryAction::Enable, _) => self.set_driver_disabled(id.to_string(), false, cx),
            (PrimaryAction::Cancel, _) => self.cancel_driver_install(id, cx),
            (PrimaryAction::Reconnect, _) => self.reconnect_stale_sessions(id, cx),
            _ => {}
        }
        cx.notify();
    }

    pub(in crate::app) fn render_driver_manager(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.ensure_driver_search(window, cx);
        if std::mem::take(&mut self.driver_ui.scenario_prompt_pending) {
            self.open_missing_driver_dialog(cx);
        }
        let sidebar = if self.shell.sidebar_collapsed {
            0.0
        } else {
            self.shell.sidebar_width
        };
        let inner_width = f32::from(window.viewport_size().width) - sidebar - 32.0;
        let has_selection = self
            .driver_ui
            .selected
            .as_deref()
            .is_some_and(|id| self.driver_ui.model.row(id).is_some());
        let tools_tab = self.driver_ui.model.filter() == DriverFilter::Tools;
        let show_detail = !tools_tab
            && has_selection
            && inner_width - DETAIL_WIDTH - 12.0 >= LIST_MIN_WIDTH_WITH_DETAIL;
        let list_width = if show_detail {
            inner_width - DETAIL_WIDTH - 12.0
        } else {
            inner_width
        };
        self.driver_ui.list_width = list_width;
        let ui = &self.driver_ui;
        let search = ui.search.clone();

        let toolbar = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(
                div()
                    .debug_selector(|| "driver-search".into())
                    .flex_1()
                    .children(search.map(|state| Input::new(&state))),
            )
            .child(
                Button::new("driver-check-updates")
                    .debug_selector(|| "driver-check-updates".into())
                    .label(t!("driver_manager.check_updates"))
                    .compact()
                    .loading(ui.catalog_task.is_some())
                    .on_click(cx.listener(|this, _, _, cx| this.refresh_driver_catalog(cx))),
            )
            .child({
                let root = cx.entity().downgrade();
                let developer_mode = ui.developer_mode;
                Button::new("driver-more-actions")
                    .debug_selector(|| "driver-more-actions".into())
                    .label("\u{22EF}")
                    .compact()
                    .ghost()
                    .dropdown_menu(move |menu, _, _| {
                        let root = root.clone();
                        let import_root = root.clone();
                        menu.item(PopupMenuItem::new(t!("driver_manager.menu_import")).icon(menu_icon(Lucide::Download)).on_click(
                            move |_, _, app| {
                                let _ =
                                    import_root.update(app, |this, cx| this.import_local_driver(cx));
                            },
                        ))
                        .item(
                            PopupMenuItem::new(t!("driver_manager.menu_developer"))
                                .checked(developer_mode)
                                .on_click(move |_, window, app| {
                                    let _ = root.update(app, |this, cx| {
                                        this.request_developer_mode(window, cx)
                                    });
                                }),
                        )
                    })
            });

        // The banner is about drivers (Update all, Cancel all): not on the Tools tab.
        let banner = (!tools_tab).then(|| self.render_driver_banner(cx)).flatten();
        let developer_banner = self.render_developer_banner();
        let source_banner = self.render_catalog_source_banner();
        let chips = div().flex().flex_wrap().gap(px(6.0)).children(DriverFilter::CHIPS.map(|filter| {
            let active = ui.model.filter() == filter;
            let label = format!("{} {}", filter.label(), self.driver_filter_count(filter));
            Button::new(filter.selector())
                .debug_selector(move || filter.selector().into())
                .label(label)
                .compact()
                .ghost()
                .selected(active)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.driver_ui.model.set_filter(filter);
                    cx.notify();
                }))
        }));

        let error_line = ui.catalog_error.as_ref().map(|error| {
            div()
                .debug_selector(|| "driver-catalog-error".into())
                .text_size(px(12.0))
                .text_color(theme::danger())
                .child(error.clone())
        });
        let body: AnyElement = if tools_tab {
            self.render_driver_tools(cx)
        } else if self.list_layout().len() == 0 {
            div()
                .debug_selector(|| "driver-empty".into())
                .text_color(theme::text_muted())
                .child(if !ui.installed_loaded || ui.catalog_task.is_some() {
                    t!("driver_manager.loading")
                } else if ui.model.rows().is_empty() {
                    t!("driver_manager.none_available")
                } else if ui.model.filter() == DriverFilter::Updates && ui.model.query().is_empty() {
                    t!("driver_manager.updates_none")
                } else {
                    t!("driver_manager.none_match")
                })
                .into_any_element()
        } else {
            self.render_driver_list(cx)
        };

        let detail = show_detail.then(|| self.render_driver_detail(cx));
        let footer = self.render_driver_footer(cx);
        div()
            .debug_selector(|| "driver-manager".into())
            .size_full()
            .p(px(16.0))
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(toolbar)
            .children(developer_banner)
            .children(source_banner)
            .children(banner)
            .child(chips)
            .children(error_line)
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .border_t_1()
                            .border_color(theme::border())
                            .child(body),
                    )
                    .children(detail),
            )
            .child(footer)
            .into_any_element()
    }

    /// Names the catalog in use when it is not the official one (a custom URL, or a local file).
    fn render_catalog_source_banner(&self) -> Option<AnyElement> {
        let text = match &self.driver_ui.catalog_source {
            crate::drivers::CatalogSource::Official => return None,
            crate::drivers::CatalogSource::Url(url) => {
                t!("driver_manager.catalog_source_url", source = url).into_owned()
            }
            crate::drivers::CatalogSource::LocalFile(path) => {
                t!("driver_manager.catalog_source_file", source = path).into_owned()
            }
        };
        Some(
            div()
                .debug_selector(|| "driver-catalog-source".into())
                .px(px(12.0))
                .py(px(6.0))
                .rounded(px(6.0))
                .border_1()
                .border_color(theme::warning())
                .bg(theme::surface())
                .text_size(px(13.0))
                .truncate()
                .child(text)
                .into_any_element(),
        )
    }

    /// The persistent warning while the trust checks are lowered.
    fn render_developer_banner(&self) -> Option<AnyElement> {
        let ui = &self.driver_ui;
        if ui.policy != TrustPolicy::Developer {
            return None;
        }
        let how = if ui.developer_mode {
            t!("driver_manager.developer_off_hint")
        } else {
            t!("driver_manager.developer_env_hint")
        };
        Some(
            div()
                .debug_selector(|| "driver-developer-banner".into())
                .flex()
                .items_center()
                .gap(px(8.0))
                .px(px(12.0))
                .py(px(6.0))
                .rounded(px(6.0))
                .border_1()
                .border_color(theme::warning())
                .bg(theme::surface())
                .text_size(px(13.0))
                .child(div().text_color(theme::warning()).child(t!("driver_manager.menu_developer")))
                .child(div().flex_1().min_w_0().truncate().child(
                    t!("driver_manager.developer_banner", how = how).into_owned(),
                ))
                .into_any_element(),
        )
    }

    fn render_driver_banner(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let ui = &self.driver_ui;
        let (text, button) = if let Some((finished, total)) = ui.queue.batch_counter() {
            (
                t!("driver_manager.updating_drivers", finished = finished, total = total).into_owned(),
                Button::new("driver-cancel-all")
                    .debug_selector(|| "driver-cancel-all".into())
                    .label(t!("driver_manager.cancel_all"))
                    .compact()
                    .on_click(cx.listener(|this, _, _, cx| this.cancel_all_driver_installs(cx))),
            )
        } else if ui.pending_updates() > 0 {
            // Drivers and tools, as the Updates tab and the notice count them.
            (
                ui.updates_banner().unwrap_or_default(),
                Button::new("driver-update-all")
                    .debug_selector(|| "driver-update-all".into())
                    .label(t!("driver_manager.update_all"))
                    .compact()
                    .primary()
                    .on_click(cx.listener(|this, _, _, cx| this.update_all(cx))),
            )
        } else {
            return None;
        };
        Some(
            div()
                .debug_selector(|| "driver-banner".into())
                .flex()
                .items_center()
                .gap(px(8.0))
                .px(px(12.0))
                .py(px(6.0))
                .rounded(px(6.0))
                .bg(theme::accent_surface())
                .child(div().flex_1().min_w_0().truncate().text_size(px(13.0)).child(text))
                .child(button)
                .into_any_element(),
        )
    }

    fn render_driver_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let rows = uniform_list(
            "driver-rows",
            self.list_layout().len(),
            cx.processor(move |this, range: Range<usize>, _window, cx| {
                let root = cx.entity().downgrade();
                let layout = this.list_layout();
                range
                    .filter_map(|position| match layout.entry(position)? {
                        ListEntry::Driver(index) => {
                            let row = this.driver_ui.model.visible_row(index)?;
                            Some(this.render_driver_row(index, row, &root))
                        }
                        ListEntry::Addon => {
                            let item = this.driver_ui.tools.shell_item()?;
                            Some(this.render_tool_row(position, item, &root))
                        }
                        ListEntry::ToolsHeader => Some(tools_header()),
                        ListEntry::Tool(index) => {
                            let item = this.driver_ui.tools.items.get(index)?;
                            Some(this.render_tool_row(position, item, &root))
                        }
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .flex_1()
        .min_h_0()
        .track_scroll(&self.driver_ui.list_scroll);
        div()
            .id("driver-list")
            .debug_selector(|| "driver-list".into())
            // A line closes the list under its last (maybe cut) row, as the rows' own lines separate them.
            .border_b_1()
            .border_color(theme::border())
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    let layout = this.list_layout();
                    let Some((position, hit)) = this.driver_row_at(&layout, event.position) else {
                        return;
                    };
                    let index = match layout.entry(position) {
                        Some(ListEntry::Driver(index)) => index,
                        Some(entry @ (ListEntry::Addon | ListEntry::Tool(_))) => {
                            let item = match entry {
                                ListEntry::Tool(index) => this.driver_ui.tools.items.get(index),
                                _ => this.driver_ui.tools.shell_item(),
                            };
                            if let Some(item) = item.filter(|_| hit == RowHit::Primary) {
                                if let Some(action) = this.tool_primary(item) {
                                    let id = item.id.clone();
                                    this.run_tool_action_of(&id, action, cx);
                                }
                            }
                            cx.notify();
                            return;
                        }
                        Some(ListEntry::ToolsHeader) | None => return,
                    };
                    let Some(id) = this
                        .driver_ui
                        .model
                        .visible_row(index)
                        .map(|row| row.id.clone())
                    else {
                        return;
                    };
                    this.driver_ui.selected = Some(id.clone());
                    if hit == RowHit::Primary {
                        this.run_primary_driver_action(&id, cx);
                    }
                    cx.notify();
                }),
            )
            .child(rows)
            .child(Scrollbar::vertical(&self.driver_ui.list_scroll))
            .into_any_element()
    }

    fn render_driver_row(
        &self,
        position: usize,
        row: &DriverRow,
        root: &gpui::WeakEntity<Self>,
    ) -> AnyElement {
        let ui = &self.driver_ui;
        let job = ui.queue.job(&row.id);
        let selected = ui.selected.as_deref() == Some(row.id.as_str());
        let sessions = self.driver_sessions(&row.id);
        let list_width = ui.list_width;
        let state_column = list_width >= LIST_MIN_WIDTH_FOR_STATE_COLUMN;
        let chip_budget = list_width - ROW_FIXED_WIDTH;
        let badge = badge_for(row, job);
        let shown_chips = visible_chip_count(&row.chips, chip_budget);
        let id = row.id.clone();

        let sub = match job.map(|job| &job.state) {
            Some(InstallState::Failed(failure)) => div()
                .debug_selector({
                    let id = id.clone();
                    move || format!("driver-error-{id}")
                })
                .truncate()
                .text_size(px(11.0))
                .text_color(theme::danger())
                .child(format!("{}: {}", failure.code, failure.message)),
            _ => {
                let stale = sessions.iter().filter(|session| session.stale).count();
                let mut text = row.id.clone();
                if stale > 0 {
                    text = t!(
                        "driver_manager.row_stale",
                        id = row.id,
                        count = stale,
                        version = self
                            .stale_session_version(&row.id)
                            .unwrap_or_else(|| t!("driver_manager.older_version").into_owned())
                    )
                    .into_owned();
                } else if sessions.len() == 1 {
                    text = t!("driver_manager.row_sessions_one", id = row.id).into_owned();
                } else if !sessions.is_empty() {
                    text = t!("driver_manager.row_sessions_other", id = row.id, count = sessions.len()).into_owned();
                }
                match (&badge, state_column) {
                    (Some(badge), false) if stale == 0 => div().flex().child(
                        badge_element(badge).truncate().debug_selector({
                            let id = id.clone();
                            move || format!("driver-badge-{id}")
                        }),
                    ),
                    _ => div().truncate().text_size(px(11.0)).text_color(theme::text_muted()).child(text),
                }
            }
        };

        let middle = match job.map(|job| &job.state) {
            Some(state) if state.is_running() => {
                let (done, total) = match state {
                    InstallState::Downloading { bytes, total } => (*bytes, *total),
                    _ => {
                        let total = row.size_bytes.unwrap_or(0);
                        (total, total)
                    }
                };
                let percent = (state.fraction() * 100.0).round() as u32;
                let step = if job.is_some_and(InstallJob::cancelling) {
                    t!("driver_manager.step_cancelling")
                } else {
                    state.step_label()
                };
                div()
                    .debug_selector({
                        let id = id.clone();
                        move || format!("driver-progress-{id}")
                    })
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .child(Progress::new(("driver-bar", position)).value(state.fraction() * 100.0))
                    .child(
                        div()
                            .truncate()
                            .text_size(px(11.0))
                            .text_color(theme::text_muted())
                            .child(format!(
                                "{percent}% \u{00B7} {} \u{00B7} {step}",
                                format_size_pair(done, total)
                            )),
                    )
                    .into_any_element()
            }
            _ => {
                let (current, target) = version_text(row);
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .w(px(112.0))
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_size(px(12.0))
                            .text_color(theme::text())
                            .child(current)
                            .children(target.map(|target| {
                                div()
                                    .text_color(theme::accent())
                                    .child(format!("\u{2192} {target}"))
                            })),
                    )
                    .child(
                        div()
                            .w(px(52.0))
                            .flex_shrink_0()
                            .text_size(px(12.0))
                            .text_color(theme::text_muted())
                            .child(row.size_bytes.map_or(String::new(), format_size)),
                    )
                    .when(state_column, |this| {
                        this.child(
                            div()
                                .w(px(100.0))
                                .flex_shrink_0()
                                .flex()
                                .overflow_hidden()
                                .children(badge.as_ref().map(|badge| {
                                    badge_element(badge).debug_selector({
                                        let id = id.clone();
                                        move || format!("driver-badge-{id}")
                                    })
                                })),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .items_center()
                            .gap(px(4.0))
                            .when(chip_budget >= MIN_CHIP_BUDGET, |this| {
                                this.children(row.chips.iter().take(shown_chips).map(|text| chip(*text)))
                                    .children((shown_chips < row.chips.len()).then(|| {
                                        chip(format!("+{}", row.chips.len() - shown_chips))
                                    }))
                            }),
                    )
                    .into_any_element()
            }
        };

        let action = match row_action(row, job, sessions.iter().any(|session| session.stale)) {
            Some(action) => {
                let button = Button::new(("driver-action", position)).compact();
                let button = match action {
                    PrimaryAction::Install => button.label(t!("driver_manager.action_install")).primary(),
                    PrimaryAction::Update => button.label(t!("driver_manager.action_update")).primary(),
                    PrimaryAction::Retry => button.label(t!("driver_manager.action_retry")).primary(),
                    PrimaryAction::Enable => button.label(t!("driver_manager.action_enable")),
                    PrimaryAction::Reconnect => button.label(t!("driver_manager.action_reconnect")),
                    PrimaryAction::Cancel => button
                        .icon(Icon::default().path("icons/close.svg").size(px(12.0)))
                        .ghost(),
                };
                div()
                    .debug_selector({
                        let id = id.clone();
                        move || format!("driver-action-{id}")
                    })
                    .w(px(ACTION_WIDTH))
                    .flex_shrink_0()
                    .flex()
                    .justify_end()
                    .child(button.w(px(ACTION_WIDTH)))
                    .into_any_element()
            }
            None => div().w(px(ACTION_WIDTH)).flex_shrink_0().into_any_element(),
        };

        let more = if row.is_installed() {
            let (root, id_for_menu) = (root.clone(), id.clone());
            let (disabled, has_previous, can_reinstall) = (
                row.disabled,
                row.record
                    .as_ref()
                    .is_some_and(|record| record.previous_version.is_some()),
                row.entry.is_some(),
            );
            div()
                .w(px(MORE_WIDTH))
                .flex_shrink_0()
                .child(
                    Button::new(("driver-more", position))
                        .debug_selector({
                            let id = id.clone();
                            move || format!("driver-more-{id}")
                        })
                        .label("\u{22EF}")
                        .compact()
                        .ghost()
                        .w(px(MORE_WIDTH))
                        .dropdown_menu(move |menu, _, _| {
                            driver_menu(menu, &root, &id_for_menu, disabled, has_previous, can_reinstall)
                        }),
                )
                .into_any_element()
        } else {
            div().w(px(MORE_WIDTH)).flex_shrink_0().into_any_element()
        };

        div()
            .debug_selector({
                let id = id.clone();
                move || format!("driver-row-{id}")
            })
            .w_full()
            .h(px(ROW_HEIGHT))
            .px(px(ROW_PAD))
            // The `⋯` button ends the row: clear of the list's scrollbar.
            .pr(crate::ui::SCROLLBAR_GUTTER)
            .flex()
            .items_center()
            .gap(px(8.0))
            .border_b_1()
            .border_color(theme::border())
            .when(selected, |this| this.bg(theme::selected()))
            .child(driver_logo(row))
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
                            .child(row.name.clone()),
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

    fn render_driver_detail(&self, cx: &mut Context<Self>) -> AnyElement {
        let ui = &self.driver_ui;
        let Some(row) = ui.selected.as_deref().and_then(|id| ui.model.row(id)) else {
            return div().into_any_element();
        };
        let id = row.id.clone();
        let sessions = self.driver_sessions(&row.id);
        let stale = sessions.iter().filter(|session| session.stale).count();
        let kv = |label: std::borrow::Cow<'static, str>, value: String| {
            div()
                .flex()
                .gap(px(8.0))
                .text_size(px(12.0))
                .child(div().w(px(76.0)).flex_shrink_0().text_color(theme::text_muted()).child(label))
                .child(div().flex_1().min_w_0().text_color(theme::text()).child(value))
        };
        let record = row.record.as_ref();
        let active_line = match (&row.installed_version, stale) {
            (Some(version), 0) => t!("driver_manager.detail_active", version = version).into_owned(),
            (Some(version), n) => {
                let old = self
                    .stale_session_version(&row.id)
                    .unwrap_or_else(|| t!("driver_manager.older_version").into_owned());
                if n == 1 {
                    t!("driver_manager.detail_active_stale_one", version = version, old = old).into_owned()
                } else {
                    t!("driver_manager.detail_active_stale_other", version = version, count = n, old = old)
                        .into_owned()
                }
            }
            (None, _) => t!("driver_manager.not_installed").into_owned(),
        };
        div()
            .debug_selector(|| "driver-detail".into())
            .w(px(DETAIL_WIDTH))
            .flex_shrink_0()
            .h_full()
            .min_h_0()
            .overflow_y_scrollbar()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .p(px(12.0))
            .rounded(px(6.0))
            .border_1()
            .border_color(theme::border())
            .child(div().text_size(px(15.0)).text_color(theme::text()).child(row.name.clone()))
            .child(
                div()
                    .debug_selector(|| "driver-detail-active".into())
                    .text_size(px(12.0))
                    .text_color(theme::text_muted())
                    .child(active_line),
            )
            .when(stale > 0, |this| {
                let id = id.clone();
                this.child(
                    Button::new("driver-reconnect-stale")
                        .debug_selector(|| "driver-reconnect-stale".into())
                        .label(t!("driver_manager.reconnect_them"))
                        .compact()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.reconnect_stale_sessions(&id, cx);
                        })),
                )
            })
            .children(row.entry.as_ref().and_then(|entry| entry.description.clone()).map(|text| {
                div().text_size(px(12.0)).text_color(theme::text_muted()).child(text)
            }))
            .child(kv(t!("driver_manager.detail_size"), row.size_bytes.map_or("\u{2014}".into(), format_size)))
            .child(kv(
                t!("driver_manager.detail_category"),
                row.category.map_or("\u{2014}".into(), |category| {
                    DriverFilter::Category(category).label().into_owned()
                }),
            ))
            .child(kv(
                "ABI".into(),
                record
                    .map(|record| record.app_abi_version)
                    .or(row.entry.as_ref().map(|entry| entry.app_abi_version))
                    .map_or("\u{2014}".into(), |abi| abi.to_string()),
            ))
            // Before the long rows (source, path): a short window scrolls those, not this.
            // The label over the chips, so a long name ("metadata.table_properties") has the pane's width, and each
            // chip is whole (it wraps to the next line as one; one wider than the pane is cut with an ellipsis).
            .child(
                div()
                    .debug_selector(|| "driver-detail-capabilities".into())
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .text_size(px(12.0))
                    .child(div().text_color(theme::text_muted()).child(t!("driver_manager.detail_capabilities")))
                    .child(div().flex().flex_wrap().gap(px(4.0)).children(if row.features.is_empty() {
                        vec![div().text_color(theme::text()).child("\u{2014}")]
                    } else {
                        row.features
                            .iter()
                            .enumerate()
                            .map(|(index, feature)| {
                                chip(feature.clone())
                                    .debug_selector(move || format!("driver-detail-capability-{index}"))
                                    .max_w_full()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                            })
                            .collect()
                    })),
            )
            .child(kv(
                t!("driver_manager.detail_signed_by"),
                match record.map(|record| record.team_id.as_str()).or(row.entry.as_ref().map(|e| e.team_id.as_str())) {
                    Some("") if row.developer => t!("driver_manager.signed_none_developer").into_owned(),
                    Some("") => t!("driver_manager.signed_none_catalog").into_owned(),
                    Some(team) => t!("driver_prompt.signer_team", team = team).into_owned(),
                    None => "\u{2014}".into(),
                },
            ))
            .child(kv(
                t!("driver_manager.detail_license"),
                record
                    .map(|record| record.license.clone())
                    .or(row.entry.as_ref().map(|entry| entry.license.clone()))
                    .unwrap_or_else(|| "\u{2014}".into()),
            ))
            .child(kv(
                t!("driver_manager.detail_source"),
                record
                    .map(|record| record.source_repo.clone())
                    .or(row.entry.as_ref().map(|entry| entry.source_repo.clone()))
                    .unwrap_or_else(|| "\u{2014}".into()),
            ))
            .children(record.map(|record| kv(t!("driver_manager.detail_installed"), local_time(&record.installed_at))))
            .children(record.map(|record| kv(t!("driver_manager.detail_path"), record.path.display().to_string())))
            .children(
                record
                    .and_then(|record| record.previous_version.clone())
                    .map(|previous| kv(t!("driver_manager.detail_previous"), previous)),
            )
            .children(
                row.entry
                    .as_ref()
                    .and_then(|entry| entry.release_notes_url.clone())
                    .map(|url| {
                        Button::new("driver-release-notes")
                            .label(t!("driver_manager.release_notes"))
                            .compact()
                            .link()
                            .on_click(move |_, _, cx| cx.open_url(&url))
                    }),
            )
            // Scrolled to its end, the last row has room under it (the padding of a scrolling box is not scrolled).
            .child(div().flex_shrink_0().h(px(12.0)))
            .into_any_element()
    }

    fn render_driver_footer(&self, cx: &mut Context<Self>) -> AnyElement {
        let ui = &self.driver_ui;
        let busy = ui.queue.active_count() > 0 || ui.op_task.is_some();
        div()
            .debug_selector(|| "driver-footer".into())
            .flex()
            .items_center()
            .gap(px(8.0))
            .text_size(px(12.0))
            .text_color(theme::text_muted())
            .child(
                div().flex_1().truncate().child(match &ui.op_status {
                    Some(status) if ui.op_refused => t!("driver_manager.op_busy", status = status).into_owned(),
                    Some(status) => status.clone(),
                    None => t!(
                        "driver_manager.footer_sizes",
                        installed = format_size(ui.storage.installed_bytes),
                        cache = format_size(ui.storage.cache_bytes)
                    )
                    .into_owned(),
                }),
            )
            .child(
                Button::new("driver-clear-cache")
                    .debug_selector(|| "driver-clear-cache".into())
                    .label(t!("driver_manager.clear_cache", size = format_size(ui.storage.cache_bytes)).into_owned())
                    .compact()
                    .ghost()
                    .disabled(ui.storage.cache_bytes == 0 || busy)
                    // Disabled only for a reason the user can see: nothing to clear, or an operation is running.
                    .when(busy && ui.storage.cache_bytes > 0, |button| button.tooltip(t!("driver_manager.clear_cache_busy")))
                    .on_click(cx.listener(|this, _, _, cx| this.clear_driver_download_cache(cx))),
            )
            .into_any_element()
    }
}

/// The `⋯` menu of an installed driver.
fn driver_menu(
    menu: PopupMenu,
    root: &gpui::WeakEntity<AppRoot>,
    id: &str,
    disabled: bool,
    has_previous: bool,
    can_reinstall: bool,
) -> PopupMenu {
    type MenuAction = Rc<dyn Fn(&mut AppRoot, &mut Window, &mut Context<AppRoot>)>;
    let item = |label: std::borrow::Cow<'static, str>, icon: Lucide, run: MenuAction| {
        let root = root.clone();
        PopupMenuItem::new(label).icon(menu_icon(icon)).on_click(move |_, window, app| {
            let _ = root.update(app, |this, cx| run(this, window, cx));
        })
    };
    let (toggle, remove, reinstall, rollback, reveal, copy) = (id.to_string(), id.to_string(), id.to_string(), id.to_string(), id.to_string(), id.to_string());
    menu.item(if disabled {
        item(t!("driver_manager.action_enable"), Lucide::Power, Rc::new(move |this, _, cx| this.set_driver_disabled(toggle.clone(), false, cx)))
    } else {
        item(t!("driver_manager.menu_disable"), Lucide::PowerOff, Rc::new(move |this, window, cx| this.request_driver_removal(toggle.clone(), false, window, cx)))
    })
    .item(item(t!("driver_manager.action_uninstall"), Lucide::Trash, Rc::new(move |this, window, cx| this.request_driver_removal(remove.clone(), true, window, cx))))
    .item(
        item(t!("driver_manager.menu_reinstall"), Lucide::RefreshCw, Rc::new(move |this, _, cx| {
            let entry = this.driver_ui.model.row(&reinstall).and_then(|row| row.entry.clone());
            if let Some(entry) = entry {
                this.enqueue_driver_install(entry, JobKind::Reinstall, cx);
            }
        }))
        .disabled(!can_reinstall),
    )
    .item(
        item(t!("driver_manager.menu_rollback"), Lucide::Undo2, Rc::new(move |this, window, cx| this.request_driver_rollback(rollback.clone(), window, cx)))
            .disabled(!has_previous),
    )
    .separator()
    .item(item(t!("driver_manager.menu_show_in_finder"), Lucide::FolderOpen, Rc::new(move |this, _, cx| this.reveal_driver(&reveal, cx))))
    .item(item(t!("driver_manager.menu_copy_details"), Lucide::Copy, Rc::new(move |this, _, cx| this.copy_driver_details(&copy, cx))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stored_time_shows_as_local_date_and_time_and_other_text_as_it_is() {
        let shown = local_time("2026-10-08T15:42:00Z");
        assert!(!shown.contains('T') && !shown.contains('Z'), "{shown}");
        assert_eq!(shown.len(), "2026-10-08 15:42".len(), "{shown}");
        assert!(shown.starts_with("2026-10-0"), "{shown}");
        assert_eq!(local_time("a while ago"), "a while ago");
    }

    #[test]
    fn row_hits_map_the_fixed_action_slots_from_the_right_edge() {
        let width = 800.0;
        let mid_y = ROW_HEIGHT / 2.0;
        let right = f32::from(crate::ui::SCROLLBAR_GUTTER);
        // Rightmost slot is the `⋯` trigger, left of it the primary button.
        assert_eq!(row_hit(width, width - right - 5.0, mid_y, ACTION_WIDTH), RowHit::More);
        let primary_x = width - right - MORE_WIDTH - ACTION_GAP - ACTION_WIDTH / 2.0;
        assert_eq!(row_hit(width, primary_x, mid_y, ACTION_WIDTH), RowHit::Primary);
        // The gap, the right padding and everything left of the button select the row.
        assert_eq!(row_hit(width, width - right - MORE_WIDTH - 2.0, mid_y, ACTION_WIDTH), RowHit::Row);
        assert_eq!(row_hit(width, width - 4.0, mid_y, ACTION_WIDTH), RowHit::Row);
        assert_eq!(row_hit(width, 100.0, mid_y, ACTION_WIDTH), RowHit::Row);
        // Above / below the button band is the row, not the button.
        assert_eq!(row_hit(width, primary_x, 2.0, ACTION_WIDTH), RowHit::Row);
        assert_eq!(row_hit(width, primary_x, ROW_HEIGHT - 2.0, ACTION_WIDTH), RowHit::Row);
    }

    #[test]
    fn the_list_runs_drivers_then_the_add_on_under_mongodb_then_the_tools_section() {
        let layout = ListLayout { drivers: 3, addon_slot: Some(2), tools: vec![4, 1] };
        assert_eq!(layout.len(), 4 + 3);
        let entries: Vec<_> = (0..8).map(|position| layout.entry(position)).collect();
        assert_eq!(
            entries,
            [
                Some(ListEntry::Driver(0)),
                Some(ListEntry::Driver(1)),
                Some(ListEntry::Addon),
                Some(ListEntry::Driver(2)),
                Some(ListEntry::ToolsHeader),
                Some(ListEntry::Tool(4)),
                Some(ListEntry::Tool(1)),
                None,
            ]
        );
        // No tools: no header; no add-on: the drivers are the whole list.
        let bare = ListLayout { drivers: 2, addon_slot: None, tools: Vec::new() };
        assert_eq!((bare.len(), bare.entry(1), bare.entry(2)), (2, Some(ListEntry::Driver(1)), None));
        let only_tools = ListLayout { drivers: 0, addon_slot: None, tools: vec![0] };
        assert_eq!((only_tools.entry(0), only_tools.entry(1)), (Some(ListEntry::ToolsHeader), Some(ListEntry::Tool(0))));
    }

    #[test]
    fn chips_that_do_not_fit_collapse_into_a_plus_n() {
        let chips = ["navigator", "sql", "arrow", "cancel", "edit"];
        assert_eq!(visible_chip_count(&chips, 1000.0), 5, "all fit");
        assert_eq!(visible_chip_count(&chips, 0.0), 0, "no room: only the +N chip");
        let some = visible_chip_count(&chips, 200.0);
        assert!(some > 0 && some < 5, "{some}");
        assert_eq!(visible_chip_count(&[], 10.0), 0);
    }

    #[test]
    fn every_catalog_driver_has_brand_art_or_a_monogram() {
        for id in ["postgresql", "mysql", "mariadb", "sqlite", "mongodb", "redis", "clickhouse", "duckdb", "mssql"] {
            let asset = driver_icon(id).unwrap_or_else(|| panic!("{id} has art"));
            assert!(crate::assets::asset(asset).is_some(), "{asset} is registered");
        }
        // The art of the sidebar and the picker (SQL Server once showed a monogram: its id is `mssql`).
        assert_eq!(driver_icon("mssql"), Some("icons/sql-server.svg"));
        assert_eq!(driver_icon("mysql"), Some("icons/mysql-mark.svg"));
        assert_eq!(driver_icon("db2"), Some("icons/db2.svg"));
        assert_eq!(driver_icon("firebird"), Some("icons/firebird.svg"));
        assert_eq!(driver_icon("trino"), Some("icons/trino.svg"));
        assert_eq!(driver_icon("unknown-db"), None);
    }
}
