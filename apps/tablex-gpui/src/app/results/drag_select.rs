//! Selecting cells by dragging over the grid. A press on a cell starts it; from then until the button is released one
//! window-level listener (not one per cell) follows the pointer, also outside the grid, where the grid scrolls towards it
//! once per frame. The cell detail and an open compare follow the selection when the button is released, not at each cell.

use super::super::*;
use super::TabView;
use std::time::{Duration, Instant};

/// Scroll speed at the edge, in points a second, and what each point past it adds.
const EDGE_SPEED: f32 = 240.0;
const SPEED_PER_POINT: f32 = 14.0;
const MAX_SPEED: f32 = 3600.0;
/// The last points inside the right edge scroll too: in a full-screen window the pointer cannot leave it.
const RIGHT_EDGE: f32 = 4.0;
/// The longest step of one frame, so a late frame does not jump over rows.
const MAX_FRAME: Duration = Duration::from_millis(50);
/// Above this many cells the footer's totals wait for the release.
pub(super) const LIVE_TOTALS_CELLS: usize = 5_000;

pub(in crate::app) struct CellDrag {
    pointer: gpui::Point<gpui::Pixels>,
    /// The selection reached another cell than the pressed one.
    moved: bool,
    /// A frame that scrolls is asked for.
    scrolling: bool,
}

/// Points a second for a pointer `past` points over an edge.
fn edge_speed(past: f32) -> f32 {
    (EDGE_SPEED + past * SPEED_PER_POINT).min(MAX_SPEED)
}

impl TabView {
    /// Where the rows are drawn, in window coordinates: across, what the horizontal scroll shows (the gutter included).
    fn rows_area(&self) -> gpui::Bounds<gpui::Pixels> {
        let across = self.grid_horizontal_scroll.bounds();
        let down = self.grid_scroll.0.borrow().base_handle.bounds();
        gpui::Bounds::new(gpui::point(across.origin.x, down.origin.y), gpui::size(across.size.width, down.size.height))
    }

    /// The display cell nearest to a window-space point among those in view; `None` for a grid with no cells.
    fn cell_near(&self, point: gpui::Point<gpui::Pixels>, rows: usize, source_columns: usize) -> Option<CellPosition> {
        let last_row = rows.checked_sub(1)?;
        let last_column = self.display_column_count(source_columns).checked_sub(1)?;
        let area = self.rows_area();
        let y = f32::from(point.y - area.origin.y).min(f32::from(area.size.height) - 1.0).max(0.0);
        let x = f32::from(point.x - area.origin.x)
            .min(f32::from(area.size.width) - 1.0)
            .max(self.grid_ui.layout.gutter_width);
        let down = -f32::from(self.grid_scroll.0.borrow().base_handle.offset().y);
        let across = -f32::from(self.grid_horizontal_scroll.offset().x);
        Some(CellPosition {
            row: (((y + down) / theme::ROW_HEIGHT) as usize).min(last_row),
            // Right of the last column there is only empty space.
            column: self.column_at_x(x + across, source_columns).unwrap_or(last_column),
        })
    }

    /// How fast the grid scrolls for a drag at `point`, in points a second; zero inside the rows and where there is
    /// nothing more to show.
    fn drag_scroll_speed(&self, point: gpui::Point<gpui::Pixels>) -> (f32, f32) {
        let area = self.rows_area();
        let (left, right) = (f32::from(area.left()) + self.grid_ui.layout.gutter_width, f32::from(area.right()) - RIGHT_EDGE);
        let (top, bottom) = (f32::from(area.top()), f32::from(area.bottom()));
        let speed = |at: f32, low: f32, high: f32, scrolled: f32, most: f32| {
            if at < low && scrolled > 0.0 {
                -edge_speed(low - at)
            } else if at >= high && scrolled < most {
                edge_speed(at - high)
            } else {
                0.0
            }
        };
        let rows = self.grid_scroll.0.borrow().base_handle.clone();
        let across = &self.grid_horizontal_scroll;
        (
            speed(point.x.into(), left, right, -f32::from(across.offset().x), across.max_offset().x.into()),
            speed(point.y.into(), top, bottom, -f32::from(rows.offset().y), rows.max_offset().y.into()),
        )
    }

    /// Scrolls the grid by (`x`, `y`) points, no further than its ends.
    fn scroll_grid_by(&self, x: f32, y: f32) {
        let step = |offset: gpui::Pixels, by: f32, most: gpui::Pixels| px((f32::from(offset) - by).min(0.0).max(-f32::from(most)));
        let across = &self.grid_horizontal_scroll;
        if x != 0.0 {
            let offset = across.offset();
            across.set_offset(gpui::point(step(offset.x, x, across.max_offset().x), offset.y));
        }
        if y != 0.0 {
            let rows = self.grid_scroll.0.borrow().base_handle.clone();
            let offset = rows.offset();
            rows.set_offset(gpui::point(offset.x, step(offset.y, y, rows.max_offset().y)));
        }
    }

    /// Whether a drag has selected more cells than the footer's totals are worked out for at every step.
    pub(super) fn totals_wait_for_release(&self, cells: usize) -> bool {
        cells > LIVE_TOTALS_CELLS && self.grid_ui.cell_drag.as_ref().is_some_and(|drag| drag.moved)
    }
}

impl AppRoot {
    pub(super) fn begin_cell_drag(&mut self, tab_id: u64, pointer: gpui::Point<gpui::Pixels>) {
        self.view_mut(tab_id).grid_ui.cell_drag = Some(CellDrag { pointer, moved: false, scrolling: false });
    }

    /// Follows the pointer of a drag; a move without the button (released where no event came from) ends it.
    fn cell_drag_moved(&mut self, tab_id: u64, event: &gpui::MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(drag) = self.view_mut(tab_id).grid_ui.cell_drag.as_mut() else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.end_cell_drag(tab_id, cx);
            return;
        }
        drag.pointer = event.position;
        self.extend_cell_drag(tab_id, cx);
        self.schedule_drag_scroll(tab_id, window, cx);
    }

    /// Extends the selection to the cell under the pointer.
    fn extend_cell_drag(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let (rows, columns) = (self.grid(tab_id).row_count(), self.grid(tab_id).column_count());
        let view = self.view_mut(tab_id);
        let Some(pointer) = view.grid_ui.cell_drag.as_ref().map(|drag| drag.pointer) else {
            return;
        };
        let (anchor, end) = {
            let selection = view.grid_ui.selection.borrow();
            (selection.anchor.filter(|_| selection.columns.is_none()), selection.range.map(|range| range.end))
        };
        // Nothing to extend from: the page was replaced, or Escape cleared the selection.
        if anchor.is_none() {
            view.grid_ui.cell_drag = None;
            self.notify_tab(tab_id, cx);
            return;
        }
        let Some(cell) = view.cell_near(pointer, rows, columns).filter(|cell| Some(*cell) != end) else {
            return;
        };
        view.grid_ui.selection.borrow_mut().extend_to(cell);
        if let Some(drag) = &mut view.grid_ui.cell_drag {
            drag.moved = true;
        }
        self.notify_tab(tab_id, cx);
    }

    /// Asks for the next frame while the pointer is past an edge that can scroll.
    fn schedule_drag_scroll(&mut self, tab_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let view = self.view_mut(tab_id);
        let Some(pointer) = view.grid_ui.cell_drag.as_ref().filter(|drag| !drag.scrolling).map(|drag| drag.pointer) else {
            return;
        };
        if view.drag_scroll_speed(pointer) == (0.0, 0.0) {
            return;
        }
        if let Some(drag) = &mut view.grid_ui.cell_drag {
            drag.scrolling = true;
        }
        let (root, asked) = (cx.entity().downgrade(), Instant::now());
        window.on_next_frame(move |window, cx| {
            let _ = root.update(cx, |this, cx| {
                if let Some(drag) = this.tab_views.get_mut(&tab_id).and_then(|view| view.grid_ui.cell_drag.as_mut()) {
                    drag.scrolling = false;
                    this.scroll_cell_drag(tab_id, asked.elapsed(), cx);
                    this.schedule_drag_scroll(tab_id, window, cx);
                }
            });
        });
    }

    /// Scrolls towards the pointer for `elapsed` and takes the cells that came into view.
    pub(in crate::app) fn scroll_cell_drag(&mut self, tab_id: u64, elapsed: Duration, cx: &mut Context<Self>) {
        let view = self.view(tab_id);
        let Some(pointer) = view.grid_ui.cell_drag.as_ref().map(|drag| drag.pointer) else {
            return;
        };
        let (x, y) = view.drag_scroll_speed(pointer);
        if (x, y) == (0.0, 0.0) {
            return;
        }
        let seconds = elapsed.min(MAX_FRAME).as_secs_f32();
        view.scroll_grid_by(x * seconds, y * seconds);
        self.extend_cell_drag(tab_id, cx);
        self.notify_tab(tab_id, cx);
    }

    fn end_cell_drag(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let view = self.view_mut(tab_id);
        let Some(drag) = view.grid_ui.cell_drag.take() else {
            return;
        };
        let end = view.grid_ui.selection.borrow().range.map(|range| range.end);
        if let Some(end) = end.filter(|_| drag.moved) {
            self.refresh_cell_detail_target(tab_id, end);
            self.follow_panel_compare(tab_id, cx);
        }
        self.notify_tab(tab_id, cx);
    }
}

/// The listeners of a drag, drawn only while there is one: they hear the pointer wherever it is.
pub(super) fn cell_drag_listener(tab_id: u64, cx: &mut Context<AppRoot>) -> impl IntoElement {
    let root = cx.entity().downgrade();
    gpui::canvas(
        |_, _, _| (),
        move |_, _, window, _| {
            let moved = root.clone();
            window.on_mouse_event(move |event: &gpui::MouseMoveEvent, phase, window, cx| {
                if phase == gpui::DispatchPhase::Capture {
                    let _ = moved.update(cx, |this, cx| this.cell_drag_moved(tab_id, event, window, cx));
                }
            });
            window.on_mouse_event(move |event: &gpui::MouseUpEvent, phase, _, cx| {
                if phase == gpui::DispatchPhase::Capture && event.button == MouseButton::Left {
                    let _ = root.update(cx, |this, cx| this.end_cell_drag(tab_id, cx));
                }
            });
        },
    )
    .absolute()
    .size_0()
}
