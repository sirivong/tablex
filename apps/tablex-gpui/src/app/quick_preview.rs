//! Quick structure preview: a card with the columns of a table, view or materialized view (name, type, null, key, comment) and the
//! estimates the tree already read (rows, size, comment), without opening a tab. The rows of a connection, a MongoDB collection or view
//! and a Redis key have a card of facts too (see `quick_facts`), shown, cached and dropped the same way.
//!
//! * resting the pointer on such a row for a moment (the tooltip delay) shows the card beside the tree, level with the row. It is
//!   shown when its answer is there ([`WAIT`] at most without one). The pointer can go onto it: it stays while the pointer is on
//!   it or on a row with a card, and goes [`GRACE`] after it left both, or at once on a press outside it, a scroll, a key press
//!   and when the window loses the focus. With a card open, another row takes its place once the pointer is still on it
//!   ([`SETTLE`]), so rows crossed on the way to the card do not. The setting `navigation.show_hover_details` turns this off;
//! * Space on the selected row shows it next to the tree, stays while the selection moves (it follows an arrow key to the next row that
//!   has one), and Space again, Esc, or a selection that has none closes it.
//!
//! The columns come from metadata that is already loaded when it can be (a table tab whose Properties were read, or a card shown a
//! moment ago: a small cache, dropped when the tree refreshes), else one `describe_object` on the connection's session, off the UI
//! thread. The read belongs to the card: closing the card drops the task, so a pointer that moved on does not keep a read waiting, and its
//! answer is not applied. Every SQL driver that describes tables is covered; a driver that does not gets no card. A connection's card reads
//! nothing from the server; a collection's and a key's are read like a table's.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use engine_driver_api::sql::TableProperties;
use gpui::{AnyElement, Entity, EntityId, Pixels, Point, SharedString, StyleRefinement, Subscription, Task, WeakEntity};

use super::data_dictionary::job::{MongoSource, SessionMongo};
use super::mongo_admin::MongoNodeTarget;
use super::object_actions::ObjectKind;
use super::quick_facts::{self, Facts};
use super::redis::RedisTarget;
use super::*;
use crate::properties_model::PropertiesKey;
#[cfg(test)]
use crate::redis::KeyInfo;

/// Columns the card lists; the rest is counted.
const MAX_COLUMNS: usize = 16;
/// Reads kept for the next card.
const CACHE: usize = 16;
/// How long the pointer rests on a row before its card is read: the tooltip delay.
const DELAY: Duration = Duration::from_millis(500);
/// With a card open: how long the pointer is still on another row before that row's card takes its place, so a sweep reads nothing.
const SETTLE: Duration = Duration::from_millis(100);
/// How long a read may take before the card shows without its answer.
const WAIT: Duration = Duration::from_millis(300);
/// How long the card stays once the pointer has left it and the rows: the time to get from one to the other.
const GRACE: Duration = Duration::from_millis(200);
/// The card is no taller than this, nor than the window: it lists fewer entries instead.
const MAX_HEIGHT: f32 = 420.0;
/// The height of a line of the card.
const LINE: f32 = 18.0;
/// Between the tree and the card, and the card and the window's edge.
const GAP: f32 = 8.0;
/// The card is as wide as what it says, within these: the facts, and the columns with their comments.
const MIN_WIDTH: f32 = 200.0;
const FACTS_WIDTH: f32 = 440.0;
const COLUMNS_WIDTH: f32 = 520.0;

#[cfg(test)]
thread_local! {
    /// How many times a card was rendered on this thread (tests only).
    pub(in crate::app) static CARD_RENDERS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// A row whose facts were read, on the session they were read on.
#[derive(Clone, PartialEq)]
struct FactsKey {
    id: NavigatorNodeId,
    session: u64,
}

/// A cache of the last [`CACHE`] reads, the one used last at the end.
fn lru_get<K: PartialEq, V>(cache: &mut Vec<(K, Arc<V>)>, key: &K) -> Option<Arc<V>> {
    let at = cache.iter().position(|(cached, _)| cached == key)?;
    let entry = cache.remove(at);
    let found = Arc::clone(&entry.1);
    cache.push(entry);
    Some(found)
}

fn lru_put<K: PartialEq, V>(cache: &mut Vec<(K, Arc<V>)>, key: K, value: Arc<V>) {
    cache.retain(|(cached, _)| *cached != key);
    cache.push((key, value));
    if cache.len() > CACHE {
        cache.remove(0);
    }
}

/// What the app keeps for the card.
#[derive(Default)]
pub(super) struct QuickPreviewState {
    /// Descriptions read for a card, the last one used last.
    cache: Vec<(PropertiesKey, Arc<TableProperties>)>,
    /// The facts read for a collection or a key, the last one used last.
    facts: Vec<(FactsKey, Arc<Facts>)>,
    /// The card Space opened: its row and the card.
    pinned: Option<(NavigatorNodeId, Entity<QuickPreviewCard>)>,
    hover: Hover,
    /// The rows (by place) whose names the tree cuts, as last laid out: with the hover card off they get a plain tooltip.
    cut_rows: Rc<RefCell<HashMap<usize, SharedString>>>,
    /// Descriptions and facts asked of the driver (tests count them).
    #[cfg(test)]
    pub(super) reads: usize,
    /// What answers a collection card's reads in a test (no MongoDB server in the tests that are not live).
    #[cfg(test)]
    pub(super) mongo_source: Option<Arc<dyn Fn() -> Box<dyn MongoSource> + Send + Sync>>,
    /// What answers a key card's read in a test, given the key's raw name.
    #[cfg(test)]
    #[allow(clippy::type_complexity)] // the seam of a test: one closure
    pub(super) redis_info: Option<Arc<dyn Fn(&str) -> Result<Option<KeyInfo>, String> + Send + Sync>>,
}

impl QuickPreviewState {
    fn cached(&mut self, key: &PropertiesKey) -> Option<Arc<TableProperties>> {
        lru_get(&mut self.cache, key)
    }

    fn remember(&mut self, key: PropertiesKey, properties: Arc<TableProperties>) {
        lru_put(&mut self.cache, key, properties);
    }

    /// The tree refreshed (a node, a connection, a structure change): what was read may be out of date.
    pub(super) fn forget(&mut self) {
        self.cache.clear();
        self.facts.clear();
    }

    /// Facts kept for the next card (tests).
    #[cfg(test)]
    pub(super) fn facts_len(&self) -> usize {
        self.facts.len()
    }

    /// The row the pinned card is of.
    pub(super) fn pinned_row(&self) -> Option<&NavigatorNodeId> {
        self.pinned.as_ref().map(|(id, _)| id)
    }
}

/// The card under the pointer.
#[derive(Default)]
struct Hover {
    /// The row the pointer is on: its place in the list (what GPUI keeps the hover of) and what it is.
    over: Option<(usize, NavigatorNodeId)>,
    /// The card on screen.
    shown: Option<(NavigatorNodeId, Entity<QuickPreviewCard>)>,
    /// The card of `over`, its read in flight.
    next: Option<(NavigatorNodeId, Entity<QuickPreviewCard>)>,
    /// The rest before the read, then the limit before the card shows without its answer.
    wait: Option<Task<()>>,
    /// The pointer left the card and the rows: the card goes when this ends.
    grace: Option<Task<()>>,
    on_card: bool,
    /// The pointer is on a row's warning triangle, whose tooltip wins over the card.
    on_problem: bool,
    /// A key press and the window losing the focus close the card.
    closers: Vec<Subscription>,
}

/// How a card's read starts.
enum Started {
    Ready(Arc<TableProperties>),
    Facts(Arc<Facts>),
    Failed(String),
    Pending(Task<()>),
}

enum Phase {
    Loading,
    Ready(Arc<TableProperties>),
    /// The card of a connection, a collection or a key.
    Facts(Arc<Facts>),
    Failed(String),
}

pub(in crate::app) struct QuickPreviewCard {
    /// Told where the pointer is: on the card, or pressing outside it.
    root: WeakEntity<AppRoot>,
    /// `schema.table`, a connection's name, `database.collection`, a key.
    title: String,
    /// The card of a table, not of facts.
    table: bool,
    /// Only the keys of the table were read (DynamoDB).
    keys_only: bool,
    /// The estimates and the comment of a table, as the tree has read them.
    stats: Vec<String>,
    /// The top left corner: right of the tree, level with the row.
    at: Point<Pixels>,
    phase: Phase,
    /// The read in flight; dropped with the card.
    _load: Option<Task<()>>,
}

impl QuickPreviewCard {
    fn begin(&mut self, started: Started) {
        match started {
            Started::Ready(properties) => self.phase = Phase::Ready(properties),
            Started::Facts(facts) => self.phase = Phase::Facts(facts),
            Started::Failed(error) => self.phase = Phase::Failed(error),
            Started::Pending(task) => self._load = Some(task),
        }
    }

    fn finish(&mut self, result: Result<Arc<TableProperties>, String>, cx: &mut Context<Self>) {
        self.phase = match result {
            Ok(properties) => Phase::Ready(properties),
            Err(error) => Phase::Failed(error),
        };
        cx.notify();
    }

    fn finish_facts(&mut self, result: Result<Arc<Facts>, String>, cx: &mut Context<Self>) {
        self.phase = match result {
            Ok(facts) => Phase::Facts(facts),
            Err(error) => Phase::Failed(error),
        };
        cx.notify();
    }

    #[cfg(test)]
    pub(in crate::app) fn facts_for_test(&self) -> Option<Arc<Facts>> {
        match &self.phase {
            Phase::Facts(facts) => Some(Arc::clone(facts)),
            _ => None,
        }
    }

    /// The error a card that failed shows.
    #[cfg(test)]
    pub(in crate::app) fn error_for_test(&self) -> Option<String> {
        match &self.phase {
            Phase::Failed(error) => Some(error.clone()),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(in crate::app) fn columns_for_test(&self) -> Option<Vec<String>> {
        match &self.phase {
            Phase::Ready(properties) => Some(properties.columns.iter().map(|column| column.name.clone()).collect()),
            _ => None,
        }
    }
}

fn key_flag(text: &'static str, color: gpui::Rgba) -> gpui::Div {
    div().w(px(16.0)).text_size(px(9.0)).font_weight(gpui::FontWeight::SEMIBOLD).text_color(color).child(text)
}

/// One cell of a row of the card: as tall as its text, a line at least.
fn cell() -> gpui::Div {
    div().min_h(px(LINE)).flex().items_start().gap(px(6.0))
}

/// Text that wraps to at most `lines` lines, the last one ending in an ellipsis.
fn wrapped(text: impl Into<SharedString>, lines: usize) -> gpui::Div {
    div().min_w_0().line_clamp(lines).text_ellipsis().child(text.into())
}

fn column() -> gpui::Div {
    div().flex().flex_col()
}

/// The width of `text` on one line, at `size`, in the interface font.
fn text_width(window: &Window, size: f32, text: &str) -> Pixels {
    let line = SharedString::from(text.lines().next().unwrap_or_default().to_owned());
    let run = gpui::TextRun { len: line.len(), font: window.text_style().font(), color: gpui::Hsla::default(), background_color: None, underline: None, strikethrough: None };
    window.text_system().shape_line(line, px(size), &[run], None).width
}

/// The width of a column of the card: its widest text, `cap` at most. Every row's cell is set to it, so the columns stay in
/// step when a row wraps.
fn column_width<'a>(window: &Window, size: f32, cap: f32, texts: impl Iterator<Item = &'a str>) -> Pixels {
    let widest = texts.map(|text| text_width(window, size, text)).fold(px(0.0), Pixels::max);
    (widest.ceil() + px(1.0)).min(px(cap))
}

/// The card's frame: width, padding, border and shadow, the same for every kind.
fn frame(max_width: Pixels) -> gpui::Div {
    column()
        .debug_selector(|| "quick-preview".into())
        .min_w(px(MIN_WIDTH))
        .max_w(max_width)
        .gap(px(6.0))
        .p(px(10.0))
        .bg(theme::background())
        .border_1()
        .border_color(theme::border())
        .rounded(px(6.0))
        .shadow_md()
        .text_size(px(12.0))
        .line_height(px(LINE))
        .text_color(theme::text())
}

fn name_line(name: String) -> gpui::Div {
    wrapped(name.clone(), 2).debug_selector(move || format!("sidebar-tooltip-name {name}")).font_weight(gpui::FontWeight::SEMIBOLD)
}

/// The card of a connection, a collection or a key: its name (and the logo of a connection's type), the facts, the first `shown`
/// entries of its list, the notes.
fn render_facts(facts: &Facts, shown: usize, window: &Window) -> AnyElement {
    let logo = facts.kind.and_then(super::navigator_ui::connection_brand_asset).map(|asset| crate::brand_logo::brand_logo(asset, 16.0));
    let header = div().flex().items_start().gap(px(6.0)).children(logo).child(name_line(facts.title.clone()));
    let label_width = column_width(window, 11.5, 180.0, facts.rows.iter().map(|row| row.label.as_str()));
    let rows = facts.rows.iter().map(|row| {
        let selector = format!("quick-preview-fact {}", row.label);
        let label = format!("quick-preview-label {}", row.label);
        div()
            .flex()
            .items_start()
            .gap(px(12.0))
            .child(cell().debug_selector(move || label.clone()).flex_shrink_0().w(label_width).text_color(theme::text_muted()).child(wrapped(row.label.clone(), 2)))
            .child(
                cell()
                    .debug_selector(move || selector.clone())
                    .min_w_0()
                    .children(row.tag.as_ref().map(|ty| super::connection_policy::type_badge(ty, "quick-preview-type-badge".into())))
                    .child(wrapped(row.value.clone(), 3)),
            )
    });
    let list = facts.list_heading.as_ref().map(|heading| {
        let items = &facts.list[..shown.min(facts.list.len())];
        let marked = items.iter().any(|item| !item.marks.is_empty());
        let name_width = column_width(window, 11.5, 180.0, items.iter().map(|item| item.name.as_str()));
        // A mark is its text, its padding and its border; a gap between two.
        let marks_width = items
            .iter()
            .map(|item| item.marks.iter().map(|mark| text_width(window, 10.0, mark).ceil() + px(11.0)).fold(px(0.0), |sum, width| sum + width + px(4.0)))
            .fold(px(0.0), Pixels::max);
        let mark = |text: &String| div().px(px(4.0)).rounded(px(3.0)).border_1().border_color(theme::border()).text_size(px(10.0)).text_color(theme::text_muted()).child(text.clone());
        column()
            .debug_selector(|| "quick-preview-list".into())
            .text_size(px(11.5))
            .child(cell().text_color(theme::text_muted()).child(heading.clone()))
            .children(items.iter().map(|item| {
                let selector = format!("quick-preview-index {}", item.name);
                div()
                    .debug_selector(move || selector.clone())
                    .flex()
                    .items_start()
                    .gap(px(10.0))
                    .child(cell().flex_shrink_0().w(name_width).child(wrapped(item.name.clone(), 2)))
                    .child(cell().flex_grow(1.0).min_w_0().text_size(px(11.0)).text_color(theme::text_muted()).child(wrapped(item.detail.clone(), 2)))
                    .when(marked, |this| this.child(cell().flex_shrink_0().w(marks_width).gap(px(4.0)).children(item.marks.iter().map(mark))))
            }))
            .when(facts.list_total > items.len(), |this| {
                let more = t!("quick_preview.mongo_more_indexes", count = facts.list_total - items.len()).into_owned();
                this.child(div().debug_selector(|| "quick-preview-more".into()).text_size(px(11.0)).text_color(theme::text_muted()).child(more))
            })
    });
    column()
        .gap(px(6.0))
        .child(header)
        .child(column().debug_selector(|| "quick-preview-facts".into()).text_size(px(11.5)).children(rows))
        .children(list)
        // A note wraps rather than widening the card for itself.
        .children(facts.notes.iter().map(|note| div().debug_selector(|| "quick-preview-note".into()).max_w(px(320.0)).text_size(px(11.0)).text_color(theme::text_muted()).child(note.clone())))
        .into_any_element()
}

fn null_text(nullable: bool) -> &'static str {
    if nullable {
        "NULL"
    } else {
        "NOT NULL"
    }
}

/// The first `shown` columns of a table: flag, name, type, null and, when any of them has one, the comment.
fn render_columns(properties: &TableProperties, shown: usize, keys_only: bool, window: &Window) -> AnyElement {
    let foreign: std::collections::HashSet<&str> = properties.foreign_keys.iter().flatten().flat_map(|key| key.columns.iter().map(String::as_str)).collect();
    let shown = &properties.columns[..shown.min(properties.columns.len())];
    let commented = shown.iter().any(|column| column.comment.as_deref().is_some_and(|comment| !comment.is_empty()));
    let name_width = column_width(window, 11.5, 180.0, shown.iter().map(|column| column.name.as_str()));
    let type_width = column_width(window, 11.5, 140.0, shown.iter().map(|column| column.data_type.as_str()));
    let null_width = column_width(window, 10.0, 80.0, shown.iter().map(|column| null_text(column.nullable)));
    let rows = shown.iter().map(|column| {
        let flag = if column.primary_key {
            key_flag("PK", theme::accent())
        } else if foreign.contains(column.name.as_str()) {
            key_flag("FK", theme::text_muted())
        } else {
            key_flag("", theme::text_muted())
        };
        let (row, data_type) = (format!("quick-preview-column {}", column.name), format!("quick-preview-type {}", column.name));
        div()
            .debug_selector(move || row.clone())
            .flex()
            .items_start()
            .gap(px(8.0))
            .child(cell().flex_shrink_0().child(flag))
            .child(cell().flex_shrink_0().w(name_width).child(wrapped(column.name.clone(), 2)))
            .child(cell().debug_selector(move || data_type.clone()).flex_shrink_0().w(type_width).text_color(theme::text_muted()).child(wrapped(column.data_type.clone(), 2)))
            .child(cell().flex_shrink_0().w(null_width).text_size(px(10.0)).text_color(theme::text_muted()).child(null_text(column.nullable)))
            .when(commented, |this| this.child(cell().min_w_0().text_size(px(11.0)).text_color(theme::text_muted()).child(wrapped(column.comment.clone().unwrap_or_default(), 2))))
    });
    column()
        .debug_selector(|| "quick-preview-columns".into())
        .text_size(px(11.5))
        .children(rows)
        .when(keys_only, |this| {
            this.child(div().debug_selector(|| "quick-preview-keys-only".into()).text_size(px(11.0)).text_color(theme::text_muted()).child(t!("quick_preview.keys_only")))
        })
        .when(properties.columns.len() > shown.len(), |this| {
            let more = t!("quick_preview.more_columns", count = properties.columns.len() - shown.len()).into_owned();
            this.child(div().debug_selector(|| "quick-preview-more".into()).text_size(px(11.0)).text_color(theme::text_muted()).child(more))
        })
        .when(properties.columns.is_empty(), |this| this.child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(t!("quick_preview.no_columns"))))
        .into_any_element()
}

/// Builds the card with the first `shown` of its list entries.
type BuildCard = Box<dyn Fn(usize, &Window, &gpui::App) -> gpui::Stateful<gpui::Div>>;

/// A card with as many of its list entries as `height` holds: it lays the card out to know, and `build(shown)` counts the rest
/// in its "and N more" line, so nothing is cut and nothing scrolls.
struct Fitted {
    build: BuildCard,
    entries: usize,
    /// The card's widest, which a trial layout is given (without a definite width text is measured unwrapped), and its tallest.
    width: Pixels,
    height: Pixels,
    card: Option<AnyElement>,
}

impl gpui::Element for Fitted {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<gpui::ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(&mut self, _: Option<&gpui::GlobalElementId>, _: Option<&gpui::InspectorElementId>, window: &mut Window, cx: &mut gpui::App) -> (gpui::LayoutId, ()) {
        let room = gpui::size(gpui::AvailableSpace::Definite(self.width), gpui::AvailableSpace::MaxContent);
        let fits = |shown: usize, window: &mut Window, cx: &mut gpui::App| (self.build)(shown, window, cx).into_any_element().layout_as_root(room, window, cx).height <= self.height;
        let mut shown = self.entries;
        if !fits(shown, window, cx) {
            // The most entries that fit, by halves: a card is laid out a handful of times, once for each change of it.
            let (mut most, mut over) = (0, shown);
            while over - most > 1 {
                let half = most + (over - most) / 2;
                if fits(half, window, cx) {
                    most = half;
                } else {
                    over = half;
                }
            }
            shown = most;
        }
        let mut card = (self.build)(shown, window, cx);
        // In a window with no room even for the card without entries.
        if shown == 0 {
            card = card.max_h(self.height).overflow_hidden();
        }
        let mut card = card.into_any_element();
        let layout = card.request_layout(window, cx);
        self.card = Some(card);
        (layout, ())
    }

    fn prepaint(&mut self, _: Option<&gpui::GlobalElementId>, _: Option<&gpui::InspectorElementId>, _: gpui::Bounds<Pixels>, _: &mut (), window: &mut Window, cx: &mut gpui::App) {
        if let Some(card) = &mut self.card {
            card.prepaint(window, cx);
        }
    }

    fn paint(&mut self, _: Option<&gpui::GlobalElementId>, _: Option<&gpui::InspectorElementId>, _: gpui::Bounds<Pixels>, _: &mut (), _: &mut (), window: &mut Window, cx: &mut gpui::App) {
        if let Some(card) = &mut self.card {
            card.paint(window, cx);
        }
    }
}

impl QuickPreviewCard {
    /// How many entries its list has to show: the columns of a table, the indexes of a collection.
    fn entries(&self) -> usize {
        match &self.phase {
            Phase::Facts(facts) => facts.list.len(),
            Phase::Ready(properties) => properties.columns.len().min(MAX_COLUMNS),
            Phase::Loading | Phase::Failed(_) => 0,
        }
    }

    /// The widest this card may be, where it is in `window`.
    fn max_width(&self, window: &Window) -> Pixels {
        let widest = if matches!(self.phase, Phase::Ready(_)) { COLUMNS_WIDTH } else { FACTS_WIDTH };
        // What is left beside the tree; with less than the narrowest card, snapping to the window moves it left.
        let room = window.viewport_size().width - self.at.x - px(GAP);
        room.min(px(widest)).max(px(MIN_WIDTH))
    }

    /// The card with the first `shown` of its list entries; `card` is this one's id.
    fn draw(&self, card: EntityId, shown: usize, window: &Window) -> gpui::Stateful<gpui::Div> {
        let (hover_root, press_root) = (self.root.clone(), self.root.clone());
        // The card takes the mouse: what lies under it gets no hover, click or scroll through it.
        let frame = frame(self.max_width(window))
            .id("quick-preview")
            .occlude()
            .on_hover(move |hovered, _, cx| {
                let _ = hover_root.update(cx, |root, cx| root.hover_quick_preview_card(card, *hovered, cx));
            })
            .on_mouse_down_out(move |_, _, cx| {
                let _ = press_root.update(cx, |root, cx| root.close_hover_preview(cx));
            });
        let header = || {
            column()
                .gap(px(2.0))
                .child(name_line(self.title.clone()))
                .children(self.stats.iter().map(|line| wrapped(line.clone(), 2).text_size(px(11.0)).text_color(theme::text_muted())))
        };
        match &self.phase {
            Phase::Facts(facts) => frame.child(render_facts(facts, shown, window)),
            Phase::Loading => {
                let text = if self.table { t!("quick_preview.loading") } else { t!("quick_preview.loading_facts") };
                frame.child(header()).child(div().debug_selector(|| "quick-preview-loading".into()).text_size(px(11.0)).text_color(theme::text_muted()).child(text))
            }
            Phase::Failed(error) => frame
                .child(header())
                .child(div().debug_selector(|| "quick-preview-error".into()).max_w(px(320.0)).text_size(px(11.0)).text_color(theme::danger()).child(error.clone())),
            Phase::Ready(properties) => frame.child(header()).child(render_columns(properties, shown, self.keys_only, window)),
        }
    }
}

impl Render for QuickPreviewCard {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        CARD_RENDERS.with(|renders| renders.set(renders.get() + 1));
        let (card, id) = (cx.entity(), cx.entity_id());
        let fitted = Fitted {
            build: Box::new(move |shown, window, cx| card.read(cx).draw(id, shown, window)),
            entries: self.entries(),
            width: self.max_width(window),
            height: px(MAX_HEIGHT).min(window.viewport_size().height - px(2.0 * GAP)),
            card: None,
        };
        // The view covers the window, so that it can be cached; only the card in it takes room.
        div().size_full().child(gpui::deferred(gpui::anchored().position(self.at).snap_to_window_with_margin(px(GAP)).child(fitted)).with_priority(3))
    }
}

#[cfg(test)]
impl AppRoot {
    pub(in crate::app) fn quick_preview_pinned(&self) -> Option<Entity<QuickPreviewCard>> {
        self.quick_preview.pinned.as_ref().map(|(_, card)| card.clone())
    }

    pub(in crate::app) fn quick_preview_pinned_row(&self) -> Option<NavigatorNodeId> {
        self.quick_preview.pinned_row().cloned()
    }

    pub(in crate::app) fn quick_preview_reads(&self) -> usize {
        self.quick_preview.reads
    }

    /// The description the next card of the table `id` finds as read a moment ago (tests and captures).
    pub(in crate::app) fn quick_preview_seed(&mut self, id: &NavigatorNodeId, properties: TableProperties) {
        let NavigatorNodeId::Object { connection, database, schema, object } = id else { return };
        let session = self.driver_runtime.connection_ids.get(connection).copied().unwrap_or(0);
        let key = PropertiesKey { connection: connection.clone(), database: database.clone(), schema: schema.clone(), object: object.clone(), session };
        self.quick_preview.remember(key, Arc::new(properties));
    }
}

impl AppRoot {
    /// Whether the row `id` is one that shows a card: a table, view or materialized view of a SQL connection, a connection, a MongoDB
    /// collection or view, a Redis key. What the tree draws reads only this (the tree and the connections: what it asks is watched); a
    /// driver that cannot describe a table says so in the card.
    pub(in crate::app) fn quick_preview_row(&self, id: &NavigatorNodeId) -> bool {
        match id {
            NavigatorNodeId::Object { connection, .. } => {
                // DynamoDB has no DDL dialect, and its driver describes its tables.
                ObjectKind::of(self.navigator.object_kind(id)).is_some() && self.saved_connections.iter().find(|saved| saved.matches_id(connection)).is_some_and(|saved| crate::sql_ddl::dialect_for(saved.kind).is_some() || saved.kind == ConnectionKind::Dynamodb)
            }
            NavigatorNodeId::Connection { connection } => self.saved_connections.iter().any(|saved| saved.matches_id(connection)),
            NavigatorNodeId::Provider { .. } => self.mongo_node_target(id).is_some_and(|target| target.collection.is_some()) || matches!(self.redis_node_target(id), Some(RedisTarget::Key { .. })),
            _ => false,
        }
    }

    /// [`Self::quick_preview_row`] on a connection whose driver describes tables: what Space (and a test) asks.
    pub(in crate::app) fn quick_preview_supported(&self, id: &NavigatorNodeId) -> bool {
        match id {
            NavigatorNodeId::Object { connection, .. } => self.quick_preview_row(id) && self.sql_describe_supported(connection),
            _ => self.quick_preview_row(id),
        }
    }

    /// The name the card of the row `id` leads with: `schema.table`, a connection's name, `database.collection`, a key.
    pub(in crate::app) fn quick_preview_title(&self, id: &NavigatorNodeId) -> String {
        match id {
            NavigatorNodeId::Object { schema, object, .. } if !schema.is_empty() => format!("{schema}.{object}"),
            NavigatorNodeId::Object { object, .. } => object.clone(),
            NavigatorNodeId::Connection { connection } => self.saved_connections.iter().find(|saved| saved.matches_id(connection)).map(|saved| saved.name.clone()).unwrap_or_default(),
            NavigatorNodeId::Provider { .. } => match (self.mongo_node_target(id), self.redis_node_target(id)) {
                (Some(MongoNodeTarget { database, collection: Some(collection), .. }), _) => format!("{database}.{collection}"),
                (_, Some(RedisTarget::Key { display, .. })) => display,
                _ => String::new(),
            },
            _ => String::new(),
        }
    }

    /// Starts the read of the row `id` for `card`: a table's columns from what is loaded when there is any, else on the driver's session;
    /// a connection's facts at once; a collection's or a key's off the UI thread. `None`: the row has no card.
    fn quick_preview_read(&mut self, id: NavigatorNodeId, card: WeakEntity<QuickPreviewCard>, cx: &mut Context<Self>) -> Option<Started> {
        match &id {
            NavigatorNodeId::Object { .. } => self.table_preview_read(id, card, cx),
            NavigatorNodeId::Connection { connection } => self.connection_facts(connection).map(|facts| Started::Facts(Arc::new(facts))),
            NavigatorNodeId::Provider { .. } => {
                if let Some(target) = self.mongo_node_target(&id).filter(|target| target.collection.is_some()) {
                    return Some(self.mongo_preview_read(id, target, card, cx));
                }
                let Some(RedisTarget::Key { connection, db, key_raw, display, .. }) = self.redis_node_target(&id) else { return None };
                Some(self.redis_preview_read(id, (connection, db, key_raw, display), card, cx))
            }
            _ => None,
        }
    }

    /// The session the facts of `id` are read on (a reconnect makes a new one, so what was read on the old is not shown again).
    fn facts_key(&self, id: &NavigatorNodeId, connection: &str) -> FactsKey {
        FactsKey { id: id.clone(), session: self.driver_runtime.connection_ids.get(connection).copied().unwrap_or(0) }
    }

    /// Reads for the card with `work`; the answer is cached when it is good and applied only while the card lives (it owns the task).
    fn spawn_facts(&mut self, key: FactsKey, work: Task<Result<Facts, String>>, card: WeakEntity<QuickPreviewCard>, cx: &mut Context<Self>) -> Started {
        #[cfg(test)]
        {
            self.quick_preview.reads += 1;
        }
        Started::Pending(cx.spawn(async move |this, cx| {
            let result = work.await.map(Arc::new);
            let _ = this.update(cx, |this, cx| {
                if let Ok(facts) = &result {
                    lru_put(&mut this.quick_preview.facts, key, Arc::clone(facts));
                }
                let _ = card.update(cx, |card, cx| card.finish_facts(result, cx));
                this.quick_preview_answered(card.entity_id(), cx);
            });
        }))
    }

    /// The card of a MongoDB collection or view: `listCollections`, `collStats` and the indexes, on the connection's session.
    fn mongo_preview_read(&mut self, id: NavigatorNodeId, target: MongoNodeTarget, card: WeakEntity<QuickPreviewCard>, cx: &mut Context<Self>) -> Started {
        let key = self.facts_key(&id, &target.connection);
        if let Some(facts) = lru_get(&mut self.quick_preview.facts, &key) {
            return Started::Facts(facts);
        }
        let (database, collection) = (target.database.clone(), target.collection.clone().unwrap_or_default());
        let mut source = match self.mongo_preview_source(&target, &collection) {
            Ok(source) => source,
            Err(error) => return Started::Failed(error),
        };
        let work = cx.background_executor().spawn(async move { smol::unblock(move || quick_facts::read_collection(&mut *source, &database, &collection)).await });
        self.spawn_facts(key, work, card, cx)
    }

    fn mongo_preview_source(&self, target: &MongoNodeTarget, collection: &str) -> Result<Box<dyn MongoSource>, String> {
        #[cfg(test)]
        if let Some(make) = &self.quick_preview.mongo_source {
            return Ok(make());
        }
        if let Some(service) = self.scenario_ui.service.as_ref() {
            let indexes = service.fixture().list_mongo_indexes(&target.connection, &target.database, collection);
            return Ok(Box::new(quick_facts::FixtureMongo { indexes }));
        }
        let session = self.driver_runtime.sessions.get(&target.connection).cloned().ok_or_else(|| t!("app_dialogs.the_mongodb_connection_is_not").into_owned())?;
        Ok(Box::new(SessionMongo::new(session, target.database.clone(), None)))
    }

    /// The card of a Redis key: the `redis.key_info` read of the key tab (never the value), on the connection's session.
    fn redis_preview_read(&mut self, id: NavigatorNodeId, (connection, db, key_raw, display): (String, String, String, String), card: WeakEntity<QuickPreviewCard>, cx: &mut Context<Self>) -> Started {
        let key = self.facts_key(&id, &connection);
        if let Some(facts) = lru_get(&mut self.quick_preview.facts, &key) {
            return Started::Facts(facts);
        }
        let no_key = || t!("redis.the_server_returned_no_key").into_owned();
        #[cfg(test)]
        if let Some(read) = self.quick_preview.redis_info.clone() {
            let work = cx.background_executor().spawn(async move { read(&key_raw).and_then(|info| info.ok_or_else(no_key)).map(|info| quick_facts::redis_facts(&display, &db, &info)) });
            return self.spawn_facts(key, work, card, cx);
        }
        if let Some(service) = self.scenario_ui.service.as_ref() {
            let name = crate::redis::decode_key(&key_raw).map(|bytes| String::from_utf8_lossy(&bytes).into_owned()).unwrap_or_default();
            return match service.fixture().redis().ok_or_else(no_key).and_then(|redis| redis.key_info(db.parse().unwrap_or(0), &name)) {
                Ok(info) => Started::Facts(Arc::new(quick_facts::redis_facts(&display, &db, &info))),
                Err(error) => Started::Failed(error),
            };
        }
        let prepared = match self.begin_driver_query(&connection) {
            Ok(prepared) => prepared,
            Err(error) => return Started::Failed(error.to_string()),
        };
        let request = engine_driver_api::QueryRequest {
            kind: crate::redis::KIND_KEY_INFO.into(),
            operation_id: prepared.runner.operation_id(),
            database: Some(db.clone()),
            object: None,
            offset: 0,
            limit: 0,
            payload: crate::redis::key_payload(&key_raw),
        };
        let request_json = serde_json::to_string(&request).expect("key info request serializes");
        let super::drivers::PreparedDriverQuery { session, runner, operation } = prepared;
        let work = cx.background_executor().spawn(async move {
            smol::unblock(move || match super::redis::read_key_info(session, runner, operation, &request_json) {
                Ok(Some(info)) => Ok(quick_facts::redis_facts(&display, &db, &info)),
                Ok(None) => Err(no_key()),
                Err(error) => Err(quick_facts::redis_error(&error)),
            })
            .await
        });
        self.spawn_facts(key, work, card, cx)
    }

    /// The columns of a table, view or materialized view (see [`Self::quick_preview_read`]).
    fn table_preview_read(&mut self, id: NavigatorNodeId, card: WeakEntity<QuickPreviewCard>, cx: &mut Context<Self>) -> Option<Started> {
        let NavigatorNodeId::Object { connection, database, schema, object } = &id else { return None };
        let key = PropertiesKey {
            connection: connection.clone(),
            database: database.clone(),
            schema: schema.clone(),
            object: object.clone(),
            session: self.driver_runtime.connection_ids.get(connection).copied().unwrap_or(0),
        };
        // The estimates of the table's namespace (read once for all its tables) are asked for with the card.
        self.ensure_table_stats(&id, cx);
        // A hover must not scan a table DynamoDB bills by the item: its card lists the keys and index attributes only, and so
        // not what a table tab's Properties read from a sample.
        let read_items = !self.keys_only_preview(&id);
        if let Some(properties) = read_items.then(|| self.loaded_properties(&key)).flatten().or_else(|| self.quick_preview.cached(&key)) {
            return Some(Started::Ready(properties));
        }
        if let Some(service) = self.scenario_ui.service.as_ref() {
            return Some(match crate::ui_fixture_properties::table_properties(service.scenario().fixture, &key.connection, &key.schema, &key.object) {
                Ok(properties) => Started::Ready(Arc::new(properties)),
                Err(error) => Started::Failed(error),
            });
        }
        let work = match self.spawn_describe_reading(&key, read_items, cx) {
            Ok(work) => work,
            Err(error) => return Some(Started::Failed(error.to_string())),
        };
        #[cfg(test)]
        {
            self.quick_preview.reads += 1;
        }
        Some(Started::Pending(cx.spawn(async move |this, cx| {
            let result = work.await.map(Arc::new).map_err(|error| crate::sessions::redact_secrets(&error.to_string()));
            let _ = this.update(cx, |this, cx| {
                if let Ok(properties) = &result {
                    this.quick_preview.remember(key, Arc::clone(properties));
                }
                let _ = card.update(cx, |card, cx| card.finish(result, cx));
                this.quick_preview_answered(card.entity_id(), cx);
            });
        })))
    }

    /// Whether the card of `id` is read without the table's items (DynamoDB).
    fn keys_only_preview(&self, id: &NavigatorNodeId) -> bool {
        let NavigatorNodeId::Object { connection, .. } = id else { return false };
        self.saved_connections.iter().any(|saved| saved.matches_id(connection) && saved.kind == crate::connections::ConnectionKind::Dynamodb)
    }

    /// The columns of `key` as a table tab of this connection already read them (its Properties).
    fn loaded_properties(&self, key: &PropertiesKey) -> Option<Arc<TableProperties>> {
        self.workspace.tabs().iter().find_map(|tab| {
            let props = &self.workspace.runtime(tab.id)?.columns_panel.props;
            (props.key.as_ref() == Some(key) && props.status == crate::properties_model::LoadStatus::Loaded).then(|| props.data.clone()).flatten()
        })
    }

    /// Space on the selected row: shows the card next to the tree, or hides it when it is shown for that row. `false`: the row has none.
    pub(in crate::app) fn toggle_quick_preview(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(id) = self.navigator.selected().cloned().filter(|id| self.quick_preview_supported(id)) else { return false };
        if self.quick_preview.pinned_row() == Some(&id) {
            self.quick_preview.pinned = None;
        } else {
            self.pin_quick_preview(id, cx);
        }
        cx.notify();
        true
    }

    fn pin_quick_preview(&mut self, id: NavigatorNodeId, cx: &mut Context<Self>) {
        let card = self.new_quick_preview_card(&id, cx);
        self.quick_preview.pinned = card.map(|card| (id, card));
    }

    /// The card of the row `id`, its read started. `None`: the row has none.
    fn new_quick_preview_card(&mut self, id: &NavigatorNodeId, cx: &mut Context<Self>) -> Option<Entity<QuickPreviewCard>> {
        let card = QuickPreviewCard {
            root: cx.weak_entity(),
            title: self.quick_preview_title(id),
            table: matches!(id, NavigatorNodeId::Object { .. }),
            keys_only: self.keys_only_preview(id),
            stats: Vec::new(),
            at: self.quick_preview_anchor(id).unwrap_or_default(),
            phase: Phase::Loading,
            _load: None,
        };
        let card = cx.new(|_| card);
        let started = self.quick_preview_read(id.clone(), card.downgrade(), cx)?;
        let stats = self.quick_preview_stats(id);
        card.update(cx, |card, _| {
            card.stats = stats;
            card.begin(started);
        });
        Some(card)
    }

    fn quick_preview_stats(&self, id: &NavigatorNodeId) -> Vec<String> {
        self.table_stats_of(id).map(|stats| stats.tooltip_lines()).unwrap_or_default()
    }

    /// The estimates arrived: the cards that wait for them say them, and only those cards are told.
    pub(super) fn refresh_quick_preview_stats(&mut self, cx: &mut Context<Self>) {
        let state = &self.quick_preview;
        let cards: Vec<_> = [&state.hover.shown, &state.hover.next, &state.pinned].into_iter().flatten().cloned().collect();
        for (id, card) in cards {
            let stats = self.quick_preview_stats(&id);
            card.update(cx, |card, cx| {
                if card.stats != stats {
                    card.stats = stats;
                    cx.notify();
                }
            });
        }
    }

    /// The pointer came to, or left, the row at `index` of the tree, a row that has a card.
    pub(in crate::app) fn hover_quick_preview(&mut self, index: usize, id: &NavigatorNodeId, hovered: bool, window: &mut Window, cx: &mut Context<Self>) {
        let hover = &mut self.quick_preview.hover;
        if !hovered {
            if hover.over.as_ref().is_some_and(|(at, _)| *at == index) {
                hover.over = None;
                hover.next = None;
                hover.wait = None;
                self.leave_hover_preview(cx);
            }
            return;
        }
        hover.over = Some((index, id.clone()));
        hover.next = None;
        hover.wait = None;
        hover.grace = None;
        if hover.closers.is_empty() {
            let root = cx.weak_entity();
            hover.closers = vec![
                // Deferred: a key may be dispatched from inside an update of the app.
                cx.intercept_keystrokes(move |_, _, cx| {
                    let root = root.clone();
                    cx.defer(move |cx| {
                        let _ = root.update(cx, |this, cx| this.close_hover_preview(cx));
                    });
                }),
                cx.observe_window_activation(window, |this, window, cx| {
                    if !window.is_window_active() {
                        this.close_hover_preview(cx);
                    }
                }),
            ];
        }
        if hover.on_problem || hover.shown.as_ref().is_some_and(|(shown, _)| shown == id) {
            return;
        }
        if hover.shown.is_some() {
            self.await_hover_preview(SETTLE, cx);
        } else if self.quick_preview.pinned_row() != Some(id) {
            self.await_hover_preview(DELAY, cx);
        }
    }

    /// The pointer is on neither a row with a card nor, perhaps, the card: one that is shown stays for [`GRACE`].
    fn leave_hover_preview(&mut self, cx: &mut Context<Self>) {
        let hover = &self.quick_preview.hover;
        if hover.shown.is_none() {
            self.close_hover_preview(cx);
        } else if !hover.on_card && hover.over.is_none() {
            self.quick_preview.hover.grace = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(GRACE).await;
                let _ = this.update(cx, |this, cx| {
                    if !this.quick_preview.hover.on_card && this.quick_preview.hover.over.is_none() {
                        this.close_hover_preview(cx);
                    }
                });
            }));
        }
    }

    /// The pointer came to, or left, the card `card`; only the pointer's own card cares.
    fn hover_quick_preview_card(&mut self, card: EntityId, hovered: bool, cx: &mut Context<Self>) {
        let hover = &mut self.quick_preview.hover;
        if !hover.shown.as_ref().is_some_and(|(_, shown)| shown.entity_id() == card) {
            return;
        }
        hover.on_card = hovered;
        if hovered {
            // It got there: the rows it crossed on the way take no place.
            hover.grace = None;
            hover.wait = None;
            hover.next = None;
        } else if hover.over.is_none() {
            self.leave_hover_preview(cx);
        }
    }

    /// The pointer moved on the tree: a row that waits to take an open card's place waits until the pointer is still.
    pub(in crate::app) fn move_over_quick_preview_rows(&mut self, cx: &mut Context<Self>) {
        let hover = &self.quick_preview.hover;
        if hover.shown.is_some() && hover.wait.is_some() && hover.next.is_none() {
            self.await_hover_preview(SETTLE, cx);
        }
    }

    /// The pointer came to, or left, a row's warning triangle: no card comes while it is there.
    pub(in crate::app) fn hover_row_problem(&mut self, hovered: bool, cx: &mut Context<Self>) {
        let hover = &mut self.quick_preview.hover;
        hover.on_problem = hovered;
        if hovered {
            hover.wait = None;
            hover.next = None;
        } else if let Some((_, id)) = &hover.over {
            match &hover.shown {
                Some((shown, _)) if shown == id => {}
                Some(_) => self.await_hover_preview(SETTLE, cx),
                None => self.await_hover_preview(DELAY, cx),
            }
        }
    }

    /// Takes the pointer's card and what it waits for away, remembering where the pointer is: a row's warning tooltip shows, or
    /// the row under the pointer has Space's card already.
    pub(in crate::app) fn hide_hover_preview(&mut self, cx: &mut Context<Self>) {
        let hover = &mut self.quick_preview.hover;
        hover.wait = None;
        hover.next = None;
        hover.grace = None;
        hover.on_card = false;
        if hover.shown.take().is_some() {
            cx.notify();
        }
    }

    /// Whether the row at `index` cuts `name`, as last laid out, and what keeps that answer: an element laid over the label that
    /// draws nothing. A change redraws the tree, to attach the plain tooltip or take it away.
    pub(super) fn watch_cut_name(&self, index: usize, name: SharedString) -> (bool, gpui::Canvas<()>) {
        let rows = Rc::clone(&self.quick_preview.cut_rows);
        let cut = rows.borrow().get(&index) == Some(&name);
        let watch = gpui::canvas(
            move |bounds, window, cx| {
                let size = f32::from(window.text_style().font_size.to_pixels(window.rem_size()));
                let cuts = text_width(window, size, &name) > bounds.size.width + px(0.5);
                let changed = match (cuts, rows.borrow().get(&index)) {
                    (true, known) => known != Some(&name),
                    (false, known) => known.is_some(),
                };
                if changed {
                    if cuts {
                        rows.borrow_mut().insert(index, name);
                    } else {
                        rows.borrow_mut().remove(&index);
                    }
                    // A notify from inside a draw is not heard.
                    let view = window.current_view();
                    cx.defer(move |cx| cx.notify(view));
                }
            },
            |_, _, _, _| {},
        );
        (cut, watch)
    }

    /// After `rest` on the row, its card takes the place; one that has no answer [`WAIT`] later shows without it.
    fn await_hover_preview(&mut self, rest: Duration, cx: &mut Context<Self>) {
        self.quick_preview.hover.wait = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(rest).await;
            if !this.update(cx, |this, cx| this.read_hover_preview(cx)).unwrap_or(false) {
                return;
            }
            cx.background_executor().timer(WAIT).await;
            let _ = this.update(cx, |this, cx| {
                if let Some((id, card)) = this.quick_preview.hover.next.take() {
                    this.show_hover_preview(id, card, cx);
                }
            });
        }));
    }

    /// The pointer rested: shows the card of its row, or starts its read (`true`).
    fn read_hover_preview(&mut self, cx: &mut Context<Self>) -> bool {
        let Some((index, id)) = self.quick_preview.hover.over.clone() else { return false };
        // The tree may have changed under a still pointer.
        if self.navigator.visible_index(&id) != Some(index) {
            self.close_hover_preview(cx);
            return false;
        }
        // Space's card of this row is there already.
        if self.quick_preview.pinned_row() == Some(&id) {
            self.hide_hover_preview(cx);
            return false;
        }
        let Some(card) = self.new_quick_preview_card(&id, cx) else {
            self.quick_preview.hover.wait = None;
            return false;
        };
        let waiting = matches!(card.read(cx).phase, Phase::Loading);
        if waiting {
            self.quick_preview.hover.next = Some((id, card));
        } else {
            self.show_hover_preview(id, card, cx);
        }
        waiting
    }

    /// The read of `card` ended: the hover card that waited for it shows.
    fn quick_preview_answered(&mut self, card: EntityId, cx: &mut Context<Self>) {
        if let Some((id, card)) = self.quick_preview.hover.next.take_if(|(_, next)| next.entity_id() == card) {
            self.show_hover_preview(id, card, cx);
        }
    }

    fn show_hover_preview(&mut self, id: NavigatorNodeId, card: Entity<QuickPreviewCard>, cx: &mut Context<Self>) {
        let Some(at) = self.quick_preview_anchor(&id) else {
            self.close_hover_preview(cx);
            return;
        };
        card.update(cx, |card, _| card.at = at);
        let hover = &mut self.quick_preview.hover;
        hover.next = None;
        hover.wait = None;
        hover.on_card = false;
        hover.shown = Some((id, card));
        cx.notify();
    }

    /// Drops the hover card and whatever it was reading.
    pub(in crate::app) fn close_hover_preview(&mut self, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.quick_preview.hover).shown.is_some() {
            cx.notify();
        }
    }

    /// Where the card of the row `id` goes: right of the tree, at the height of the row.
    fn quick_preview_anchor(&self, id: &NavigatorNodeId) -> Option<Point<Pixels>> {
        let index = self.navigator.visible_index(id)?;
        let (list, offset) = {
            let handle = self.sidebar.scroll.0.borrow();
            (handle.base_handle.bounds(), handle.base_handle.offset())
        };
        if list.size.width <= px(0.0) {
            return None;
        }
        let top = (list.top() + offset.y + px(index as f32 * theme::SIDEBAR_ROW_HEIGHT)).max(list.top()).min(list.bottom());
        Some(gpui::point(list.right() + px(GAP), top))
    }

    /// Esc: closes the card Space opened. `false`: there was none.
    pub(in crate::app) fn close_quick_preview(&mut self, cx: &mut Context<Self>) -> bool {
        let closed = self.quick_preview.pinned.take().is_some();
        if closed {
            cx.notify();
        }
        closed
    }

    /// The selection moved (an arrow key): the card follows it to the next table, or goes when the row has none.
    pub(in crate::app) fn follow_quick_preview(&mut self, cx: &mut Context<Self>) {
        if self.quick_preview.pinned.is_none() {
            return;
        }
        match self.navigator.selected().cloned().filter(|id| self.quick_preview_supported(id)) {
            Some(id) if self.quick_preview.pinned_row() != Some(&id) => self.pin_quick_preview(id, cx),
            Some(_) => {}
            None => self.quick_preview.pinned = None,
        }
        cx.notify();
    }

    /// The card on screen (the pointer's, else Space's), part of the window's last layer. It is a cached view of its own, so a
    /// change elsewhere in the app replays it: it renders again when what it says or where it is has changed.
    pub(in crate::app) fn render_quick_preview(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        // Clicking another row (or anything that changes the selection) closes Space's card.
        if self.quick_preview.pinned_row().is_some_and(|id| self.navigator.selected() != Some(id)) {
            self.quick_preview.pinned = None;
        }
        // The pointer's card goes when its row is no longer where it was: the tree changed or scrolled under a still pointer.
        if self.quick_preview.hover.shown.as_ref().is_some_and(|(id, card)| self.quick_preview_anchor(id) != Some(card.read(cx).at)) {
            self.quick_preview.hover = Hover::default();
        }
        let (id, card) = self.quick_preview.hover.shown.as_ref().or(self.quick_preview.pinned.as_ref())?;
        let at = self.quick_preview_anchor(id)?;
        let card = card.clone();
        // A notify from inside a draw is not heard: a card that moved is drawn anew in this one instead.
        let moved = card.update(cx, |card, _| std::mem::replace(&mut card.at, at) != at);
        let view = if moved { card.into_any_element() } else { card.cached(StyleRefinement::default().size_full()).into_any_element() };
        Some(div().absolute().top_0().left_0().size_full().child(view).into_any_element())
    }
}
