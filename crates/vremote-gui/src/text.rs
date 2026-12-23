//! System font discovery (`fontconfig`) and glyph rasterization (`freetype-rs`)
//! with automatic per-character fallback (Latin, CJK, UI symbols) and bounded glyph caching.

use std::collections::HashMap;
use std::ffi::CString;
use std::path::PathBuf;

use fontconfig::{CharSet, FC_FAMILY, FC_STYLE, Fontconfig, Pattern};
use freetype::bitmap::PixelMode;
use freetype::face::LoadFlag;
use freetype::{Face, Library};
use resvg::tiny_skia::Pixmap;

const MAX_CACHED_GLYPHS: usize = 4096;
const MAX_FALLBACK_FACES: usize = 16;

/// Font weight used across the GUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FontWeight {
    Regular,
    Medium,
    SemiBold,
}

impl FontWeight {
    const fn style_hint(self) -> &'static str {
        match self {
            Self::Regular => "Regular",
            Self::Medium => "Medium",
            Self::SemiBold => "Bold",
        }
    }

    const fn cache_bucket(self) -> u8 {
        match self {
            Self::Regular => 0,
            Self::Medium => 1,
            Self::SemiBold => 2,
        }
    }
}

/// Horizontal text alignment inside a bounding box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextAlign {
    Left,
    Center,
    Right,
}

/// Overflow policy when text exceeds the available width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextOverflow {
    /// Clip characters extending past the right edge.
    Clip,
    /// Append `…` when the string does not fit.
    EllipsisEnd,
    /// Show the trailing portion of the string (useful for text inputs).
    Tail,
}

/// Physical pixel rectangle for text layout and clipping.
#[derive(Debug, Clone, Copy)]
pub struct RectPx {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// Visual styling for a text draw call.
#[derive(Debug, Clone, Copy)]
pub struct TextStyle {
    pub size_px: f32,
    pub weight: FontWeight,
    pub color: [u8; 4],
    pub align: TextAlign,
    pub overflow: TextOverflow,
}

#[derive(Debug, Clone)]
struct CachedGlyph {
    width: i32,
    height: i32,
    left: i32,
    top: i32,
    advance_x: f32,
    alpha: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FaceKey {
    path: PathBuf,
    index: isize,
}

struct LoadedFace {
    key: FaceKey,
    face: Face,
}

/// `FreeType` + Fontconfig text engine with bounded glyph cache and automatic fallback.
pub struct TextEngine {
    fc: Option<Fontconfig>,
    library: Option<Library>,
    primary: [Option<LoadedFace>; 3],
    fallbacks: [Vec<LoadedFace>; 3],
    cache: HashMap<(u8, u32, char), CachedGlyph>,
}

impl std::fmt::Debug for TextEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TextEngine")
            .field("has_library", &self.library.is_some())
            .field("cached_glyphs", &self.cache.len())
            .finish_non_exhaustive()
    }
}

impl TextEngine {
    /// Initialize Fontconfig and `FreeType` and open primary UI faces.
    pub fn new() -> Self {
        let fc = Fontconfig::new();
        let library = Library::init().ok();
        let mut engine = Self {
            fc,
            library,
            primary: [None, None, None],
            fallbacks: [Vec::new(), Vec::new(), Vec::new()],
            cache: HashMap::new(),
        };
        engine.load_primary(FontWeight::Regular);
        engine.load_primary(FontWeight::Medium);
        engine.load_primary(FontWeight::SemiBold);
        engine
    }

    fn load_primary(&mut self, weight: FontWeight) {
        let (Some(fc), Some(lib)) = (&self.fc, &self.library) else {
            return;
        };
        let matched = fc
            .find("sans-serif", Some(weight.style_hint()))
            .or_else(|_| fc.find("sans-serif", None));
        let Ok(font) = matched else {
            return;
        };
        let index = isize::try_from(font.index.unwrap_or(0)).unwrap_or(0);
        if let Ok(face) = lib.new_face(&font.path, index) {
            let key = FaceKey {
                path: font.path,
                index,
            };
            self.primary[usize::from(weight.cache_bucket())] = Some(LoadedFace { key, face });
        }
    }

    /// Measure the advance width of `text` in physical pixels.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub fn measure_width(&mut self, text: &str, size_px: f32, weight: FontWeight) -> f32 {
        let px = size_px.round().max(1.0) as u32;
        let mut width = 0.0_f32;
        for ch in text.chars() {
            width += self.glyph_advance(weight, px, ch);
        }
        width
    }

    /// Render a single line of text vertically centered inside `rect`.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub fn draw_text(&mut self, pixmap: &mut Pixmap, rect: RectPx, text: &str, style: TextStyle) {
        if text.is_empty() || rect.w <= 0.5 || rect.h <= 0.5 {
            return;
        }
        let px = style.size_px.round().max(1.0) as u32;
        let fitted = self.fit_text(text, rect.w, px, style.weight, style.overflow);
        let total_w = self.measure_width(
            &fitted,
            f32::from_bits(style.size_px.to_bits()),
            style.weight,
        );

        let start_x = match style.align {
            TextAlign::Left => rect.x,
            TextAlign::Center => rect.x + ((rect.w - total_w) * 0.5).max(0.0),
            TextAlign::Right => rect.x + (rect.w - total_w).max(0.0),
        };
        // Optically center baseline inside rect height.
        let baseline_y = rect.y + f32::midpoint(rect.h, style.size_px * 0.72);

        let clip_left = rect.x.floor() as i32;
        let clip_top = rect.y.floor() as i32;
        let clip_right = (rect.x + rect.w).ceil() as i32;
        let clip_bottom = (rect.y + rect.h).ceil() as i32;

        let mut pen_x = start_x;
        for ch in fitted.chars() {
            let glyph = self.get_or_rasterize(style.weight, px, ch);
            let gx = pen_x.round() as i32 + glyph.left;
            let gy = baseline_y.round() as i32 - glyph.top;
            blit_glyph(
                pixmap,
                &glyph,
                (gx, gy),
                (clip_left, clip_top, clip_right, clip_bottom),
                style.color,
            );
            pen_x += glyph.advance_x;
            if pen_x > rect.x + rect.w + 2.0 {
                break;
            }
        }
    }

    #[allow(clippy::cast_precision_loss)]
    fn fit_text(
        &mut self,
        text: &str,
        max_w: f32,
        px: u32,
        weight: FontWeight,
        overflow: TextOverflow,
    ) -> String {
        if overflow == TextOverflow::Clip {
            return text.to_owned();
        }
        let total = self.measure_width(text, px as f32, weight);
        if total <= max_w {
            return text.to_owned();
        }
        match overflow {
            TextOverflow::Clip => text.to_owned(),
            TextOverflow::EllipsisEnd => {
                let ellipsis_w = self.glyph_advance(weight, px, '…');
                let budget = (max_w - ellipsis_w).max(0.0);
                let mut out = String::new();
                let mut acc = 0.0_f32;
                for ch in text.chars() {
                    let adv = self.glyph_advance(weight, px, ch);
                    if acc + adv > budget {
                        break;
                    }
                    acc += adv;
                    out.push(ch);
                }
                out.push('…');
                out
            }
            TextOverflow::Tail => {
                let chars: Vec<char> = text.chars().collect();
                let mut acc = 0.0_f32;
                let mut start = chars.len();
                for idx in (0..chars.len()).rev() {
                    let adv = self.glyph_advance(weight, px, chars[idx]);
                    if acc + adv > max_w {
                        break;
                    }
                    acc += adv;
                    start = idx;
                }
                chars[start..].iter().collect()
            }
        }
    }

    fn glyph_advance(&mut self, weight: FontWeight, px: u32, ch: char) -> f32 {
        let key = (weight.cache_bucket(), px, ch);
        if let Some(cached) = self.cache.get(&key) {
            return cached.advance_x;
        }
        self.get_or_rasterize(weight, px, ch).advance_x
    }

    fn get_or_rasterize(&mut self, weight: FontWeight, px: u32, ch: char) -> CachedGlyph {
        let key = (weight.cache_bucket(), px, ch);
        if let Some(cached) = self.cache.get(&key) {
            return cached.clone();
        }
        if self.cache.len() >= MAX_CACHED_GLYPHS {
            self.cache.clear();
        }
        let glyph = self.rasterize_char(weight, px, ch);
        self.cache.insert(key, glyph.clone());
        glyph
    }

    #[allow(clippy::cast_precision_loss)]
    fn rasterize_char(&mut self, weight: FontWeight, px: u32, ch: char) -> CachedGlyph {
        let bucket = usize::from(weight.cache_bucket());
        let code = ch as usize;

        if let Some(primary) = &self.primary[bucket]
            && primary.face.get_char_index(code).is_some()
            && let Some(glyph) = render_from_face(&primary.face, px, code)
        {
            return glyph;
        }

        for fallback in &self.fallbacks[bucket] {
            if fallback.face.get_char_index(code).is_some()
                && let Some(glyph) = render_from_face(&fallback.face, px, code)
            {
                return glyph;
            }
        }

        if let Some(loaded) = self.find_fallback_face(weight, ch) {
            let glyph = render_from_face(&loaded.face, px, code);
            let bucket_vec = &mut self.fallbacks[bucket];
            if bucket_vec.len() < MAX_FALLBACK_FACES
                && !bucket_vec.iter().any(|f| f.key == loaded.key)
            {
                bucket_vec.push(loaded);
            }
            if let Some(glyph) = glyph {
                return glyph;
            }
        }

        if let Some(primary) = &self.primary[bucket]
            && let Some(glyph) = render_from_face(&primary.face, px, code)
        {
            return glyph;
        }

        CachedGlyph {
            width: 0,
            height: 0,
            left: 0,
            top: 0,
            advance_x: px as f32 * 0.5,
            alpha: Vec::new(),
        }
    }

    fn find_fallback_face(&self, weight: FontWeight, ch: char) -> Option<LoadedFace> {
        let (Some(fc), Some(lib)) = (&self.fc, &self.library) else {
            return None;
        };
        let mut pat = Pattern::new(fc).ok()?;
        let family = CString::new("sans-serif").ok()?;
        pat.add_string(FC_FAMILY, &family).ok()?;
        let style = CString::new(weight.style_hint()).ok()?;
        let _ = pat.add_string(FC_STYLE, &style);
        let mut charset = CharSet::new(fc).ok()?;
        charset.add_char(ch).ok()?;
        pat.add_charset(charset).ok()?;

        let matched = pat.font_match().ok()?;
        let path = PathBuf::from(matched.filename().ok()?);
        let index = isize::try_from(matched.face_index().unwrap_or(0)).unwrap_or(0);
        let face = lib.new_face(&path, index).ok()?;
        // Verify the matched font actually contains this codepoint.
        face.get_char_index(ch as usize)?;
        Some(LoadedFace {
            key: FaceKey { path, index },
            face,
        })
    }
}

impl Default for TextEngine {
    fn default() -> Self {
        Self::new()
    }
}

#[allow(clippy::cast_precision_loss)]
fn render_from_face(face: &Face, px: u32, char_code: usize) -> Option<CachedGlyph> {
    face.set_pixel_sizes(0, px).ok()?;
    face.load_char(char_code, LoadFlag::RENDER | LoadFlag::TARGET_NORMAL)
        .ok()?;
    let slot = face.glyph();
    let bitmap = slot.bitmap();
    let width = bitmap.width();
    let height = bitmap.rows();
    let pitch = bitmap.pitch();
    let advance_x = (slot.advance().x as f32) / 64.0;

    if width <= 0 || height <= 0 {
        return Some(CachedGlyph {
            width: 0,
            height: 0,
            left: slot.bitmap_left(),
            top: slot.bitmap_top(),
            advance_x,
            alpha: Vec::new(),
        });
    }

    let w_usize = usize::try_from(width).ok()?;
    let h_usize = usize::try_from(height).ok()?;
    let stride = usize::try_from(pitch.unsigned_abs()).ok()?;
    let buf = bitmap.buffer();
    let mut alpha = vec![0_u8; w_usize * h_usize];

    match bitmap.pixel_mode().ok()? {
        PixelMode::Gray => {
            for row in 0..h_usize {
                let src_row = if pitch >= 0 { row } else { h_usize - 1 - row };
                let src_off = src_row * stride;
                let dst_off = row * w_usize;
                if src_off + w_usize <= buf.len() {
                    alpha[dst_off..dst_off + w_usize]
                        .copy_from_slice(&buf[src_off..src_off + w_usize]);
                }
            }
        }
        PixelMode::Mono => {
            for row in 0..h_usize {
                let src_row = if pitch >= 0 { row } else { h_usize - 1 - row };
                let src_off = src_row * stride;
                for col in 0..w_usize {
                    let byte_idx = src_off + (col / 8);
                    let bit = 7 - (col % 8);
                    if let Some(b) = buf.get(byte_idx)
                        && (b >> bit) & 1 != 0
                    {
                        alpha[row * w_usize + col] = 255;
                    }
                }
            }
        }
        _ => {}
    }

    Some(CachedGlyph {
        width,
        height,
        left: slot.bitmap_left(),
        top: slot.bitmap_top(),
        advance_x,
        alpha,
    })
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap
)]
fn blit_glyph(
    pixmap: &mut Pixmap,
    glyph: &CachedGlyph,
    origin: (i32, i32),
    clip: (i32, i32, i32, i32),
    color: [u8; 4],
) {
    if glyph.width <= 0 || glyph.height <= 0 || color[3] == 0 {
        return;
    }
    let pm_w = pixmap.width() as i32;
    let pm_h = pixmap.height() as i32;
    let (ox, oy) = origin;
    let (cx0, cy0, cx1, cy1) = clip;

    let min_x = ox.max(cx0).max(0);
    let min_y = oy.max(cy0).max(0);
    let max_x = (ox + glyph.width).min(cx1).min(pm_w);
    let max_y = (oy + glyph.height).min(cy1).min(pm_h);
    if min_x >= max_x || min_y >= max_y {
        return;
    }

    let data = pixmap.data_mut();
    let gw = glyph.width as usize;
    let pm_w_usize = pm_w as usize;
    let src_r = u32::from(color[0]);
    let src_g = u32::from(color[1]);
    let src_b = u32::from(color[2]);
    let color_a = u32::from(color[3]);

    for dy in min_y..max_y {
        let sy = (dy - oy) as usize;
        let row_dst = (dy as usize) * pm_w_usize;
        let row_src = sy * gw;
        for dx in min_x..max_x {
            let sx = (dx - ox) as usize;
            let cov = u32::from(glyph.alpha[row_src + sx]);
            if cov == 0 {
                continue;
            }
            let sa = (cov * color_a + 127) / 255;
            if sa == 0 {
                continue;
            }
            let inv_sa = 255 - sa;
            let idx = (row_dst + (dx as usize)) * 4;
            let pr = (src_r * sa + 127) / 255;
            let pg = (src_g * sa + 127) / 255;
            let pb = (src_b * sa + 127) / 255;

            data[idx] = (pr + (u32::from(data[idx]) * inv_sa + 127) / 255).min(255) as u8;
            data[idx + 1] = (pg + (u32::from(data[idx + 1]) * inv_sa + 127) / 255).min(255) as u8;
            data[idx + 2] = (pb + (u32::from(data[idx + 2]) * inv_sa + 127) / 255).min(255) as u8;
            data[idx + 3] = (sa + (u32::from(data[idx + 3]) * inv_sa + 127) / 255).min(255) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_ascii_and_cjk_into_pixmap_without_panicking() {
        let mut engine = TextEngine::new();
        let Some(mut pixmap) = Pixmap::new(240, 48) else {
            return;
        };
        engine.draw_text(
            &mut pixmap,
            RectPx {
                x: 8.0,
                y: 8.0,
                w: 224.0,
                h: 32.0,
            },
            "Vremote 遥控器 ▾",
            TextStyle {
                size_px: 16.0,
                weight: FontWeight::SemiBold,
                color: [0xee, 0xf1, 0xf6, 0xff],
                align: TextAlign::Left,
                overflow: TextOverflow::EllipsisEnd,
            },
        );
        let non_zero = pixmap.data().iter().any(|&b| b != 0);
        assert!(non_zero, "rendered text should produce visible pixels");
    }

    #[test]
    fn ellipsis_and_tail_overflow_respect_budget() {
        let mut engine = TextEngine::new();
        let long = "abcdefghijklmnopqrstuvwxyz0123456789";
        let ell = engine.fit_text(
            long,
            60.0,
            14,
            FontWeight::Regular,
            TextOverflow::EllipsisEnd,
        );
        assert!(ell.ends_with('…'));
        assert!(ell.len() < long.len());

        let tail = engine.fit_text(long, 60.0, 14, FontWeight::Regular, TextOverflow::Tail);
        assert!(long.ends_with(&tail));
        assert!(tail.len() < long.len());
    }
}
