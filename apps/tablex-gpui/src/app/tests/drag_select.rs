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
    // The longest number at the trash button's corner keeps off the separator after it.
    let (count, separator) = (visual.debug_bounds("delete-row-count").unwrap(), visual.debug_bounds("result-separator-3").unwrap());
    assert!(count.right() < separator.left() && count.size.width > px(8.0), "{count:?} {separator:?}");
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

#[gpui::test]
fn a_delete_acts_on_every_row_of_a_dragged_selection_and_says_how_many(cx: &mut TestAppContext) {
    let (app, visual) = context_test_app(cx, "result-grid", "sample");
    settle(visual);
    assert!(visual.debug_bounds("delete-row").is_some());
    assert!(visual.debug_bounds("delete-row-count").is_none(), "no number for no or one row");
    let others = ["sql-add-row", "edit-cell", "page-previous", "page-next", "result-export"];
    let before = others.map(|selector| visual.debug_bounds(selector).unwrap());
    let (first, last) = (drag_cell(visual, 0, 0), drag_cell(visual, 2, 1));
    press_cell(visual, first);
    drag_to(visual, last);
    release(visual, last);
    settle(visual);
    assert!(visual.debug_bounds("delete-row-count").is_some(), "the trash button shows the number of rows");
    assert_eq!(others.map(|selector| visual.debug_bounds(selector).unwrap()), before, "and no other button moves");
    app.update(visual, |this, _| {
        let tab_id = this.active_id();
        assert_eq!(this.rows_to_delete(tab_id), [0, 1, 2]);
        assert!(this.selected_rows_include(tab_id, CellPosition { row: 1, column: 1 }));
        assert!(!this.selected_rows_include(tab_id, CellPosition { row: 3, column: 0 }));
    });
    assert_eq!(crate::app::results::mutations::delete_rows_label(3).as_ref(), "Delete 3 Rows…");
    assert_eq!(crate::app::results::mutations::delete_rows_label(1).as_ref(), "Delete Row…");

    // Rows staged already are not counted twice, and picked columns select no rows.
    app.update(visual, |this, _| {
        let tab_id = this.active_id();
        this.workspace.runtime_mut(tab_id).unwrap().pending_deleted_rows.insert(1);
        assert_eq!(this.rows_to_delete(tab_id), [0, 2]);
        this.av().grid_ui.selection.borrow_mut().pick_column(0, 5, crate::grid::ColumnPickMode::Replace);
        assert!(this.rows_to_delete(tab_id).is_empty());
    });
}

fn select_by_drag(visual: &mut gpui::VisualTestContext, from: (usize, usize), to: (usize, usize)) {
    let (from, to) = (drag_cell(visual, from.0, from.1), drag_cell(visual, to.0, to.1));
    press_cell(visual, from);
    drag_to(visual, to);
    release(visual, to);
    settle(visual);
}

fn staged_deletes(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> Vec<usize> {
    app.update(visual, |this, _| {
        let mut rows: Vec<usize> = context_runtime(this).pending_deleted_rows.iter().copied().collect();
        rows.sort_unstable();
        rows
    })
}

#[gpui::test]
fn the_trash_button_and_the_menu_stage_every_selected_row_after_one_question(cx: &mut TestAppContext) {
    let (app, visual) = context_test_app(cx, "result-grid", "sample");
    settle(visual);
    select_by_drag(visual, (0, 0), (2, 1));
    click_debug_button(visual, "delete-row");
    settle(visual);
    assert!(staged_deletes(&app, visual).is_empty(), "nothing before the answer");
    visual.simulate_keystrokes("enter");
    settle(visual);
    assert_eq!(staged_deletes(&app, visual), [0, 1, 2]);
    app.update(visual, |this, _| assert_eq!(context_runtime(this).pending_sql_rows.len(), 3));

    // The menu on a selected row keeps the selection; one of its rows is staged already.
    select_by_drag(visual, (2, 0), (4, 1));
    let cell = drag_cell(visual, 3, 1);
    visual.simulate_mouse_down(cell, gpui::MouseButton::Right, Default::default());
    visual.simulate_mouse_up(cell, gpui::MouseButton::Right, Default::default());
    settle(visual);
    click_debug_button(visual, "grid-menu-delete-row");
    settle(visual);
    visual.simulate_keystrokes("enter");
    settle(visual);
    assert_eq!(staged_deletes(&app, visual), [0, 1, 2, 3, 4]);
    app.update(visual, |this, _| assert_eq!(context_runtime(this).pending_sql_rows.len(), 5));
}

#[gpui::test]
fn the_menu_outside_the_selection_deletes_the_row_it_was_opened_on(cx: &mut TestAppContext) {
    let (app, visual) = context_test_app(cx, "result-grid", "sample");
    settle(visual);
    select_by_drag(visual, (0, 0), (1, 1));
    let cell = drag_cell(visual, 4, 1);
    visual.simulate_mouse_down(cell, gpui::MouseButton::Right, Default::default());
    visual.simulate_mouse_up(cell, gpui::MouseButton::Right, Default::default());
    settle(visual);
    click_debug_button(visual, "grid-menu-delete-row");
    settle(visual);
    visual.simulate_keystrokes("enter");
    settle(visual);
    assert_eq!(staged_deletes(&app, visual), [4]);
}

#[gpui::test]
fn deleting_over_a_new_row_takes_it_back_and_stages_the_stored_ones(cx: &mut TestAppContext) {
    let (app, visual) = context_test_app(cx, "result-grid", "sample");
    settle(visual);
    let before = app.update(visual, |this, cx| {
        let tab_id = this.active_id();
        let rows = this.grid(tab_id).row_count();
        this.select_grid_cell(tab_id, CellPosition { row: 0, column: 0 });
        this.stage_empty_sql_insert(tab_id, cx);
        assert!(this.grid(tab_id).is_staged_row(1));
        rows
    });
    settle(visual);
    select_by_drag(visual, (0, 0), (2, 1));
    click_debug_button(visual, "delete-row");
    settle(visual);
    visual.simulate_keystrokes("enter");
    settle(visual);
    // The stored rows 0 and 2 are 0 and 1 again.
    assert_eq!(staged_deletes(&app, visual), [0, 1]);
    app.update(visual, |this, _| {
        assert_eq!(this.active_grid().row_count(), before);
        assert_eq!(context_runtime(this).staged_inserts().count(), 0);
    });
}

#[gpui::test]
fn several_documents_are_deleted_together_and_come_back_with_one_undo(cx: &mut TestAppContext) {
    let (app, visual) = context_test_app(cx, "mongo-grid", "sample");
    settle(visual);
    select_by_drag(visual, (0, 1), (2, 2));
    assert!(visual.debug_bounds("mongo-delete-count").is_some());
    click_debug_button(visual, "mongo-delete");
    settle(visual);
    click_debug_button(visual, "mongo-delete-confirm");
    settle(visual);
    assert_eq!(staged_deletes(&app, visual), [0, 1, 2]);
    click_debug_button(visual, "mongo-undo");
    settle(visual);
    assert!(staged_deletes(&app, visual).is_empty());
}
