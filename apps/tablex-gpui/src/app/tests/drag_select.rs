// Dragging over the grid selects cells (see `results/drag_select.rs`), and a delete acts on every selected row. These
// drive the real mouse events of the window.

fn drag_cell(visual: &mut gpui::VisualTestContext, row: usize, column: usize) -> gpui::Point<gpui::Pixels> {
    visual.debug_bounds(d3_sel(format!("grid-body-cell-{row}-{column}"))).unwrap_or_else(|| panic!("cell {row}/{column} is drawn")).center()
}

fn press_cell(visual: &mut gpui::VisualTestContext, at: gpui::Point<gpui::Pixels>) {
    visual.simulate_mouse_down(at, gpui::MouseButton::Left, Default::default());
    visual.run_until_parked();
}

fn drag_to(visual: &mut gpui::VisualTestContext, at: gpui::Point<gpui::Pixels>) {
    visual.simulate_mouse_move(at, gpui::MouseButton::Left, Default::default());
    visual.run_until_parked();
}

fn release(visual: &mut gpui::VisualTestContext, at: gpui::Point<gpui::Pixels>) {
    visual.simulate_mouse_up(at, gpui::MouseButton::Left, Default::default());
    visual.run_until_parked();
}

fn drag_range(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> Option<((usize, usize), (usize, usize))> {
    app.update(visual, |this, _| {
        this.av().grid_ui.selection.borrow().range.map(|range| {
            let range = range.normalized();
            ((range.start.row, range.start.column), (range.end.row, range.end.column))
        })
    })
}

#[gpui::test]
fn dragging_over_cells_selects_them_in_both_directions(cx: &mut TestAppContext) {
    let (app, visual) = context_test_app(cx, "result-grid", "sample");
    settle(visual);
    let (first, last) = (drag_cell(visual, 0, 0), drag_cell(visual, 2, 1));
    press_cell(visual, first);
    assert_eq!(drag_range(&app, visual), Some(((0, 0), (0, 0))));
    drag_to(visual, last);
    assert_eq!(drag_range(&app, visual), Some(((0, 0), (2, 1))), "it follows the pointer before the release");
    // Back to a smaller range, then let go.
    let middle = drag_cell(visual, 1, 1);
    drag_to(visual, middle);
    release(visual, middle);
    assert_eq!(drag_range(&app, visual), Some(((0, 0), (1, 1))));
    // The button is up: the pointer selects nothing any more.
    visual.simulate_mouse_move(last, None, Default::default());
    visual.run_until_parked();
    assert_eq!(drag_range(&app, visual), Some(((0, 0), (1, 1))));
    app.update(visual, |this, _| assert!(this.av().grid_ui.cell_drag.is_none()));

    // Upwards and to the left.
    press_cell(visual, last);
    drag_to(visual, first);
    release(visual, first);
    assert_eq!(drag_range(&app, visual), Some(((0, 0), (2, 1))));

    // A plain click selects its one cell again.
    visual.simulate_click(middle, Default::default());
    visual.run_until_parked();
    assert_eq!(drag_range(&app, visual), Some(((1, 1), (1, 1))));
}

#[gpui::test]
fn a_drag_released_outside_the_window_ends_with_the_next_move(cx: &mut TestAppContext) {
    let (app, visual) = context_test_app(cx, "result-grid", "sample");
    settle(visual);
    let (first, last) = (drag_cell(visual, 0, 0), drag_cell(visual, 2, 1));
    press_cell(visual, first);
    visual.simulate_mouse_move(last, None, Default::default());
    visual.run_until_parked();
    assert_eq!(drag_range(&app, visual), Some(((0, 0), (0, 0))));
    app.update(visual, |this, _| assert!(this.av().grid_ui.cell_drag.is_none()));
}

#[gpui::test]
fn escape_during_a_drag_clears_the_selection_and_ends_it(cx: &mut TestAppContext) {
    let (app, visual) = context_test_app(cx, "result-grid", "sample");
    settle(visual);
    let (first, last) = (drag_cell(visual, 0, 0), drag_cell(visual, 2, 1));
    press_cell(visual, first);
    drag_to(visual, last);
    app.update(visual, |this, _| this.av().grid_ui.selection.borrow_mut().clear());
    drag_to(visual, first);
    assert_eq!(drag_range(&app, visual), None);
    app.update(visual, |this, _| assert!(this.av().grid_ui.cell_drag.is_none()));
}

#[gpui::test]
fn a_drag_past_an_edge_scrolls_and_takes_the_cells_that_come_into_view(cx: &mut TestAppContext) {
    const ROWS: usize = 200;
    const COLUMNS: usize = 40;
    let (app, visual) = wide_grid_app(cx, ROWS, COLUMNS);
    settle(visual);
    let tab_id = app.update(visual, |this, _| this.active_id());
    let scroll = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext| {
        for _ in 0..400 {
            app.update(visual, |this, cx| this.scroll_cell_drag(tab_id, std::time::Duration::from_millis(50), cx));
            visual.run_until_parked();
        }
    };
    let start = drag_cell(visual, 3, 2);
    let area = visual.debug_bounds("grid-scroll-area").unwrap();
    press_cell(visual, start);
    // Below the last row and right of the last column in view: first the cells in view.
    drag_to(visual, gpui::point(area.right() + px(40.0), area.bottom() + px(40.0)));
    let ((_, _), (row, column)) = drag_range(&app, visual).unwrap();
    assert!(row > 3 && row < ROWS - 1 && column > 2 && column < COLUMNS - 1, "{row} {column}");
    // The pointer rests; the grid scrolls to its end and the selection with it.
    scroll(&app, visual);
    assert_eq!(drag_range(&app, visual), Some(((3, 2), (ROWS - 1, COLUMNS - 1))));
    app.update(visual, |this, _| {
        assert!(this.selection_stats(tab_id).is_none(), "the totals of many cells wait for the release");
    });
    // And back past the header and the row numbers.
    drag_to(visual, gpui::point(area.left() + px(2.0), area.top() - px(40.0)));
    scroll(&app, visual);
    assert_eq!(drag_range(&app, visual), Some(((0, 0), (3, 2))));
    release(visual, start);
    app.update(visual, |this, _| {
        assert!(this.av().grid_ui.cell_drag.is_none());
        assert!(this.selection_stats(tab_id).is_some());
    });
}
