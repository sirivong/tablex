use gpui::{div, px, Div, InteractiveElement, ParentElement, Rgba, StatefulInteractiveElement, Styled};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::scroll::{ScrollableMask, Scrollbar, ScrollbarMode};
use gpui_component::{Icon, IconName};

use crate::theme;

/// The shared Lucide catalog: `Lucide::Copy` is `icons/copy.svg`. An icon the app does not carry as a file is
/// listed in `assets::ExtraIcons`, which embeds just that SVG.
pub use gpui_kit_assets::IconName as Lucide;

/// The icon of a menu item, at the 12 px of the app's other menu icons: a `Lucide` name, an `IconName`, or one of
/// the app's own glyph enums.
pub fn menu_icon(icon: impl gpui_component::IconNamed) -> Icon {
    Icon::new(icon).size(px(12.0))
}

pub fn icon_button(
    id: impl Into<gpui::ElementId>,
    icon: IconName,
    tooltip: impl Into<gpui::SharedString>,
) -> Button {
    Button::new(id)
        .icon(Icon::new(icon).size(px(14.0)))
        .compact()
        .ghost()
        .tooltip(tooltip)
}

/// A long context menu that stays inside the window: it scrolls past the window height less the 8 pt margin the popup keeps
/// to each edge (and its border), and `snap_to_window` of the popup then places it, so it never ends half off screen. A menu
/// that fits is unchanged.
pub fn fit_menu_to_window(menu: gpui_component::menu::PopupMenu, window: &gpui::Window) -> gpui_component::menu::PopupMenu {
    menu.scrollable(true).max_h(window.viewport_size().height - px(20.0))
}

pub fn action_button(id_prefix: &'static str, tab_id: u64, label: impl Into<gpui::SharedString>) -> Button {
    Button::new((id_prefix, tab_id))
        .label(label)
        .compact()
        .ghost()
}

pub fn primary_action_button(id_prefix: &'static str, tab_id: u64, label: impl Into<gpui::SharedString>) -> Button {
    Button::new((id_prefix, tab_id))
        .label(label)
        .compact()
        .primary()
}

/// The width of a scrollbar. The kit draws it over the right edge of its scroll area and, while it shows, it takes the
/// presses there. It shows under the pointer (most systems), after a scroll (a Mac trackpad) or always (the system
/// setting, and some lists of the app), so a scroll area with a control at that edge keeps this much clear of it.
pub const SCROLLBAR_GUTTER: gpui::Pixels = Scrollbar::width();

/// A vertical scroll area of `content` on `scroll`, filling its parent: the scrollbar stays visible while the
/// content overflows (the default one shows only while scrolling, so a row cut at the edge has no sign that there
/// is more), and the wheel scrolls it first and goes on to a scrollable parent (a dialog's body) at its end.
/// `id` names the area's scroll state; the caller keeps `scroll` between frames, and pads `content` by
/// [`SCROLLBAR_GUTTER`] on the right where it has a control there.
pub fn scroll_area(id: impl Into<gpui::ElementId>, scroll: &gpui::ScrollHandle, content: impl gpui::IntoElement) -> Div {
    let id: gpui::ElementId = id.into();
    div()
        .relative()
        .flex_1()
        .min_h(px(0.0))
        .child(
            div()
                .id(id.clone())
                .size_full()
                .flex()
                .flex_col()
                .overflow_y_scroll()
                .track_scroll(scroll)
                // Not shrunk to the area: it overflows and scrolls.
                .child(div().w_full().flex_none().child(content)),
        )
        .child(ScrollableMask::new(gpui::Axis::Vertical, scroll).id(id.clone()))
        .child(Scrollbar::vertical(scroll).id(id).mode(ScrollbarMode::Always))
}

pub fn separator() -> Div {
    div().w(px(1.0)).h(px(18.0)).bg(theme::border())
}

/// `text` cut into runs, each marked whether it is a number: digits, and a `+` right after them.
fn number_runs(text: &str) -> Vec<(&str, bool)> {
    let mut runs: Vec<(&str, bool)> = Vec::new();
    let (mut start, mut kind, mut previous_digit) = (0, false, false);
    for (at, character) in text.char_indices() {
        let number = character.is_ascii_digit() || (character == '+' && previous_digit);
        previous_digit = character.is_ascii_digit();
        if at > start && number != kind {
            runs.push((&text[start..at], kind));
            start = at;
        }
        kind = number;
    }
    if start < text.len() {
        runs.push((&text[start..], kind));
    }
    runs
}

/// A line of text with only its numbers in `mono` (so they do not jitter as they change) and the rest in
/// the inherited UI font. Does not wrap.
pub fn numbers_mono(text: &str, mono: &gpui::SharedString) -> Div {
    number_runs(text).into_iter().fold(div().flex().flex_shrink_0().whitespace_nowrap(), |line, (run, number)| {
        line.child(if number { div().font_family(mono.clone()).child(run.to_string()) } else { div().child(run.to_string()) })
    })
}

pub fn status_dot(color: Rgba) -> Div {
    div().size(px(6.0)).rounded(px(3.0)).bg(color)
}

pub fn section_header(title: impl ToString) -> Div {
    div()
        .flex()
        .items_center()
        .h(px(30.0))
        .px(px(12.0))
        .text_size(px(11.0))
        .text_color(theme::text_muted())
        .child(title.to_string())
}

#[cfg(test)]
mod tests {
    use super::number_runs;

    #[test]
    fn only_the_numbers_of_a_text_are_marked() {
        assert_eq!(number_runs("Selected: 16 cells \u{b7} 4 rows"), [("Selected: ", false), ("16", true), (" cells \u{b7} ", false), ("4", true), (" rows", false)]);
        assert_eq!(number_runs("200+ rows"), [("200+", true), (" rows", false)]);
        assert_eq!(number_runs("a + b"), [("a + b", false)]);
        assert_eq!(number_runs(""), []);
    }
}
