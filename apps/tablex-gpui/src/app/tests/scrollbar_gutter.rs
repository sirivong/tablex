// A scrollbar lies over the right (or bottom) edge of its scroll area and takes the presses on it while it shows: what can
// be clicked keeps clear of it (`ui::SCROLLBAR_GUTTER`). These helpers drive that; each fixed place has its test beside
// the rest of its own.

/// Shows every scrollbar as a system setting would: the test platform shows them on hover, Windows' one can keep them
/// always up.
fn set_scrollbar_mode(visual: &mut gpui::VisualTestContext, mode: gpui_component::scroll::ScrollbarMode) {
    visual.update(|window, cx| {
        gpui_component::Theme::set_scrollbar_mode(mode, cx);
        window.refresh();
    });
    settle(visual);
}

/// A person's click just inside the right edge of `selector`: the pointer moves there, then presses.
fn click_right_edge(visual: &mut gpui::VisualTestContext, selector: impl Into<String>) {
    let selector = selector.into();
    let bounds = visual.debug_bounds(d3_sel(selector.clone())).unwrap_or_else(|| panic!("{selector} is drawn"));
    let at = gpui::point(bounds.right() - gpui::px(2.0), bounds.center().y);
    visual.simulate_mouse_move(at, None, Default::default());
    settle(visual);
    visual.simulate_click(at, Default::default());
    settle(visual);
    settle(visual);
}
