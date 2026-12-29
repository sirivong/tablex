//! What a stage card shows of its output besides the documents themselves: the view (List, JSON, Table) and the
//! place (beside the editor, below it, or one window with the output of the selected stage).
//!
//! The view is each stage's own (`TabUi::stage_views`); the place is per Aggregate tab (`TabUi::stage_place`) and
//! applies to every card of it, as the Results header's place menu does for the Run output. Nothing here is saved: like the Results
//! place of a tab, a new session starts at List and Auto.
//!
//! The Table is gpui-component's `DataTable` (rows and columns are virtualized) over the cells of the sample,
//! built once per sample (`PreviewSlot::revision`), never per frame; the JSON view is the read-only `Editor` the
//! preview uses. Both live in the slot of the stage and are made only while that view is chosen.
use super::view::{muted, AggregateResultView, SampleOf};
use super::*;
use gpui::{DispatchPhase, ScrollHandle, ScrollEvent, SharedString, TouchPhase};
use std::cell::Cell;
use std::rc::Rc;
use gpui_component::button::ButtonGroup;
use gpui_component::table::{Column, DataTable, TableDelegate, TableState};
use results::placement::ResultsPlace;

/// Where the stage outputs of one Aggregate tab show.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(in crate::app) enum StagePlace {
    /// Beside the editor when the stage list is wide (`view::SIDE_BY_SIDE_WIDTH`), under it when narrow.
    #[default]
    Auto,
    Below,
    Right,
    /// One window with the output of the selected stage.
    Window,
}

impl StagePlace {
    pub(in crate::app) const ALL: [Self; 4] = [Self::Auto, Self::Below, Self::Right, Self::Window];

    pub(in crate::app) fn slug(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Below => "below",
            Self::Right => "right",
            Self::Window => "window",
        }
    }

    /// The wording and the icons are the Results menu's, so a place looks and reads the same there.
    pub(in crate::app) fn label(self) -> String {
        match self {
            Self::Auto => t!("aggregate.stage_place_auto").into_owned(),
            Self::Below => ResultsPlace::Below.label(),
            Self::Right => ResultsPlace::Right.label(),
            Self::Window => ResultsPlace::Window.label(),
        }
    }

    pub(in crate::app) fn icon(self) -> &'static str {
        match self {
            Self::Auto => "icons/arrow-left-right.svg",
            Self::Below => ResultsPlace::Below.icon(),
            Self::Right => ResultsPlace::Right.icon(),
            Self::Window => ResultsPlace::Window.icon(),
        }
    }

    /// Whether a card puts its output beside its editor, given whether the stage list is wide.
    pub(in crate::app) fn beside(self, wide: bool) -> bool {
        match self {
            Self::Auto => wide,
            Self::Right => true,
            Self::Below | Self::Window => false,
        }
    }
}

/// Which controls a stage output's heading carries.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum StageControls {
    None,
    /// The view switch only (focus mode lays its three panes out itself).
    View,
    /// The view switch and the place menu.
    ViewAndPlace,
}

/// The longest text a table cell keeps; the rest is cut with an ellipsis (the JSON view shows it whole).
const CELL_CHARS: usize = 160;
/// Widest and narrowest a column starts at, and the width of a character in it.
const COLUMN_MIN: f32 = 80.0;
const COLUMN_MAX: f32 = 280.0;
const CHAR_WIDTH: f32 = 7.0;

struct SampleCell {
    text: SharedString,
    type_name: &'static str,
    container: bool,
}

/// The cells of a sample: one column per top-level field (first seen first), one row per document, a field the
/// document lacks is an empty cell.
pub(in crate::app) struct SampleTable {
    columns: Vec<Column>,
    rows: Vec<Vec<Option<SampleCell>>>,
}

impl SampleTable {
    pub(in crate::app) fn build(docs: &PreviewDocs, fields: &[String]) -> Self {
        let rows: Vec<Vec<Option<SampleCell>>> = docs
            .docs
            .iter()
            .map(|doc| fields.iter().map(|field| doc.get(field).map(cell_of)).collect())
            .collect();
        let columns = fields
            .iter()
            .enumerate()
            .map(|(index, field)| {
                let longest = rows
                    .iter()
                    .filter_map(|row| row[index].as_ref())
                    .map(|cell| cell.text.chars().count())
                    .chain([field.chars().count()])
                    .max()
                    .unwrap_or_default();
                let width = (longest as f32 * CHAR_WIDTH + 24.0).clamp(COLUMN_MIN, COLUMN_MAX);
                Column::new(field.clone(), field.clone())
                    .width(px(width))
                    .movable(false)
                    .selectable(false)
            })
            .collect();
        Self { columns, rows }
    }
}

#[cfg(test)]
impl SampleTable {
    /// The names of the columns and the text of every cell (`None`: the document lacks the field).
    pub(in crate::app) fn texts(&self) -> (Vec<String>, Vec<Vec<Option<String>>>) {
        (
            self.columns.iter().map(|column| column.name.to_string()).collect(),
            self.rows.iter().map(|row| row.iter().map(|cell| cell.as_ref().map(|cell| cell.text.to_string())).collect()).collect(),
        )
    }
}

#[cfg(test)]
impl SampleTableView {
    pub(in crate::app) fn texts(&self, cx: &gpui::App) -> (Vec<String>, Vec<Vec<Option<String>>>) {
        self.state.read(cx).delegate().texts()
    }

    /// How far the rows have scrolled down.
    pub(in crate::app) fn scrolled(&self, cx: &gpui::App) -> f32 {
        -f32::from(self.state.read(cx).vertical_scroll_handle.0.borrow().base_handle.offset().y)
    }

    /// How far the columns have scrolled sideways.
    pub(in crate::app) fn scrolled_sideways(&self, cx: &gpui::App) -> f32 {
        -f32::from(self.state.read(cx).horizontal_scroll_handle.offset().x)
    }
}

/// The text of one value: a scalar as the tree shows it, a document or array on one line in shell syntax.
fn cell_of(value: &serde_json::Value) -> SampleCell {
    let (text, type_name, container) = if let Some((display, type_name)) = crate::mongo_result::ejson_scalar(value) {
        (display, type_name, false)
    } else {
        match value {
            serde_json::Value::String(text) => (text.clone(), "string", false),
            serde_json::Value::Object(_) | serde_json::Value::Array(_) => (
                crate::cell_value::shell_text(value, false).unwrap_or_else(|| value.to_string()),
                crate::mongo_result::json_type_name(value),
                true,
            ),
            other => (other.to_string(), crate::mongo_result::json_type_name(other), false),
        }
    };
    let text = match text.char_indices().nth(CELL_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    };
    SampleCell { text: text.into(), type_name, container }
}

impl TableDelegate for SampleTable {
    fn columns_count(&self, _: &gpui::App) -> usize {
        self.columns.len()
    }

    fn rows_count(&self, _: &gpui::App) -> usize {
        self.rows.len()
    }

    fn column(&self, col_ix: usize, _: &gpui::App) -> Column {
        self.columns[col_ix].clone()
    }

    fn render_td(&mut self, row_ix: usize, col_ix: usize, _: &mut Window, _: &mut Context<TableState<Self>>) -> impl IntoElement {
        let cell = self.rows.get(row_ix).and_then(|row| row.get(col_ix)).and_then(Option::as_ref);
        div().debug_selector(|| "agg-stage-cell".into()).w_full().truncate().text_size(px(12.0)).when_some(cell, |this, cell| {
            this.text_color(mongo_tree_value_color(cell.type_name, cell.container)).child(cell.text.clone())
        })
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, _: &gpui::App) -> Option<SharedString> {
        self.rows.get(row_ix)?.get(col_ix)?.as_ref().map(|cell| cell.text.clone())
    }
}

/// Wheel packets further apart than this belong to two gestures (the scroll areas' own momentum hold).
const GESTURE_GAP: Duration = Duration::from_millis(250);

/// The wheel gesture over the stage list. A gesture that starts over a card the user has not clicked is the
/// list's: its small editor and sample would else stop the list wherever the pointer rests. In the clicked card
/// they scroll. Once a gesture has moved the list, the list keeps it: `DataTable` takes any wheel its rows can
/// use, whoever holds the gesture, so a sample would stop the list as it passes under the pointer.
#[derive(Default)]
pub(in crate::app) struct StageGesture {
    /// The window and time of the last packet.
    last: Cell<Option<(gpui::WindowId, Instant)>>,
    /// Where the list was when the gesture started.
    from: Cell<gpui::Pixels>,
    held: Cell<bool>,
    /// The gesture started outside the clicked card.
    outside: Cell<bool>,
    /// Where the clicked card was painted, if the list shows it.
    clicked: Cell<Option<gpui::Bounds<gpui::Pixels>>>,
}

/// Where the list is, without the overshoot a packet leaves until the next layout.
fn list_top(list: &ScrollHandle) -> gpui::Pixels {
    list.offset().y.clamp(-list.max_offset().y, px(0.0))
}

impl StageGesture {
    /// Notes a packet over the list; whether it belongs to the list, the gesture under way having moved it.
    fn observe(&self, event: &ScrollEvent, list: &ScrollHandle, window: gpui::WindowId, now: Instant) -> bool {
        let top = list_top(list);
        let going_on =
            self.last.get().is_some_and(|(last, at)| last == window && now.saturating_duration_since(at) < GESTURE_GAP);
        if event.touch_phase == TouchPhase::Started || !going_on {
            self.from.set(top);
            self.held.set(false);
            self.outside.set(self.clicked.get().is_none_or(|card| !card.contains(&event.position)));
        } else if top != self.from.get() {
            self.held.set(true);
        }
        self.last.set(Some((window, now)));
        self.held.get()
    }

    /// Whether the list takes a packet of a gesture that has not moved it: one that goes up or down and started
    /// outside the clicked card. A table's columns still scroll sideways, and a list that shows whole has no use for it.
    fn takes(&self, delta: gpui::Point<gpui::Pixels>, list: &ScrollHandle) -> bool {
        self.outside.get() && list.max_offset().y > px(0.0) && delta.y.abs() >= delta.x.abs()
    }

    /// The list is drawn anew: the clicked card says where it is when it is painted.
    pub(super) fn forget_clicked(&self) {
        self.clicked.set(None);
    }
}

/// In the clicked card: notes where it is, for the gestures that start on it.
pub(super) fn mark_clicked_card(gesture: Rc<StageGesture>) -> impl IntoElement {
    gpui::canvas(move |bounds, _, _| gesture.clicked.set(Some(bounds)), |_, _, _, _| {}).absolute().size_full()
}

/// Under the stage list's content and painted before the list's bounce, so it hears each wheel packet first. A
/// gesture that has moved the list is taken here: nothing painted later (an editor, a table's wheel masks, the
/// bounce) sees the packet or leaves a claim on it. Only the wheel: the mouse is left alone.
pub(super) fn hold_stage_gesture(gesture: Rc<StageGesture>, list: ScrollHandle, view: gpui::EntityId) -> impl IntoElement {
    gpui::canvas(
        |bounds, window, _| window.insert_hitbox(bounds, gpui::HitboxBehavior::Normal),
        move |_, hitbox, window, _| {
            window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
                // A dialog or menu over the list keeps its own wheel.
                if phase != DispatchPhase::Capture || !hitbox.should_handle_scroll(window) {
                    return;
                }
                let window_id = window.window_handle().window_id();
                let held = gesture.observe(event, &list, window_id, cx.background_executor().now());
                let delta = event.delta.pixel_delta(window.line_height());
                // A packet that moves nothing goes on: the bounce has to see the lift.
                if delta == gpui::Point::default() || !(held || gesture.takes(delta, &list)) {
                    return;
                }
                // Vertical only: a sideways packet of the held gesture goes nowhere.
                if delta.y != px(0.0) {
                    let mut offset = list.offset();
                    offset.y = (list_top(&list) + delta.y).clamp(-list.max_offset().y, px(0.0));
                    list.set_offset(offset);
                    cx.notify(view);
                }
                cx.stop_propagation();
                if matches!(event.touch_phase, TouchPhase::Ended | TouchPhase::Cancelled) {
                    // The lift moved too, so it was taken: the same lift follows, moving nothing.
                    let lift = ScrollEvent { delta: gpui::ScrollDelta::Pixels(gpui::Point::default()), ..event.clone() };
                    window.defer(cx, move |window, cx| {
                        window.dispatch_event(gpui::PlatformInput::Scroll(lift), cx);
                    });
                }
            });
        },
    )
    .absolute()
    .size_full()
}

/// A slot's table: gpui-component's state over the cells of the sample at `revision`.
pub(in crate::app) struct SampleTableView {
    state: gpui::Entity<TableState<SampleTable>>,
    revision: u64,
}

impl AppRoot {
    /// The view the output of stage `stage_id` shows.
    pub(in crate::app) fn stage_view(&self, tab_id: u64, stage_id: u64) -> AggregateResultView {
        self.aggregate_ui.tab(tab_id).and_then(|ui| ui.stage_views.get(&stage_id).copied()).unwrap_or_default()
    }

    /// Where the stage outputs of `tab_id` show.
    pub(in crate::app) fn stage_place(&self, tab_id: u64) -> StagePlace {
        self.aggregate_ui.tab(tab_id).map(|ui| ui.stage_place).unwrap_or_default()
    }

    /// The stage whose output the window shows: the one last clicked or edited, else the first.
    pub(in crate::app) fn stage_output_target(&self, tab_id: u64) -> Option<u64> {
        let draft = self.aggregate_draft(tab_id)?;
        self.aggregate_ui
            .tab(tab_id)
            .and_then(|ui| ui.selected_stage)
            .filter(|id| draft.stage_index(*id).is_some())
            .or_else(|| draft.stages.first().map(|stage| stage.id))
    }

    pub(in crate::app) fn set_stage_view(&mut self, tab_id: u64, stage_id: u64, view: AggregateResultView, cx: &mut Context<Self>) {
        let ui = self.aggregate_ui.tab_mut(tab_id);
        ui.stage_views.insert(stage_id, view);
        // What the other views made is not kept: a viewer or a table is made when its view is shown.
        if let Some(slot) = ui.stage_previews.get_mut(&stage_id) {
            if view != AggregateResultView::Json {
                slot.json = None;
            }
            if view != AggregateResultView::Table {
                slot.table = None;
            }
        }
        cx.notify();
    }

    /// The stage `stage_id` is the one the user works in: the window follows it.
    pub(in crate::app) fn select_stage_output(&mut self, tab_id: u64, stage_id: u64, cx: &mut Context<Self>) {
        let ui = self.aggregate_ui.tab_mut(tab_id);
        if ui.selected_stage == Some(stage_id) {
            return;
        }
        ui.selected_stage = Some(stage_id);
        // The window shows its output, and the wheel may now scroll inside its card (`hold_stage_gesture`).
        cx.notify();
    }

    /// Moves the stage outputs of `tab_id` to `place`. Picking Window again brings its window to the front.
    pub(in crate::app) fn set_stage_place(&mut self, tab_id: u64, place: StagePlace, cx: &mut Context<Self>) {
        let ui = self.aggregate_ui.tab_mut(tab_id);
        let before = ui.stage_place;
        if before == place {
            if place == StagePlace::Window {
                self.show_stage_output_window(tab_id, cx);
            }
            return;
        }
        if place == StagePlace::Window {
            ui.stage_return = before;
        }
        ui.stage_place = place;
        // The viewers and tables made for one window are made again in the window that shows them.
        if before == StagePlace::Window || place == StagePlace::Window {
            self.forget_stage_window_inputs(tab_id);
        }
        if before == StagePlace::Window {
            self.drop_stage_output_window(tab_id, cx);
        }
        if place == StagePlace::Window {
            self.open_stage_output_window(tab_id, cx);
        }
        cx.notify();
    }

    /// Drops the JSON viewers and tables of the tab's samples: the next render makes them in the window that
    /// shows the samples now.
    pub(in crate::app) fn forget_stage_window_inputs(&mut self, tab_id: u64) {
        let ui = self.aggregate_ui.tab_mut(tab_id);
        for slot in ui.stage_previews.values_mut().chain(ui.input.iter_mut()) {
            slot.json = None;
            slot.table = None;
        }
    }

    /// The List / JSON / Table switch and, with `controls`, the place menu: what the heading of a stage output carries.
    pub(super) fn render_stage_output_controls(
        &self,
        tab_id: u64,
        stage_id: u64,
        controls: StageControls,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if controls == StageControls::None {
            return None;
        }
        let current = self.stage_view(tab_id, stage_id);
        let views = [
            (AggregateResultView::List, "list", tstatic!("aggregate.view_list")),
            (AggregateResultView::Json, "json", tstatic!("aggregate.json")),
            (AggregateResultView::Table, "table", tstatic!("aggregate.view_table")),
        ];
        let root = cx.entity().downgrade();
        let switch = div().debug_selector(move || format!("agg-stage-view-{stage_id}")).child(
            ButtonGroup::new(("agg-stage-view-group", stage_id))
                .outline()
                .compact()
                .with_size(Size::XSmall)
                .children(views.iter().enumerate().map(|(index, (view, slug, label))| {
                    Button::new(("agg-stage-view-option", index))
                        .debug_selector({
                            let slug = *slug;
                            move || format!("agg-stage-view-{slug}-{stage_id}")
                        })
                        .label(*label)
                        .selected(current == *view)
                }))
                .on_click(move |selected, _, app| {
                    if let Some((view, _, _)) = selected.first().and_then(|index| views.get(*index)) {
                        let view = *view;
                        let _ = root.update(app, |this, cx| this.set_stage_view(tab_id, stage_id, view, cx));
                    }
                }),
        );
        Some(
            div()
                .flex()
                .items_center()
                .flex_shrink_0()
                .gap(px(4.0))
                .child(switch)
                .when(controls == StageControls::ViewAndPlace, |this| this.child(self.render_stage_place_menu(tab_id, stage_id, cx)))
                .into_any_element(),
        )
    }

    /// The menu in a stage output's heading that picks where the stage outputs of the tab go.
    fn render_stage_place_menu(&self, tab_id: u64, stage_id: u64, cx: &mut Context<Self>) -> AnyElement {
        let current = self.stage_place(tab_id);
        let root = cx.entity().downgrade();
        Button::new(("agg-stage-place", stage_id))
            .debug_selector(move || format!("agg-stage-place-btn-{stage_id}"))
            .icon(Icon::empty().path(current.icon()).size(px(12.0)))
            .compact()
            .ghost()
            .tooltip(t!("aggregate.stage_place_tooltip"))
            .dropdown_menu(move |menu, _, _| {
                StagePlace::ALL.iter().fold(menu, |menu, place| {
                    let place = *place;
                    let root = root.clone();
                    menu.item(results::placement::place_menu_item(
                        "agg-stage-place",
                        place.slug(),
                        place.icon(),
                        place.label(),
                        place == current,
                        move |app| {
                            let _ = root.update(app, |this, cx| this.set_stage_place(tab_id, place, cx));
                        },
                    ))
                })
            })
            .into_any_element()
    }

    /// The JSON view of a sample: the sample's own read-only editor.
    pub(super) fn render_stage_json(
        &mut self,
        tab_id: u64,
        key: SlotKey,
        prefix: &'static str,
        stage_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let slot = self.aggregate_ui.tab_mut(tab_id).slot_mut(key);
        let (revision, docs) = (slot.revision, Arc::clone(&slot.docs));
        let made = results::json_view::JsonViewer::sync(
            &mut slot.json,
            results::json_view::hash_key((tab_id, revision)),
            results::json_view::JsonViewerStyle { soft_wrap: false, line_numbers: true, folding: true },
            || view::sample_json_text(&docs),
            window,
            cx,
        );
        // The sample sits in the scrolling stage list: with room past its last line, text that fits would
        // still take the wheel.
        if let Some(viewer) = slot.json.as_ref().filter(|_| made) {
            viewer.state.update(cx, |state, cx| state.set_scroll_beyond_last_line(Some(0), window, cx));
        }
        let Some(viewer) = self.aggregate_ui.tab(tab_id).and_then(|ui| ui.slot(key)).and_then(|slot| slot.json.as_ref()) else {
            return div().into_any_element();
        };
        div()
            .debug_selector(move || format!("{prefix}-json-{stage_id}"))
            .size_full()
            .font_family("Menlo")
            .text_size(px(12.0))
            .child(Editor::new(&viewer.state).readonly(true).appearance(false).bordered(false).h_full())
            .into_any_element()
    }

    /// The Table view of a sample: one `DataTable` over its cells, made when first shown and refilled when the
    /// sample changed.
    pub(super) fn render_stage_table(
        &mut self,
        tab_id: u64,
        key: SlotKey,
        prefix: &'static str,
        stage_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let slot = self.aggregate_ui.tab_mut(tab_id).slot_mut(key);
        let revision = slot.revision;
        let state = match &mut slot.table {
            Some(table) if table.revision == revision => table.state.clone(),
            Some(table) => {
                table.revision = revision;
                let cells = SampleTable::build(&slot.docs, &slot.fields);
                table.state.update(cx, |state, cx| {
                    *state.delegate_mut() = cells;
                    state.refresh(cx);
                });
                table.state.clone()
            }
            None => {
                let cells = SampleTable::build(&slot.docs, &slot.fields);
                let state = cx.new(|cx| {
                    TableState::new(cells, window, cx)
                        .col_movable(false)
                        .sortable(false)
                        .row_selectable(false)
                        .col_selectable(false)
                });
                slot.table = Some(SampleTableView { state: state.clone(), revision });
                state
            }
        };
        div()
            .debug_selector(move || format!("{prefix}-table-{stage_id}"))
            .size_full()
            .child(DataTable::new(&state).with_size(Size::XSmall).bordered(false).stripe(true))
            .into_any_element()
    }

    /// What the window of the stage outputs shows: the output of the selected stage, under a line saying which.
    pub(in crate::app) fn render_stage_output_window(&mut self, tab_id: u64, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(stage_id) = self.stage_output_target(tab_id) else {
            return div().p(px(12.0)).child(muted(t!("aggregate.no_stages"))).into_any_element();
        };
        let Some((operator, enabled, number, total)) = self.aggregate_draft(tab_id).and_then(|draft| {
            let index = draft.stage_index(stage_id)?;
            let stage = &draft.stages[index];
            Some((stage.operator.clone(), stage.enabled, index + 1, draft.stages.len()))
        }) else {
            return div().into_any_element();
        };
        let sample = self.render_stage_sample(tab_id, stage_id, SampleOf::Output { operator }, enabled, StageControls::ViewAndPlace, window, cx);
        div()
            .debug_selector(|| "agg-stage-window".into())
            .flex()
            .flex_col()
            .size_full()
            .child(
                div()
                    .debug_selector(|| "agg-stage-window-position".into())
                    .px(px(12.0))
                    .py(px(6.0))
                    .flex_shrink_0()
                    .border_b_1()
                    .border_color(theme::border())
                    .bg(theme::chrome())
                    .child(muted(t!("aggregate.focus_position", number = number, total = total).into_owned())),
            )
            .child(div().flex_1().min_h_0().child(sample))
            .into_any_element()
    }

    /// The row under a card's editor while the outputs are in a window: where they are, and a button that makes
    /// this stage the one the window shows.
    pub(super) fn render_stage_window_note(&self, tab_id: u64, stage_id: u64, selected: bool, cx: &mut Context<Self>) -> AnyElement {
        div()
            .debug_selector(move || format!("agg-stage-window-note-{stage_id}"))
            .h(px(28.0))
            .flex()
            .items_center()
            .gap(px(8.0))
            .border_t_1()
            .border_color(theme::border())
            .child(Icon::empty().path(StagePlace::Window.icon()).size(px(13.0)).text_color(theme::text_muted()))
            .child(div().flex_1().min_w_0().truncate().child(muted(t!("aggregate.stage_output_in_window"))))
            .child(
                Button::new(("agg-stage-window-show", stage_id))
                    .debug_selector(move || format!("agg-stage-window-show-{stage_id}"))
                    .label(t!("aggregate.stage_output_show"))
                    .compact()
                    .ghost()
                    .selected(selected)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_stage_output(tab_id, stage_id, cx);
                        this.show_stage_output_window(tab_id, cx);
                    })),
            )
            .into_any_element()
    }
}
