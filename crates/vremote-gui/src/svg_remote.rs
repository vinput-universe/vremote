//! `usvg` + `resvg` loader that rasterizes `layout.svg` into a `HiDPI` `tiny-skia` `Pixmap`
//! and pre-renders exact vector silhouettes + pixel-accurate hit masks for every `btn-<id>`.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use resvg::tiny_skia::{
    Color, FillRule, LineCap, LineJoin, Paint, Path as SkiaPath, Pixmap, Stroke, Transform,
};
use resvg::usvg::{Node, Options, Tree};

const RENDER_SCALE: f32 = 2.0;
const OVERLAY_PAD_SVG: f32 = 4.0;

/// Normalized bounding box (`0.0..=1.0`) inside the SVG viewBox.
#[derive(Debug, Clone, Copy)]
pub struct NormalizedRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// Vector geometry, lazily rendered highlight layers, and exact hit-test mask for one `btn-<id>`.
#[derive(Clone)]
pub struct RenderedButtonShape {
    /// Padded normalized rect where the highlight pixmap should be placed.
    pub rect: NormalizedRect,
    overlay_origin: (f32, f32),
    overlay_size: (f32, f32),
    paths: Vec<(SkiaPath, Transform)>,
    hover_image: OnceLock<Option<Arc<Pixmap>>>,
    selected_image: OnceLock<Option<Arc<Pixmap>>>,
    pressed_image: OnceLock<Option<Arc<Pixmap>>>,
    /// Tight 1x SVG-unit alpha mask for exact point-in-shape hit testing.
    mask_x: f32,
    mask_y: f32,
    mask_w: u32,
    mask_h: u32,
    mask: Vec<bool>,
}

impl std::fmt::Debug for RenderedButtonShape {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenderedButtonShape")
            .field("rect", &self.rect)
            .field("mask_w", &self.mask_w)
            .field("mask_h", &self.mask_h)
            .finish_non_exhaustive()
    }
}

impl RenderedButtonShape {
    /// Subtle vector silhouette highlight when hovered, built on first use.
    pub fn hover_image(&self) -> Option<Arc<Pixmap>> {
        self.hover_image
            .get_or_init(|| {
                render_highlight_overlay(
                    &self.paths,
                    self.overlay_origin.0,
                    self.overlay_origin.1,
                    self.overlay_size.0,
                    self.overlay_size.1,
                    Color::from_rgba8(0x38, 0xbd, 0xf8, 0x1e),
                    Color::from_rgba8(0x38, 0xbd, 0xf8, 0x80),
                )
            })
            .clone()
    }

    /// Exact vector silhouette highlight when selected (sky blue), built on first use.
    pub fn selected_image(&self) -> Option<Arc<Pixmap>> {
        self.selected_image
            .get_or_init(|| {
                render_highlight_overlay(
                    &self.paths,
                    self.overlay_origin.0,
                    self.overlay_origin.1,
                    self.overlay_size.0,
                    self.overlay_size.1,
                    Color::from_rgba8(0x38, 0xbd, 0xf8, 0x36),
                    Color::from_rgba8(0x38, 0xbd, 0xf8, 0xf2),
                )
            })
            .clone()
    }

    /// Exact vector silhouette highlight when physically pressed (emerald green), built on first use.
    pub fn pressed_image(&self) -> Option<Arc<Pixmap>> {
        self.pressed_image
            .get_or_init(|| {
                render_highlight_overlay(
                    &self.paths,
                    self.overlay_origin.0,
                    self.overlay_origin.1,
                    self.overlay_size.0,
                    self.overlay_size.1,
                    Color::from_rgba8(0x34, 0xd3, 0x99, 0x5c),
                    Color::from_rgba8(0x34, 0xd3, 0x99, 0xff),
                )
            })
            .clone()
    }

    /// Test whether an SVG-space coordinate `(sx, sy)` falls inside this button's exact shape.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub fn contains_svg_point(&self, sx: f32, sy: f32) -> bool {
        let lx = sx - self.mask_x;
        let ly = sy - self.mask_y;
        if lx < 0.0 || ly < 0.0 {
            return false;
        }
        let px_x = lx.floor() as u32;
        let px_y = ly.floor() as u32;
        if px_x >= self.mask_w || px_y >= self.mask_h {
            return false;
        }
        let idx = (px_y * self.mask_w + px_x) as usize;
        self.mask.get(idx).copied().unwrap_or(false)
    }
}

/// Parsed & rasterized remote hardware layout ready for CPU compositing.
#[derive(Clone)]
pub struct RenderedRemoteLayout {
    pub image: Arc<Pixmap>,
    pub svg_w: f32,
    pub svg_h: f32,
    pub aspect_ratio: f32,
    pub buttons: BTreeMap<String, RenderedButtonShape>,
}

impl std::fmt::Debug for RenderedRemoteLayout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenderedRemoteLayout")
            .field("aspect_ratio", &self.aspect_ratio)
            .field("button_count", &self.buttons.len())
            .finish_non_exhaustive()
    }
}

impl RenderedRemoteLayout {
    /// Hit-test a normalized canvas coordinate `(nx, ny)` in `0.0..=1.0` against exact vector masks.
    pub fn hit_test(&self, nx: f32, ny: f32) -> Option<&str> {
        if !(0.0..=1.0).contains(&nx) || !(0.0..=1.0).contains(&ny) {
            return None;
        }
        let sx = nx * self.svg_w;
        let sy = ny * self.svg_h;
        for (id, shape) in &self.buttons {
            if shape.contains_svg_point(sx, sy) {
                return Some(id.as_str());
            }
        }
        None
    }
}

/// Keep the SVG snapshot with its profile; rasterization happens off the UI thread.
#[derive(Debug)]
pub struct RemoteLayout {
    svg: String,
}

impl RemoteLayout {
    pub fn load(path: &Path) -> Option<Self> {
        Some(Self {
            svg: std::fs::read_to_string(path).ok()?,
        })
    }

    pub fn svg(&self) -> &str {
        &self.svg
    }
}

/// Parse an SVG string with `usvg`, extract `btn-*` vector silhouettes, and rasterize.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub fn parse_and_render_svg(svg_text: &str) -> Option<RenderedRemoteLayout> {
    let options = Options::default();
    let visual_tree = Tree::from_str(svg_text, &options).ok()?;
    let size = visual_tree.size();
    let svg_w = size.width();
    let svg_h = size.height();
    if svg_w <= 0.0 || svg_h <= 0.0 {
        return None;
    }

    // Preserve `fill="transparent"` hit-test sectors (like D-pad quadrants and volume rockers)
    // when extracting vector silhouettes, since `usvg` prunes invisible zero-alpha paths.
    let shape_svg = svg_text.replace(
        "fill=\"transparent\"",
        "fill=\"#000000\" fill-opacity=\"0.001\"",
    );
    let shape_tree = Tree::from_str(&shape_svg, &options).ok();

    let mut buttons = BTreeMap::new();
    collect_button_shapes(
        shape_tree.as_ref().unwrap_or(&visual_tree).root(),
        svg_w,
        svg_h,
        &mut buttons,
    );

    let px_w = (svg_w * RENDER_SCALE).ceil().max(1.0) as u32;
    let px_h = (svg_h * RENDER_SCALE).ceil().max(1.0) as u32;
    let mut pixmap = Pixmap::new(px_w, px_h)?;
    resvg::render(
        &visual_tree,
        Transform::from_scale(RENDER_SCALE, RENDER_SCALE),
        &mut pixmap.as_mut(),
    );

    Some(RenderedRemoteLayout {
        image: Arc::new(pixmap),
        svg_w,
        svg_h,
        aspect_ratio: svg_w / svg_h,
        buttons,
    })
}

fn collect_button_shapes(
    group: &resvg::usvg::Group,
    svg_w: f32,
    svg_h: f32,
    buttons: &mut BTreeMap<String, RenderedButtonShape>,
) {
    for node in group.children() {
        let id = node.id();
        if let Some(btn_id) = id.strip_prefix("btn-")
            && let Some(shape) = build_button_shape(node, svg_w, svg_h)
        {
            buttons.insert(btn_id.to_owned(), shape);
            continue;
        }
        if let Node::Group(child_group) = node {
            collect_button_shapes(child_group, svg_w, svg_h, buttons);
        }
    }
}

fn collect_node_paths(node: &Node, filled_only: bool, out: &mut Vec<(SkiaPath, Transform)>) {
    match node {
        Node::Path(path) => {
            if !filled_only || path.fill().is_some() {
                let ts = path.abs_transform();
                let skia_ts = Transform::from_row(ts.sx, ts.ky, ts.kx, ts.sy, ts.tx, ts.ty);
                out.push((path.data().clone(), skia_ts));
            }
        }
        Node::Group(group) => {
            for child in group.children() {
                collect_node_paths(child, filled_only, out);
            }
        }
        _ => {}
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn build_button_shape(node: &Node, svg_w: f32, svg_h: f32) -> Option<RenderedButtonShape> {
    let mut paths = Vec::new();
    collect_node_paths(node, true, &mut paths);
    if paths.is_empty() {
        collect_node_paths(node, false, &mut paths);
    }
    if paths.is_empty() {
        return None;
    }

    let bbox = node.abs_bounding_box();
    let left = (bbox.x() - OVERLAY_PAD_SVG).max(0.0);
    let top = (bbox.y() - OVERLAY_PAD_SVG).max(0.0);
    let right = (bbox.right() + OVERLAY_PAD_SVG).min(svg_w);
    let bottom = (bbox.bottom() + OVERLAY_PAD_SVG).min(svg_h);
    let pad_w = (right - left).max(1.0);
    let pad_h = (bottom - top).max(1.0);

    // Build 1x SVG-unit exact hit mask; highlight layers are rendered lazily.
    let mask_x = bbox.x().floor();
    let mask_y = bbox.y().floor();
    let mask_w = (bbox.right().ceil() - mask_x).max(1.0) as u32;
    let mask_h = (bbox.bottom().ceil() - mask_y).max(1.0) as u32;
    let mut mask_pix = Pixmap::new(mask_w, mask_h)?;
    let mut mask_paint = Paint::default();
    mask_paint.set_color(Color::WHITE);
    for (path, path_ts) in &paths {
        let local_ts = path_ts.post_translate(-mask_x, -mask_y);
        mask_pix.fill_path(path, &mask_paint, FillRule::Winding, local_ts, None);
    }
    let mask: Vec<bool> = mask_pix
        .data()
        .as_chunks::<4>()
        .0
        .iter()
        .map(|px| px[3] > 0)
        .collect();

    Some(RenderedButtonShape {
        rect: NormalizedRect {
            x: left / svg_w,
            y: top / svg_h,
            w: pad_w / svg_w,
            h: pad_h / svg_h,
        },
        overlay_origin: (left, top),
        overlay_size: (pad_w, pad_h),
        paths,
        hover_image: OnceLock::new(),
        selected_image: OnceLock::new(),
        pressed_image: OnceLock::new(),
        mask_x,
        mask_y,
        mask_w,
        mask_h,
        mask,
    })
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn render_highlight_overlay(
    paths: &[(SkiaPath, Transform)],
    origin_x: f32,
    origin_y: f32,
    width: f32,
    height: f32,
    fill_color: Color,
    stroke_color: Color,
) -> Option<Arc<Pixmap>> {
    let px_w = (width * RENDER_SCALE).ceil().max(1.0) as u32;
    let px_h = (height * RENDER_SCALE).ceil().max(1.0) as u32;
    let mut pixmap = Pixmap::new(px_w, px_h)?;

    let mut fill_paint = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    fill_paint.set_color(fill_color);

    let mut stroke_paint = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    stroke_paint.set_color(stroke_color);

    let stroke = Stroke {
        width: 2.2,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Stroke::default()
    };

    for (path, path_ts) in paths {
        let local_ts = path_ts
            .post_translate(-origin_x, -origin_y)
            .post_scale(RENDER_SCALE, RENDER_SCALE);
        pixmap.fill_path(path, &fill_paint, FillRule::Winding, local_ts, None);
        pixmap.stroke_path(path, &stroke_paint, &stroke, local_ts, None);
    }

    Some(Arc::new(pixmap))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rasterizes_button_overlays_lazily_and_caches_them() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><circle id="btn-ok" cx="5" cy="5" r="4"/></svg>"#;
        let layout = parse_and_render_svg(svg);
        assert!(layout.is_some(), "valid SVG should render");
        let Some(layout) = layout else {
            return;
        };
        let shape = layout.buttons.get("ok");
        assert!(shape.is_some(), "circle should produce btn-ok");
        let Some(shape) = shape else {
            return;
        };
        assert_eq!(layout.hit_test(0.5, 0.5), Some("ok"));
        assert!(shape.selected_image.get().is_none());
        let first = shape.selected_image();
        let second = shape.selected_image();
        assert!(matches!((&first, &second), (Some(a), Some(b)) if Arc::ptr_eq(a, b)));
        assert!(shape.pressed_image().is_some());
        assert!(shape.hover_image().is_some());
    }

    #[test]
    fn invalid_svg_has_no_layout() {
        assert!(parse_and_render_svg("invalid").is_none());
    }

    #[test]
    fn rejects_out_of_bounds_normalized_coordinates() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><rect id="btn-ok" x="0" y="0" width="10" height="10"/></svg>"#;
        let Some(layout) = parse_and_render_svg(svg) else {
            return;
        };
        assert_eq!(layout.hit_test(-0.1, 0.5), None);
        assert_eq!(layout.hit_test(1.1, 0.5), None);
        assert_eq!(layout.hit_test(0.5, -0.1), None);
        assert_eq!(layout.hit_test(0.5, 1.1), None);
    }

    #[test]
    fn extracts_and_hit_tests_dpad_sectors_without_overlap() {
        let svg = r##"
        <svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 180 640">
          <g id="btn-up"><path d="M48.3 120.3 A59 59 0 0 1 131.7 120.3 L109.1 142.9 A27 27 0 0 0 70.9 142.9 Z" fill="transparent"/></g>
          <g id="btn-down"><path d="M131.7 203.7 A59 59 0 0 1 48.3 203.7 L70.9 181.1 A27 27 0 0 0 109.1 181.1 Z" fill="transparent"/></g>
          <g id="btn-left"><path d="M48.3 203.7 A59 59 0 0 1 48.3 120.3 L70.9 142.9 A27 27 0 0 0 70.9 181.1 Z" fill="transparent"/></g>
          <g id="btn-right"><path d="M131.7 120.3 A59 59 0 0 1 131.7 203.7 L109.1 181.1 A27 27 0 0 0 109.1 142.9 Z" fill="transparent"/></g>
          <g id="btn-ok"><circle cx="90" cy="162" r="27" fill="#232426"/></g>
        </svg>
        "##;
        let layout = parse_and_render_svg(svg);
        assert!(layout.is_some());
        if let Some(layout) = layout {
            assert_eq!(layout.buttons.len(), 5);
            assert_eq!(layout.hit_test(90.0 / 180.0, 120.0 / 640.0), Some("up"));
            assert_eq!(layout.hit_test(90.0 / 180.0, 204.0 / 640.0), Some("down"));
            assert_eq!(layout.hit_test(48.0 / 180.0, 162.0 / 640.0), Some("left"));
            assert_eq!(layout.hit_test(132.0 / 180.0, 162.0 / 640.0), Some("right"));
            assert_eq!(layout.hit_test(90.0 / 180.0, 162.0 / 640.0), Some("ok"));
        }
    }
}
