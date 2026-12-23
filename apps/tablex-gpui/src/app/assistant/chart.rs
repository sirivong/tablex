//! A ```chart block of an answer, drawn as a chart.
//!
//! The model writes one JSON object with its values inline; [`parse`] checks it against the limits
//! and turns it into the [`ChartModel`] the result charts draw, so the screen, the SVG / PNG export
//! and the colours are theirs. Drawing runs no query, reads no file and touches no network.
//!
//! Parsing happens in the Markdown parser ([`ChartBlocks`], one claim per block node), never per
//! frame: a block that is not closed is not parsed at all, and a closed one is at most
//! [`MAX_JSON_BYTES`]. A block that cannot be drawn shows as its source with a line saying why.
//! The card has one fixed height, so the placeholder of an unfinished block and the chart that
//! replaces it take the same room.

use super::blocks::{closes_fence, opens_fence};
use super::panel::scroll_box;
use super::*;
use crate::app::results::chart::{
    chart_legend, file_stem, plot_element, svg_style, write_chart, ChartExportFormat, ChartScene,
};
use crate::chart_data::{
    parse_time, Aggregation, Categories, ChartData, ChartKind, ChartModel, ChartNote, PointSeries,
    Points, Series, Slice, MAX_PIE_SLICES,
};
use gpui::{App, ClipboardItem, ElementId, SharedString};
use gpui_component::text::markdown_ast::Node;
use gpui_component::text::{MarkdownNode, MarkdownParseContext, MarkdownPlugin};
use gpui_component::ActiveTheme as _;
use serde::Deserialize;
use std::fmt;
use std::rc::Rc;

/// The largest chart block that is read.
pub(super) const MAX_JSON_BYTES: usize = 64 * 1024;
pub(super) const MAX_CATEGORIES: usize = 200;
pub(super) const MAX_SERIES: usize = 8;
const MAX_TITLE_CHARS: usize = 120;
const MAX_LABEL_CHARS: usize = 120;
const MAX_NAME_CHARS: usize = 60;
/// The largest value drawn in a bar, line, area or pie, and the smallest above zero: past these
/// the axis arithmetic (and the pie's `f32`) stops being exact or finite.
const MAX_MAGNITUDE: f64 = 1e21;
const MIN_MAGNITUDE: f64 = 1e-12;
/// The largest scatter coordinate: an axis through one value is widened by 1 on both sides, which
/// an `f64` above this cannot hold.
const MAX_POINT_MAGNITUDE: f64 = 1e15;
/// The longest reason line.
const MAX_REASON_CHARS: usize = 160;
/// How much of a block that is not drawn is shown; Copy hands out all of it.
const SHOWN_SOURCE_CHARS: usize = 8 * 1024;

const CARD_HEIGHT: f32 = 300.0;
const LEGEND_MAX_HEIGHT: f32 = 66.0;

/// A chart that can be drawn.
#[derive(Debug)]
pub(super) struct Chart {
    pub model: Arc<ChartModel>,
    /// The block's data as it was written, for "Copy data".
    pub csv: SharedString,
    /// What a screen reader is told.
    pub label: SharedString,
}

/// Why a block is not drawn.
#[derive(Debug, PartialEq)]
pub(super) enum Refusal {
    TooLarge,
    /// Not the JSON object asked for; the parser's own words.
    Invalid(String),
    Empty,
    TooManyCategories(usize),
    TooManySeries(usize),
    Lengths {
        series: String,
        got: usize,
        want: usize,
    },
    OutOfRange,
    ScatterX,
    NegativePie(String),
    NothingToDraw,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::TooLarge => t!("assistant.chart_too_large", max = MAX_JSON_BYTES / 1024),
            Self::Invalid(detail) => t!("assistant.chart_invalid", detail = detail),
            Self::Empty => t!("assistant.chart_empty"),
            Self::TooManyCategories(count) => t!(
                "assistant.chart_too_many_categories",
                count = count,
                max = MAX_CATEGORIES
            ),
            Self::TooManySeries(count) => t!(
                "assistant.chart_too_many_series",
                count = count,
                max = MAX_SERIES
            ),
            Self::Lengths { series, got, want } => t!(
                "assistant.chart_lengths",
                series = series,
                got = got,
                want = want
            ),
            Self::OutOfRange => t!("assistant.chart_out_of_range"),
            Self::ScatterX => t!("chart.issue_scatter_needs_numeric_x", column = "x"),
            Self::NegativePie(series) => t!("chart.issue_negative_pie", column = series),
            Self::NothingToDraw => t!("chart.issue_nothing_to_draw"),
        };
        f.write_str(&text)
    }
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Bar,
    Line,
    Area,
    Scatter,
    Pie,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Label {
    Text(String),
    Number(serde_json::Number),
}

impl Label {
    fn text(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            Self::Number(number) => number.to_string(),
        }
    }

    fn number(&self) -> Option<f64> {
        match self {
            Self::Text(text) => text.trim().parse().ok(),
            Self::Number(number) => number.as_f64(),
        }
    }
}

#[derive(Deserialize)]
struct Written {
    kind: Kind,
    #[serde(default)]
    title: Option<String>,
    x: Vec<Label>,
    series: Vec<WrittenSeries>,
}

#[derive(Deserialize)]
struct WrittenSeries {
    name: String,
    values: Vec<Option<serde_json::Number>>,
}

/// One line of printable text, cut to `max`: a line break would stop the text system, and an
/// invisible or direction character would change what is read.
fn line(text: &str, max: usize) -> String {
    engine_agent::sanitize::clean(text, max)
}

/// `value` as the number that is drawn.
fn checked(value: f64, max: f64) -> Result<f64, Refusal> {
    let magnitude = value.abs();
    if value == 0.0 || (MIN_MAGNITUDE..=max).contains(&magnitude) {
        Ok(value)
    } else {
        Err(Refusal::OutOfRange)
    }
}

#[cfg(test)]
thread_local! {
    /// Blocks parsed on this thread (tests: a redraw parses nothing).
    pub(in crate::app) static PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The block's JSON as a chart, or why it is none.
pub(super) fn parse(json: &str) -> Result<Chart, Refusal> {
    #[cfg(test)]
    PARSES.with(|count| count.set(count.get() + 1));
    if json.len() > MAX_JSON_BYTES {
        return Err(Refusal::TooLarge);
    }
    let written: Written = serde_json::from_str(json)
        .map_err(|error| Refusal::Invalid(line(&error.to_string(), MAX_REASON_CHARS)))?;
    if written.x.is_empty() || written.series.is_empty() {
        return Err(Refusal::Empty);
    }
    if written.x.len() > MAX_CATEGORIES {
        return Err(Refusal::TooManyCategories(written.x.len()));
    }
    if written.series.len() > MAX_SERIES {
        return Err(Refusal::TooManySeries(written.series.len()));
    }
    for series in &written.series {
        if series.values.len() != written.x.len() {
            return Err(Refusal::Lengths {
                series: line(&series.name, MAX_NAME_CHARS),
                got: series.values.len(),
                want: written.x.len(),
            });
        }
    }
    let kind = match written.kind {
        Kind::Bar => ChartKind::Bar,
        Kind::Line => ChartKind::Line,
        Kind::Area => ChartKind::Area,
        Kind::Scatter => ChartKind::Scatter,
        Kind::Pie => ChartKind::Pie,
    };
    let max = if kind == ChartKind::Scatter {
        MAX_POINT_MAGNITUDE
    } else {
        MAX_MAGNITUDE
    };
    let mut values: Vec<Vec<Option<f64>>> = Vec::with_capacity(written.series.len());
    for series in &written.series {
        let numbers = series.values.iter().map(|value| {
            value
                .as_ref()
                .map(|number| checked(number.as_f64().ok_or(Refusal::OutOfRange)?, max))
                .transpose()
        });
        values.push(numbers.collect::<Result<_, _>>()?);
    }
    let names: Vec<SharedString> = written
        .series
        .iter()
        .map(|series| line(&series.name, MAX_NAME_CHARS).into())
        .collect();
    let labels: Vec<SharedString> = written
        .x
        .iter()
        .map(|label| line(&label.text(), MAX_LABEL_CHARS).into())
        .collect();
    let mut notes = Vec::new();
    let nulls = values.iter().flatten().filter(|value| value.is_none()).count();
    if nulls > 0 {
        notes.push(ChartNote::NullValue(nulls));
    }
    let data = match kind {
        ChartKind::Bar | ChartKind::Line | ChartKind::Area => {
            if values.iter().flatten().all(Option::is_none) {
                return Err(Refusal::NothingToDraw);
            }
            ChartData::Categories(Categories {
                labels,
                series: names
                    .iter()
                    .zip(values)
                    .map(|(name, values)| Series {
                        name: name.clone(),
                        values,
                    })
                    .collect(),
            })
        }
        ChartKind::Scatter => ChartData::Points(points(&written.x, &names, &values)?),
        ChartKind::Pie => {
            if values.len() > 1 {
                notes.push(ChartNote::Ignored("chart.note_pie_first_value"));
            }
            ChartData::Slices(slices(labels, &values[0], &names[0])?)
        }
    };
    let title = written
        .title
        .as_deref()
        .map(|title| line(title, MAX_TITLE_CHARS))
        .filter(|title| !title.trim().is_empty());
    let untitled = t!("assistant.chart_untitled", kind = kind.label()).into_owned();
    let label = match &title {
        Some(title) => t!("assistant.chart_label", kind = kind.label(), title = title).into_owned(),
        None => untitled.clone(),
    };
    let y_title = match names.as_slice() {
        [only] => only.to_string(),
        _ => String::new(),
    };
    Ok(Chart {
        model: Arc::new(ChartModel {
            kind,
            aggregation: Aggregation::None,
            title: title.unwrap_or(untitled),
            x_title: String::new(),
            y_title,
            notes,
            data,
        }),
        csv: csv(&written).into(),
        label: label.into(),
    })
}

/// A scatter's points: `x` is all numbers or all dates, as for a result's scatter.
fn points(
    x: &[Label],
    names: &[SharedString],
    values: &[Vec<Option<f64>>],
) -> Result<Points, Refusal> {
    let numbers: Option<Vec<f64>> = x.iter().map(Label::number).collect();
    let (x, x_temporal) = match numbers {
        Some(numbers) => {
            let numbers = numbers
                .into_iter()
                .map(|value| checked(value, MAX_POINT_MAGNITUDE))
                .collect::<Result<Vec<_>, _>>()?;
            (numbers, false)
        }
        None => {
            let times: Option<Vec<f64>> = x
                .iter()
                .map(|label| parse_time(&label.text()).map(|micros| micros as f64))
                .collect();
            (times.ok_or(Refusal::ScatterX)?, true)
        }
    };
    let series: Vec<PointSeries> = names
        .iter()
        .zip(values)
        .map(|(name, values)| PointSeries {
            name: name.clone(),
            points: x
                .iter()
                .zip(values)
                .filter_map(|(x, y)| Some([*x, (*y)?]))
                .collect(),
        })
        .collect();
    if series.iter().all(|series| series.points.is_empty()) {
        return Err(Refusal::NothingToDraw);
    }
    Ok(Points { x_temporal, series })
}

/// A pie's slices: the largest first, and past [`MAX_PIE_SLICES`] one "Other", as for a result.
fn slices(
    labels: Vec<SharedString>,
    values: &[Option<f64>],
    series: &SharedString,
) -> Result<Vec<Slice>, Refusal> {
    let mut slices = Vec::with_capacity(labels.len());
    for (label, value) in labels.into_iter().zip(values) {
        match value {
            Some(value) if *value < 0.0 => return Err(Refusal::NegativePie(series.to_string())),
            Some(value) => slices.push(Slice {
                label,
                value: *value,
                other: false,
            }),
            None => {}
        }
    }
    if slices.iter().all(|slice| slice.value <= 0.0) {
        return Err(Refusal::NothingToDraw);
    }
    slices.sort_by(|a, b| b.value.total_cmp(&a.value));
    if slices.len() > MAX_PIE_SLICES {
        let rest: f64 = slices[MAX_PIE_SLICES..].iter().map(|slice| slice.value).sum();
        let count = slices.len() - MAX_PIE_SLICES;
        slices.truncate(MAX_PIE_SLICES);
        if rest > 0.0 {
            slices.push(Slice {
                label: t!("chart.other", count = count).into_owned().into(),
                value: rest,
                other: true,
            });
        }
    }
    Ok(slices)
}

/// The data as CSV: `x` and one column per series, whole (the drawing's cuts are not applied).
fn csv(written: &Written) -> String {
    use engine_export::csv_cell;
    let mut out = String::from("x");
    for series in &written.series {
        out.push(',');
        out.push_str(&csv_cell(&series.name));
    }
    out.push('\n');
    for (row, label) in written.x.iter().enumerate() {
        out.push_str(&csv_cell(&label.text()));
        for series in &written.series {
            out.push(',');
            if let Some(value) = &series.values[row] {
                out.push_str(&value.to_string());
            }
        }
        out.push('\n');
    }
    out
}

/// Whether the code block that `source` is has its closing fence (in a quote or a list item the
/// line carries their markers too).
fn closed(source: &str) -> bool {
    let mut lines = source.lines();
    let Some(open) = lines.next().and_then(opens_fence) else {
        return false;
    };
    lines
        .next_back()
        .is_some_and(|last| closes_fence(last.trim_start_matches([' ', '\t', '>']), open))
}

/// What the parser found in one ```chart block.
enum Block {
    /// No closing fence (yet).
    Unfinished(SharedString),
    Chart(Chart),
    Refused(SharedString, Refusal),
}

/// Draws the ```chart blocks of an answer's Markdown view.
pub(super) struct ChartBlocks {
    pub root: gpui::WeakEntity<AppRoot>,
    /// The text is still being written: an unfinished block waits instead of being refused.
    pub streaming: bool,
}

const PLUGIN: &str = "assistant-chart";

impl MarkdownPlugin for ChartBlocks {
    fn is_block(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        PLUGIN
    }

    fn parse(&self, node: &Node, cx: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
        let Node::Code(code) = node else { return None };
        if !code.lang.as_deref().is_some_and(|lang| lang.eq_ignore_ascii_case("chart")) {
            return None;
        }
        let source = || SharedString::from(code.value.clone());
        let block = if !closed(cx.node_source(node).unwrap_or_default()) {
            Block::Unfinished(source())
        } else {
            match parse(&code.value) {
                Ok(chart) => Block::Chart(chart),
                Err(why) => Block::Refused(source(), why),
            }
        };
        let copied = match &block {
            Block::Chart(chart) => chart.csv.clone(),
            Block::Unfinished(source) | Block::Refused(source, _) => source.clone(),
        };
        Some(
            MarkdownNode::new(PLUGIN, block)
                .text(copied)
                .markdown(super::ask::fenced("chart", &code.value)),
        )
    }

    fn render(&self, node: &MarkdownNode, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Some(block) = node.data::<Block>() else {
            return div().into_any_element();
        };
        // The block's data lives as long as the parsed text: its address names it across frames.
        let key = std::ptr::from_ref(block) as usize;
        match block {
            Block::Unfinished(_) if self.streaming => placeholder().into_any_element(),
            Block::Unfinished(source) => {
                refused(key, source, t!("assistant.chart_unfinished").into(), window, cx)
            }
            Block::Refused(source, why) => {
                refused(key, source, why.to_string().into(), window, cx)
            }
            Block::Chart(chart) => card(key, chart, &self.root, window, cx),
        }
    }
}

fn frame() -> Div {
    div()
        .w_full()
        .min_w_0()
        .h(px(CARD_HEIGHT))
        .flex()
        .flex_col()
        .rounded(px(6.0))
        .border_1()
        .border_color(theme::border())
        .bg(theme::background())
        .overflow_hidden()
}

fn placeholder() -> Div {
    frame()
        .debug_selector(|| "assistant-chart-placeholder".into())
        .items_center()
        .justify_center()
        .text_size(px(12.0))
        .text_color(theme::text_faint())
        .child(t!("assistant.chart_drawing"))
}

/// A block that is not drawn: its source, as a code block shows it, and why.
fn refused(
    key: usize,
    source: &SharedString,
    why: SharedString,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let shown: SharedString = match source.char_indices().nth(SHOWN_SOURCE_CHARS) {
        Some((end, _)) => format!("{}\u{2026}", &source[..end]).into(),
        None => source.clone(),
    };
    let copy = source.clone();
    div()
        .debug_selector(|| "assistant-chart-invalid".into())
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .child(
            div()
                .flex()
                .justify_end()
                .child(
                    Button::new(("assistant-chart-source-copy", key))
                        .debug_selector(|| "assistant-chart-source-copy".into())
                        .icon(Icon::default().path("icons/copy.svg").size(px(12.0)))
                        .label(t!("assistant.code_copy"))
                        .xsmall()
                        .ghost()
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy.to_string()));
                        }),
                ),
        )
        .child(scroll_box(
            ("assistant-chart-source", key),
            div()
                .id(("assistant-chart-source", key))
                .max_h(px(220.0))
                .p(px(8.0))
                .rounded(cx.theme().radius)
                .bg(cx.theme().muted)
                .font_family(cx.theme().mono_font_family.clone())
                .text_size(px(11.0))
                .text_color(theme::text())
                .child(shown),
            window,
            cx,
        ))
        .child(
            div()
                .debug_selector(|| "assistant-chart-why".into())
                .text_size(px(11.0))
                .text_color(theme::warning())
                .child(why),
        )
        .into_any_element()
}

/// What a kind's card is found by.
fn selector(kind: ChartKind) -> &'static str {
    match kind {
        ChartKind::Bar => "assistant-chart-bar",
        ChartKind::Line => "assistant-chart-line",
        ChartKind::Area => "assistant-chart-area",
        ChartKind::Scatter => "assistant-chart-scatter",
        ChartKind::Pie => "assistant-chart-pie",
    }
}

fn card(
    key: usize,
    chart: &Chart,
    root: &gpui::WeakEntity<AppRoot>,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    // The scene (axis labels, the lines' layout) is made once and kept while the card is drawn.
    let model = chart.model.clone();
    let scene = window.use_keyed_state(("assistant-chart", key), cx, {
        let model = model.clone();
        move |_, _| Rc::new(ChartScene::new(model))
    });
    // The address of a dropped block can be given to the next one.
    if !Arc::ptr_eq(&scene.read(cx).model, &model) {
        scene.update(cx, |scene, _| *scene = Rc::new(ChartScene::new(model.clone())));
    }
    let scene = scene.read(cx).clone();
    let kind = model.kind;
    let plot = plot_element(&scene, ElementId::from(("assistant-chart-plot", key)), cx);
    let legend = chart_legend(&scene, cx);
    let notes = chart
        .model
        .notes
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(" \u{b7} ");
    let csv = chart.csv.clone();
    let export = |format: ChartExportFormat, id: &'static str, tooltip: &'static str| {
        let (model, root) = (model.clone(), root.clone());
        Button::new((id, key))
            .debug_selector(move || id.into())
            .label(format.label())
            .tooltip(tstatic!(tooltip))
            .xsmall()
            .ghost()
            .on_click(move |_, window, cx| save(model.clone(), format, root.clone(), window, cx))
    };
    frame()
        .debug_selector(move || selector(kind).into())
        .child(
            div()
                .flex_shrink_0()
                .px(px(10.0))
                .pt(px(6.0))
                .truncate()
                .text_size(px(12.0))
                .text_color(theme::text())
                .child(SharedString::from(chart.model.title.clone())),
        )
        .child(
            div()
                .id(("assistant-chart-image", key))
                .debug_selector(|| "assistant-chart-plot".into())
                .role(gpui::Role::Image)
                .aria_label(chart.label.clone())
                .flex_1()
                .min_h_0()
                .relative()
                .mx(px(6.0))
                .child(div().absolute().top_0().left_0().right_0().bottom_0().child(plot)),
        )
        .children(legend.map(|legend| {
            div().flex_shrink_0().px(px(10.0)).child(scroll_box(
                ("assistant-chart-legend", key),
                div()
                    .id(("assistant-chart-legend", key))
                    .max_h(px(LEGEND_MAX_HEIGHT))
                    .child(legend),
                window,
                cx,
            ))
        }))
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(2.0))
                .px(px(6.0))
                .py(px(3.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .pl(px(4.0))
                        .text_size(px(11.0))
                        .text_color(theme::text_muted())
                        .child(SharedString::from(notes)),
                )
                .child(
                    Button::new(("assistant-chart-copy", key))
                        .debug_selector(|| "assistant-chart-copy".into())
                        .icon(Icon::default().path("icons/copy.svg").size(px(12.0)))
                        .label(t!("assistant.chart_copy"))
                        .xsmall()
                        .ghost()
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(csv.to_string()));
                        }),
                )
                .child(export(ChartExportFormat::Png, "assistant-chart-png", "chart.save_png"))
                .child(export(ChartExportFormat::Svg, "assistant-chart-svg", "chart.save_svg")),
        )
        .into_any_element()
}

/// Save PNG / SVG: asks for a file, renders and writes off the UI thread, and says how it went.
fn save(
    model: Arc<ChartModel>,
    format: ChartExportFormat,
    root: gpui::WeakEntity<AppRoot>,
    window: &mut Window,
    cx: &mut App,
) {
    let style = svg_style();
    let name = format!("{}.{}", file_stem(&model.title), format.extension());
    let prompt = crate::platform::prompt_for_new_path(cx, &crate::platform::save_dialog_dir(), &name);
    window
        .spawn(cx, async move |cx| {
            let path = match prompt.await {
                Ok(Ok(Some(path))) => path,
                Ok(Ok(None)) => return,
                _ => {
                    let _ = cx.update(|window, cx| {
                        window.push_notification(t!("chart.save_dialog_failed").into_owned(), cx);
                    });
                    return;
                }
            };
            let shown = path.display().to_string();
            let result = cx
                .background_executor()
                .spawn(async move { write_chart(&model, &style, format, &path) })
                .await;
            let _ = cx.update(|window, cx| {
                let message = match result {
                    Ok(()) => t!("chart.saved", format = format.label(), path = shown).into_owned(),
                    Err(error) => {
                        let message =
                            t!("chart.save_failed", path = shown, error = error).into_owned();
                        let _ = root.update(cx, |root, _| {
                            root.report_error(Area::Export, None, &message);
                        });
                        message
                    }
                };
                window.push_notification(message, cx);
            });
        })
        .detach();
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_component::text::{MarkdownExtensions, SelectionFormat, TextView, TextViewState};
    use serde_json::{json, Value};

    fn block(kind: &str, x: Value, series: Value) -> String {
        json!({"kind": kind, "x": x, "series": series}).to_string()
    }

    fn one(kind: &str, values: Value) -> Result<Chart, Refusal> {
        let x: Vec<usize> = (0..values.as_array().unwrap().len()).collect();
        parse(&block(kind, json!(x), json!([{"name": "n", "values": values}])))
    }

    /// The format the model is told is the format that is read.
    #[test]
    fn the_prompts_example_is_a_chart() {
        let example = engine_ai::prompt::CORE_PROMPT
            .split("```chart\n")
            .nth(1)
            .and_then(|rest| rest.split("\n```").next())
            .expect("an example block");
        assert_eq!(parse(example).unwrap().model.kind, ChartKind::Bar);
    }

    #[test]
    fn each_kind_is_the_result_charts_model() {
        for (kind, expected) in [
            ("bar", ChartKind::Bar),
            ("line", ChartKind::Line),
            ("area", ChartKind::Area),
            ("scatter", ChartKind::Scatter),
            ("pie", ChartKind::Pie),
        ] {
            let chart = one(kind, json!([3, null, 1.5])).unwrap();
            assert_eq!(chart.model.kind, expected, "{kind}");
            assert_eq!(chart.model.notes, [ChartNote::NullValue(1)], "{kind}");
        }
    }

    #[test]
    fn the_limits_are_the_last_accepted_and_the_first_refused() {
        let series = |count: usize, len: usize| {
            Value::Array(
                (0..count)
                    .map(|n| json!({"name": format!("s{n}"), "values": vec![1; len]}))
                    .collect(),
            )
        };
        let x = |len: usize| json!(vec!["a"; len]);
        assert!(parse(&block("bar", x(MAX_CATEGORIES), series(MAX_SERIES, MAX_CATEGORIES))).is_ok());
        assert_eq!(
            parse(&block("bar", x(201), series(1, 201))).unwrap_err(),
            Refusal::TooManyCategories(201)
        );
        assert_eq!(
            parse(&block("line", x(2), series(9, 2))).unwrap_err(),
            Refusal::TooManySeries(9)
        );
        assert_eq!(
            parse(&block("bar", x(3), series(1, 2))).unwrap_err(),
            Refusal::Lengths {
                series: "s0".into(),
                got: 2,
                want: 3
            }
        );
        let mut at_limit = block("bar", x(1), series(1, 1));
        at_limit.push_str(&" ".repeat(MAX_JSON_BYTES - at_limit.len()));
        assert!(parse(&at_limit).is_ok());
        at_limit.push(' ');
        assert_eq!(parse(&at_limit).unwrap_err(), Refusal::TooLarge);
    }

    #[test]
    fn hostile_json_is_refused_and_never_panics() {
        let deep = "[".repeat(30_000) + &"]".repeat(30_000);
        for text in [
            "",
            "null",
            "[]",
            "{",
            "not json",
            r#"{"kind":"donut","x":["a"],"series":[{"name":"n","values":[1]}]}"#,
            r#"{"kind":"bar","x":["a"],"series":[{"name":"n","values":[NaN]}]}"#,
            r#"{"kind":"bar","x":["a"],"series":[{"name":"n","values":[Infinity]}]}"#,
            r#"{"kind":"bar","x":["a"],"series":[{"name":"n","values":["NaN"]}]}"#,
            r#"{"kind":"bar","x":["a"],"series":[{"name":"n","values":[1e999]}]}"#,
            r#"{"kind":"bar","x":[null],"series":[{"name":"n","values":[1]}]}"#,
            r#"{"kind":"bar","x":"a","series":[]}"#,
            r#"{"kind":"bar","x":["a"],"x":["b"],"series":[{"name":"n","values":[1]}]}"#,
            deep.as_str(),
            &format!(r#"{{"kind":"bar","x":{deep},"series":[]}}"#),
        ] {
            let why = parse(text).expect_err(text);
            assert!(matches!(why, Refusal::Invalid(_)), "{text:.80}: {why:?}");
            let line = why.to_string();
            assert!(line.chars().count() < 240 && !line.contains('\n'), "{line}");
        }
        assert_eq!(
            parse(&block("bar", json!([]), json!([]))).unwrap_err(),
            Refusal::Empty
        );
    }

    #[test]
    fn numbers_the_axes_cannot_hold_are_refused_in_every_kind() {
        for kind in ["bar", "line", "area", "scatter", "pie"] {
            for value in [1e300, -1e300, 1e-300, 5e-324] {
                assert_eq!(
                    one(kind, json!([1, value])).unwrap_err(),
                    Refusal::OutOfRange,
                    "{kind} {value}"
                );
            }
        }
        // A scatter's axis is narrower, in X as in Y.
        assert!(one("bar", json!([1e18])).is_ok());
        assert_eq!(one("scatter", json!([1e18])).unwrap_err(), Refusal::OutOfRange);
        let far = block("scatter", json!([1e18]), json!([{"name": "n", "values": [1]}]));
        assert_eq!(parse(&far).unwrap_err(), Refusal::OutOfRange);
        // "inf" parses as a number: it is no place on an axis either.
        let infinite = block("scatter", json!(["inf"]), json!([{"name": "n", "values": [1]}]));
        assert_eq!(parse(&infinite).unwrap_err(), Refusal::OutOfRange);
    }

    #[test]
    fn nothing_to_draw_negative_pie_and_scatter_text_are_said() {
        for kind in ["bar", "line", "area", "scatter", "pie"] {
            assert_eq!(
                one(kind, json!([null, null])).unwrap_err(),
                Refusal::NothingToDraw,
                "{kind}"
            );
        }
        assert_eq!(one("pie", json!([0, 0])).unwrap_err(), Refusal::NothingToDraw);
        assert_eq!(
            one("pie", json!([1, -1])).unwrap_err(),
            Refusal::NegativePie("n".into())
        );
        let text_x = block("scatter", json!(["a"]), json!([{"name": "n", "values": [1]}]));
        assert_eq!(parse(&text_x).unwrap_err(), Refusal::ScatterX);
        let dates = block(
            "scatter",
            json!(["2024-01-01", "2024-02-01"]),
            json!([{"name": "n", "values": [1, 2]}]),
        );
        let ChartData::Points(points) = &parse(&dates).unwrap().model.data else {
            panic!("points");
        };
        assert!(points.x_temporal);
    }

    #[test]
    fn a_pie_folds_the_small_slices_into_other() {
        let chart = one("pie", json!((1..=20).collect::<Vec<_>>())).unwrap();
        let ChartData::Slices(slices) = &chart.model.data else {
            panic!("slices");
        };
        assert_eq!(slices.len(), MAX_PIE_SLICES + 1);
        assert_eq!(slices[0].value, 20.0);
        assert!(slices.last().unwrap().other);
        assert_eq!(slices.iter().map(|slice| slice.value).sum::<f64>(), 210.0);
        // The data copied is all of it, as written.
        assert_eq!(chart.csv.lines().count(), 21);
    }

    #[test]
    fn drawn_text_is_one_line_and_cut_and_the_copied_data_is_whole_and_quoted() {
        let long = "y".repeat(500);
        let written = json!({
            "kind": "bar",
            "title": "two\nlines \u{202E}here",
            "x": ["a,b", "say \"hi\"", "line\nbreak", long],
            "series": [{"name": "n,1", "values": [12345678901234567_i64, null, 0.5, -2]}]
        });
        let chart = parse(&written.to_string()).unwrap();
        assert_eq!(chart.model.title, "two\\nlines here");
        let ChartData::Categories(data) = &chart.model.data else {
            panic!("categories");
        };
        assert_eq!(data.labels[2].as_ref(), "line\\nbreak");
        assert_eq!(data.labels[3].chars().count(), MAX_LABEL_CHARS + 1);
        assert_eq!(
            chart.csv.as_ref(),
            format!(
                "x,\"n,1\"\n\"a,b\",12345678901234567\n\"say \"\"hi\"\"\",\n\"line\nbreak\",0.5\n{long},-2\n"
            )
        );
    }

    /// What one parse costs, on the UI thread at worst (`--release --no-capture` for the figures).
    #[test]
    fn parsing_a_block_is_cheap_at_the_limits() {
        let typical = block(
            "bar",
            json!(["Jan", "Feb", "Mar", "Apr", "May", "Jun"]),
            json!([{"name": "revenue", "values": [1, 2, 3, 4, 5, 6]}]),
        );
        let series: Vec<Value> = (0..MAX_SERIES)
            .map(|n| json!({"name": format!("series {n}"), "values": vec![123456.789; MAX_CATEGORIES]}))
            .collect();
        let largest = block(
            "line",
            json!((0..MAX_CATEGORIES).map(|n| format!("category {n}")).collect::<Vec<_>>()),
            json!(series),
        );
        // The most text that is read at all: one long label list, up to the byte limit.
        let mut full = block("bar", json!(["a"]), json!([{"name": "n", "values": [1]}]));
        full.push_str(&" ".repeat(MAX_JSON_BYTES - full.len()));
        for (name, text) in [("typical", typical), ("largest", largest), ("64 KB", full)] {
            const RUNS: u32 = 200;
            let started = std::time::Instant::now();
            for _ in 0..RUNS {
                assert!(parse(std::hint::black_box(&text)).is_ok());
            }
            let each = started.elapsed() / RUNS;
            eprintln!("CHART-PARSE {name}: {} bytes, {each:?}", text.len());
            assert!(each < std::time::Duration::from_millis(50), "{name}: {each:?}");
        }
    }

    struct Selectable(gpui::Entity<TextViewState>, MarkdownExtensions);

    impl gpui::Render for Selectable {
        fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
            div().size_full().child(
                TextView::new(&self.0)
                    .selectable(true)
                    .selection_format(SelectionFormat::Source)
                    .markdown_extensions(self.1.clone()),
            )
        }
    }

    /// A selection across a block copies it as Markdown that reads back as that block, backtick
    /// lines in its body and all.
    #[gpui::test]
    fn the_copied_markdown_of_a_block_fences_its_own_backticks(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            gpui_component::init(cx);
            crate::theme::init(cx);
        });
        let mut view = None;
        let (_, visual) = cx.add_window_view(|window, cx| {
            // The view makes the copy from the block itself only where a selection starts or ends
            // on it: from the paragraph above into the block.
            let text = "top\n\nbefore\n\n~~~chart\n```\n~~~\n\nafter\n\nbottom\n";
            let state = cx.new(|cx| TextViewState::markdown(text, cx));
            let plugin = ChartBlocks {
                root: gpui::WeakEntity::new_invalid(),
                streaming: false,
            };
            let host = cx.new(|_| Selectable(state, MarkdownExtensions::default().plugin(plugin)));
            view = Some(host.clone());
            gpui_component::Root::new(host, window, cx)
        });
        let view = view.expect("the view");
        let frame = |visual: &mut gpui::VisualTestContext| {
            visual.update(|window, _| window.refresh());
            visual.run_until_parked();
        };
        frame(visual);
        let block = visual
            .debug_bounds("assistant-chart-invalid")
            .expect("the block is drawn");
        let from = gpui::point(block.left() + px(1.0), block.top() - px(20.0));
        let to = block.center();
        let button = gpui::MouseButton::Left;
        visual.simulate_mouse_down(from, button, Default::default());
        frame(visual);
        visual.simulate_mouse_move(to, button, Default::default());
        frame(visual);
        visual.simulate_mouse_up(to, button, Default::default());
        frame(visual);
        let copied = view.read_with(visual, |view, cx| view.0.read(cx).selected_text());
        assert!(!copied.contains("top") && !copied.contains("after"), "{copied:?}");
        assert!(copied.contains("````chart\n```\n````"), "{copied:?}");
    }

    #[test]
    fn a_block_is_closed_only_by_its_own_fence() {
        assert!(closed("```chart\n{}\n```"));
        assert!(closed("~~~~chart\n{}\n~~~~~"));
        assert!(closed("```chart\n> {}\n> ```"), "in a quote");
        assert!(closed("```chart\n      {}\n      ```"), "in a list item");
        assert!(!closed("```chart"));
        assert!(!closed("```chart\n{}"));
        assert!(!closed("```chart\n{}\n``"));
        assert!(!closed("````chart\n{}\n```"));
    }
}
