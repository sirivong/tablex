//! A dashboard as one SVG document (the PNG export rasterises the same SVG): the title, the filters, and each tile where the grid
//! puts it. Pure: strings in, string out, so it runs on the background executor.
//!
//! A chart tile is the chart of Charts from a result drawn at the tile's size (`chart_svg::render_sized`: the same model, the same
//! drawing as the result chart's export); a number is its text; a table is its first rows; a tile that failed says why.

use super::layout::{Rect, COLUMNS};
use crate::chart_data::ChartModel;
use crate::chart_svg::{escape, hex, n, render_sized, short, Rgb, SvgStyle};
use std::fmt::Write as _;
use std::sync::Arc;

/// Pixels of the exported grid: its width, a row's height, the gap between tiles, the margin around.
pub const GRID_WIDTH: f32 = 1440.0;
pub const ROW_HEIGHT: f32 = 72.0;
pub const GAP: f32 = 12.0;
pub const MARGIN: f32 = 24.0;
const HEADER: f32 = 64.0;
const TILE_TITLE: f32 = 30.0;
const TABLE_ROW: f32 = 20.0;
const FONT: &str = "Helvetica, Arial, sans-serif";
/// Most rows of a table tile that are drawn (the tile's height shows fewer).
pub const TABLE_ROWS_MAX: usize = 200;

/// What a tile shows.
#[derive(Debug, Clone)]
pub enum Body {
    Chart(Arc<ChartModel>),
    Number { value: String },
    Table { columns: Vec<String>, rows: Vec<Vec<String>> },
    /// No data: still loading, or the reason it failed.
    Message { text: String, error: bool },
}

#[derive(Debug, Clone)]
pub struct Tile {
    pub rect: Rect,
    pub title: String,
    pub body: Body,
}

/// A tile's size in pixels.
pub fn tile_size(rect: Rect) -> (f32, f32) {
    let pitch = (GRID_WIDTH - GAP * (COLUMNS as f32 - 1.0)) / COLUMNS as f32;
    (rect.w as f32 * pitch + (rect.w as f32 - 1.0) * GAP, rect.h as f32 * ROW_HEIGHT + (rect.h as f32 - 1.0) * GAP)
}

/// A tile's top left corner in pixels, inside the margin and under the header.
pub fn tile_origin(rect: Rect) -> (f32, f32) {
    let pitch = (GRID_WIDTH - GAP * (COLUMNS as f32 - 1.0)) / COLUMNS as f32;
    (MARGIN + rect.x as f32 * (pitch + GAP), MARGIN + HEADER + rect.y as f32 * (ROW_HEIGHT + GAP))
}

#[allow(clippy::too_many_arguments)] // the attributes of one SVG text
fn text(svg: &mut String, x: f32, y: f32, size: f32, color: Rgb, anchor: &str, weight: &str, content: &str) {
    let _ = write!(
        svg,
        "<text x=\"{}\" y=\"{}\" font-family=\"{FONT}\" font-size=\"{}\" font-weight=\"{weight}\" fill=\"{}\" text-anchor=\"{anchor}\">{}</text>",
        n(x),
        n(y),
        n(size),
        hex(color),
        escape(content)
    );
}

/// The dashboard as an SVG document. `subtitle` is the filters and when it was read.
pub fn compose(title: &str, subtitle: &str, tiles: &[Tile], style: &SvgStyle) -> String {
    let (width, height) = document_size(tiles);
    let mut svg = String::with_capacity(32 * 1024);
    let _ = write!(
        svg,
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{w}\" height=\"{h}\" viewBox=\"0 0 {w} {h}\"><rect width=\"{w}\" height=\"{h}\" fill=\"{}\"/>",
        hex(style.background),
        w = n(width),
        h = n(height)
    );
    text(&mut svg, MARGIN, MARGIN + 24.0, 22.0, style.text, "start", "600", &short(title, 90));
    if !subtitle.is_empty() {
        text(&mut svg, MARGIN, MARGIN + 46.0, 12.0, style.muted, "start", "400", &short(subtitle, 200));
    }
    for tile in tiles {
        draw(&mut svg, tile, style);
    }
    svg.push_str("</svg>");
    svg
}

fn document_size(tiles: &[Tile]) -> (f32, f32) {
    let bottom = tiles
        .iter()
        .map(|tile| {
            let (_, y) = tile_origin(tile.rect);
            y + tile_size(tile.rect).1
        })
        .fold(MARGIN + HEADER, f32::max);
    (GRID_WIDTH + 2.0 * MARGIN, bottom + MARGIN)
}

fn draw(svg: &mut String, tile: &Tile, style: &SvgStyle) {
    let (x, y) = tile_origin(tile.rect);
    let (w, h) = tile_size(tile.rect);
    let _ = write!(svg, "<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" rx=\"6\" fill=\"{}\" stroke=\"{}\"/>", n(x), n(y), n(w), n(h), hex(style.background), hex(style.grid));
    text(svg, x + 12.0, y + 20.0, 13.0, style.text, "start", "600", &short(&tile.title, ((w - 24.0) / 7.0).max(8.0) as usize));
    let (body_y, body_h) = (y + TILE_TITLE, h - TILE_TITLE);
    match &tile.body {
        Body::Chart(model) => {
            let chart = render_sized(model, style, w, body_h);
            // The chart is its own SVG document: placed as a nested `<svg>` at the tile's body.
            if let Some(open_end) = chart.find('>') {
                let _ = write!(svg, "<svg x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" viewBox=\"0 0 {} {}\">", n(x), n(body_y), n(w), n(body_h), n(w.max(240.0)), n(body_h.max(160.0)));
                svg.push_str(&chart[open_end + 1..]);
            }
        }
        Body::Number { value } => {
            let size = (body_h * 0.45).clamp(18.0, 64.0);
            text(svg, x + w / 2.0, body_y + body_h / 2.0 + size / 3.0, size, style.text, "middle", "600", &short(value, ((w - 24.0) / (size * 0.6)).max(4.0) as usize));
        }
        Body::Table { columns, rows } => {
            let count = columns.len().max(1) as f32;
            let column_w = (w - 24.0) / count;
            let chars = (column_w / 6.4).max(3.0) as usize;
            for (index, column) in columns.iter().enumerate() {
                text(svg, x + 12.0 + index as f32 * column_w, body_y + 12.0, 11.0, style.muted, "start", "600", &short(column, chars));
            }
            let fits = (((body_h - 26.0) / TABLE_ROW).floor().max(0.0) as usize).min(TABLE_ROWS_MAX);
            for (row_index, row) in rows.iter().take(fits).enumerate() {
                let row_y = body_y + 12.0 + (row_index as f32 + 1.0) * TABLE_ROW;
                for (index, cell) in row.iter().enumerate() {
                    text(svg, x + 12.0 + index as f32 * column_w, row_y, 11.0, style.text, "start", "400", &short(cell, chars));
                }
            }
        }
        Body::Message { text: message, error } => {
            let color = if *error { [200, 60, 60] } else { style.muted };
            text(svg, x + 12.0, body_y + 20.0, 12.0, color, "start", "400", &short(message, ((w - 24.0) / 6.2).max(8.0) as usize));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chart_data::{Aggregation, Categories, ChartData, ChartKind, Series};

    fn style() -> SvgStyle {
        SvgStyle { background: [255, 255, 255], text: [20, 20, 20], muted: [120, 120, 120], grid: [220, 220, 220], palette: [[1, 2, 3], [4, 5, 6], [7, 8, 9], [10, 11, 12], [13, 14, 15]] }
    }

    fn model() -> Arc<ChartModel> {
        Arc::new(ChartModel {
            kind: ChartKind::Bar,
            aggregation: Aggregation::None,
            title: "Orders".into(),
            x_title: "day".into(),
            y_title: "orders".into(),
            notes: Vec::new(),
            data: ChartData::Categories(Categories { labels: vec!["a".into(), "b".into()], series: vec![Series { name: "orders".into(), values: vec![Some(3.0), Some(5.0)] }] }),
        })
    }

    #[test]
    fn tiles_are_placed_by_the_grid_and_the_document_is_as_tall_as_the_lowest_one() {
        let (width, height) = tile_size(Rect::new(0, 0, 12, 4));
        assert!((width - GRID_WIDTH).abs() < 0.01 && (height - (4.0 * ROW_HEIGHT + 3.0 * GAP)).abs() < 0.01);
        let (x, y) = tile_origin(Rect::new(6, 4, 6, 4));
        assert!(x > MARGIN + GRID_WIDTH / 2.0 - 1.0 && (y - (MARGIN + HEADER + 4.0 * (ROW_HEIGHT + GAP))).abs() < 0.01);
        let tiles = [Tile { rect: Rect::new(0, 0, 6, 4), title: "A".into(), body: Body::Number { value: "42".into() } }, Tile { rect: Rect::new(0, 4, 6, 4), title: "B".into(), body: Body::Number { value: "7".into() } }];
        let svg = compose("Sales", "region = EU", &tiles, &style());
        let (_, bottom) = tile_origin(Rect::new(0, 4, 6, 4));
        assert!(svg.contains(&format!("height=\"{}\"", n(bottom + tile_size(Rect::new(0, 4, 6, 4)).1 + MARGIN))));
    }

    #[test]
    fn every_kind_of_tile_makes_a_document_that_parses_and_text_is_escaped() {
        let tiles = [
            Tile { rect: Rect::new(0, 0, 6, 4), title: "Chart <&>".into(), body: Body::Chart(model()) },
            Tile { rect: Rect::new(6, 0, 3, 2), title: "Count".into(), body: Body::Number { value: "1,234".into() } },
            Tile { rect: Rect::new(9, 0, 3, 4), title: "Rows".into(), body: Body::Table { columns: vec!["id".into(), "name".into()], rows: vec![vec!["1".into(), "<script>".into()]; 3] } },
            Tile { rect: Rect::new(6, 2, 3, 2), title: "Failed".into(), body: Body::Message { text: "boom & more".into(), error: true } },
        ];
        let svg = compose("Sales & <more>", "filters", &tiles, &style());
        assert!(svg.starts_with("<svg") && svg.ends_with("</svg>"));
        assert!(svg.contains("Chart &lt;&amp;&gt;") && svg.contains("&lt;script&gt;") && svg.contains("boom &amp; more"));
        assert!(!svg.contains("<script>"));
        // Valid XML all the way (the nested chart document is one element inside the tile).
        let doc = roxmltree::Document::parse(&svg).expect("the export is well-formed XML");
        assert_eq!(doc.descendants().filter(|node| node.has_tag_name("svg")).count(), 2, "the dashboard and one chart");
    }

    #[test]
    fn a_chart_is_drawn_at_the_size_of_its_tile() {
        let wide = render_sized(&model(), &style(), 600.0, 300.0);
        assert!(wide.contains("width=\"600\" height=\"300\" viewBox=\"0 0 600 300\""));
        let tiny = render_sized(&model(), &style(), 10.0, 10.0);
        assert!(tiny.contains("width=\"240\" height=\"160\""), "never drawn below the minimum");
        assert_eq!(crate::chart_svg::render(&model(), &style()), render_sized(&model(), &style(), 960.0, 540.0));
    }
}
