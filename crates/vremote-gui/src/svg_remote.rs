//! `usvg` + `resvg` loader that rasterizes `layout.svg` into a `HiDPI` `gpui::RenderImage`
//! and extracts normalized bounding boxes for every `btn-<id>` and `mic-hole`.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use gpui::RenderImage;
use image::{Frame, RgbaImage};
use resvg::tiny_skia::{Pixmap, Transform};
use resvg::usvg::{Node, Options, Resolvers, Tree};
use smallvec::smallvec;

/// Normalized bounding box (`0.0..=1.0`) inside the SVG viewBox.
#[derive(Debug, Clone, Copy)]
pub struct NormalizedRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// Parsed & rasterized remote hardware layout ready for GPUI rendering.
#[derive(Clone)]
pub struct RenderedRemoteLayout {
    pub image: Arc<RenderImage>,
    pub aspect_ratio: f32,
    pub buttons: BTreeMap<String, NormalizedRect>,
}

impl std::fmt::Debug for RenderedRemoteLayout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenderedRemoteLayout")
            .field("aspect_ratio", &self.aspect_ratio)
            .field("button_count", &self.buttons.len())
            .finish_non_exhaustive()
    }
}

/// Load and rasterize a `layout.svg` file at 2x scale.
pub fn load_remote_layout(svg_path: &Path) -> Option<RenderedRemoteLayout> {
    let svg_text = std::fs::read_to_string(svg_path).ok()?;
    parse_and_render_svg(&svg_text)
}

/// Parse an SVG string with `usvg`, extract `btn-*` & `mic-hole` geometry, and rasterize.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub fn parse_and_render_svg(svg_text: &str) -> Option<RenderedRemoteLayout> {
    let tree = Tree::from_str(svg_text, &Options::default(), &Resolvers::default()).ok()?;
    let size = tree.size();
    let svg_w = size.width();
    let svg_h = size.height();
    if svg_w <= 0.0 || svg_h <= 0.0 {
        return None;
    }

    let mut buttons = BTreeMap::new();
    collect_semantic_nodes(tree.root(), svg_w, svg_h, &mut buttons);

    let scale = 2.0_f32;
    let px_w = (svg_w * scale).ceil().max(1.0) as u32;
    let px_h = (svg_h * scale).ceil().max(1.0) as u32;
    let mut pixmap = Pixmap::new(px_w, px_h)?;
    resvg::render(
        &tree,
        Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );

    // Unpremultiply tiny-skia RGBA and swizzle R/B to BGRA for GPUI `RenderImage`.
    let mut bgra = pixmap.take();
    for px in bgra.as_chunks_mut::<4>().0 {
        let a = px[3];
        if a > 0 && a < 255 {
            let af = f32::from(a) / 255.0;
            px[0] = (f32::from(px[0]) / af).min(255.0) as u8;
            px[1] = (f32::from(px[1]) / af).min(255.0) as u8;
            px[2] = (f32::from(px[2]) / af).min(255.0) as u8;
        }
        px.swap(0, 2);
    }

    let img = RgbaImage::from_raw(px_w, px_h, bgra)?;
    let render_image = Arc::new(RenderImage::new(smallvec![Frame::new(img)]));

    Some(RenderedRemoteLayout {
        image: render_image,
        aspect_ratio: svg_w / svg_h,
        buttons,
    })
}

fn collect_semantic_nodes(
    group: &resvg::usvg::Group,
    svg_w: f32,
    svg_h: f32,
    buttons: &mut BTreeMap<String, NormalizedRect>,
) {
    for node in group.children() {
        let id = node.id();
        if let Some(bbox) = node.abs_bounding_box()
            && let Some(btn_id) = id.strip_prefix("btn-")
        {
            buttons.insert(
                btn_id.to_owned(),
                NormalizedRect {
                    x: bbox.x() / svg_w,
                    y: bbox.y() / svg_h,
                    w: bbox.width() / svg_w,
                    h: bbox.height() / svg_h,
                },
            );
        }

        if let Node::Group(child_group) = node {
            collect_semantic_nodes(child_group, svg_w, svg_h, buttons);
        }
    }
}
