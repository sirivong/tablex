//! Brand logos (the database kinds' art) drawn crisp at icon size.
//!
//! `img("icons/x.svg")` rasterizes an SVG at the size the file declares (200px for some logos,
//! under 11px for another) and the GPU scales that bitmap to the element, which smears a 14px
//! icon. Here each logo is rasterized once at the exact device size it is drawn at.

use std::{cell::RefCell, collections::HashMap, sync::Arc};

use gpui::{img, px, DevicePixels, Img, ImageSource, RenderImage, SvgSize, Styled};

/// (asset, width in device pixels) → its bitmap; `None` when the asset is missing or bad.
type Logos = HashMap<(&'static str, i32), Option<Arc<RenderImage>>>;

thread_local! {
    static LOGOS: RefCell<Logos> = RefCell::new(HashMap::new());
}

/// The logo `asset` as a `size`×`size` image, rasterized for the window's scale.
pub fn brand_logo(asset: &'static str, size: f32) -> Img {
    let source = ImageSource::Custom(Arc::new(move |window, cx| {
        let width = device_width(size, window.scale_factor());
        let image = LOGOS.with_borrow_mut(|logos| {
            logos
                .entry((asset, width))
                .or_insert_with(|| rasterize(asset, width, &cx.svg_renderer()))
                .clone()
        });
        image.map(Ok)
    }));
    img(source).w(px(size)).h(px(size))
}

fn device_width(size: f32, scale_factor: f32) -> i32 {
    (size * scale_factor).round().max(1.0) as i32
}

fn rasterize(asset: &str, width: i32, renderer: &gpui::SvgRenderer) -> Option<Arc<RenderImage>> {
    let bytes = crate::assets::asset(asset)?;
    let svg = renderer.parse_svg(bytes).ok()?;
    let width = DevicePixels(width);
    renderer
        .render_parsed(&svg, SvgSize::Size(gpui::size(width, width)))
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_logo_is_rasterized_at_the_size_it_is_drawn() {
        let renderer = gpui::SvgRenderer::new(Arc::new(crate::assets::Assets));
        // Logos that declare 200px, 64px, 24px and an 10.8px view box alike.
        for asset in ["icons/postgres.svg", "icons/redis.svg", "icons/duckdb.svg", "icons/mysql-mark.svg", "icons/keydb.svg", "icons/dragonfly.svg", "icons/polardb.svg", "icons/dynamodb.svg"] {
            for (size, scale) in [(14.0, 2.0), (14.0, 1.0), (28.0, 2.0)] {
                let width = device_width(size, scale);
                let image = rasterize(asset, width, &renderer).unwrap_or_else(|| panic!("{asset} renders"));
                let drawn = image.size(0);
                assert_eq!(drawn.width.0, width, "{asset} at {size}px ×{scale}");
                assert_eq!(drawn.height.0, width, "{asset} is square");
            }
        }
        assert!(rasterize("icons/none.svg", 28, &renderer).is_none());
    }
}
