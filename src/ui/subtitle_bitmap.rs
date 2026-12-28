//! Outlined subtitle text as an image: fill and stroke from one rendering of
//! the glyphs by Cosmic Text, so that they always match.
//! A high-resolution RGBA texture is scaled to logical pixels by GPUI.

use std::cell::RefCell;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, LazyLock};

use cosmic_text::{Align, Attrs, Buffer, Color, Family, FontSystem, Metrics, Shaping, SwashCache, Weight};
use gpui::RenderImage;

use super::{subtitle_fonts, subtitle_style};

thread_local! {
    static RASTERIZER: RefCell<Rasterizer> = RefCell::new(Rasterizer::new());
}

/// An outlined line of text and its size in device pixels.
#[derive(Clone)]
pub struct Outlined {
    pub image: Arc<RenderImage>,
    pub width: u32,
    pub height: u32,
}

struct Rasterizer {
    fonts: FontSystem,
    cache: SwashCache,
}

impl Rasterizer {
    fn new() -> Self {
        // `FontSystem::new`, but for the scan of every installed font.
        let locale = sys_locale::get_locale().unwrap_or_else(|| "en-US".into());
        let mut db = subtitle_fonts::database();
        db.set_monospace_family("Noto Sans Mono");
        db.set_sans_serif_family("Open Sans");
        db.set_serif_family("DejaVu Serif");
        Self { fonts: FontSystem::new_with_locale_and_db(locale, db), cache: SwashCache::new() }
    }

    fn render(
        &mut self,
        text: &str,
        family: &str,
        weight: u16,
        font_size: f32,
        logical_width: f32,
        scale: f32,
    ) -> Option<Outlined> {
        let line_height = subtitle_style::line_height(font_size);
        let metrics = Metrics::new(font_size * scale, line_height * scale);
        let mut buffer = Buffer::new(&mut self.fonts, metrics);
        let w = (logical_width * scale).ceil().max(1.0) as u32;
        // Guard against pathological allocation sizes.
        if text.is_empty() || w > 16384 {
            return None;
        }
        let pad = padding(font_size, scale);
        let aw = w.checked_add(pad * 2)?;
        // The original implementation allocated only one line of height,
        // causing subsequent soft-wrapped rows to disappear. Measure the
        // shaped, wrapped text before allocating its bitmap.
        let mut buf = buffer.borrow_with(&mut self.fonts);
        const MAX_HEIGHT: f32 = 2048.0;
        buf.set_size(Some(w as f32), Some(MAX_HEIGHT));
        buf.set_text(text, &Attrs::new().family(Family::Name(family)).weight(Weight(weight)), Shaping::Advanced);
        // Center each *visual* row, including rows created by soft wrapping.
        // Centering the final image alone would not center shorter wrapped rows.
        for line in buf.lines.iter_mut() {
            line.set_align(Some(Align::Center));
        }
        buf.shape_until_scroll(true);
        let visual_lines = buf.layout_runs().count();
        if visual_lines == 0 {
            return None;
        }
        let h = (visual_lines as f32 * line_height * scale).ceil() as u32;
        if h > MAX_HEIGHT as u32 {
            return None;
        }
        let ah = h.checked_add(pad * 2)?;
        let mut alpha = vec![0u8; (aw as usize).checked_mul(ah as usize)?];
        // Draw using the same width/wrapping, now at the measured height.
        buf.set_size(Some(w as f32), Some(h as f32));
        buf.shape_until_scroll(true);
        {
            buf.draw(&mut self.cache, Color::rgb(255, 255, 255), |x, y, gw, gh, color| {
                let a = color.a();
                if a == 0 {
                    return;
                }
                for dy in 0..gh {
                    for dx in 0..gw {
                        let px = x + dx as i32 + pad as i32;
                        let py = y + dy as i32 + pad as i32;
                        if px >= 0 && py >= 0 && (px as u32) < aw && (py as u32) < ah {
                            let idx = py as usize * aw as usize + px as usize;
                            alpha[idx] = alpha[idx].max(a);
                        }
                    }
                }
            });
        }
        // Crop horizontally so the image can be centered by GPUI.
        let mut left = aw;
        let mut right = 0u32;
        for y in 0..ah {
            for x in 0..aw {
                if alpha[y as usize * aw as usize + x as usize] > 0 {
                    left = left.min(x);
                    right = right.max(x + 1);
                }
            }
        }
        if left == aw {
            return None;
        }
        left = left.saturating_sub(pad);
        right = right.saturating_add(pad).min(aw);
        let out_w = right - left;
        let out_h = ah;
        let radius = (font_size * scale / 16.0).max(1.2 * scale).round().max(1.0) as usize;
        let mut fill = Vec::with_capacity(out_w as usize * out_h as usize);
        for row in alpha.chunks_exact(aw as usize) {
            fill.extend_from_slice(&row[left as usize..right as usize]);
        }
        let outline = dilate(&fill, out_w as usize, radius);
        let mut rgba = Vec::with_capacity(fill.len() * 4);
        for (fill, outline) in fill.into_iter().zip(outline) {
            // (The outline is at least as strong as the fill: nothing here.)
            if outline == 0 {
                rgba.extend([0; 4]);
                continue;
            }
            let fill = fill as f32 / 255.0;
            let stroke = (outline as f32 / 255.0) * 0.9;
            let a = fill + stroke * (1.0 - fill);
            let intensity = if a > 0.0 { (fill / a * 255.0).round() as u8 } else { 0 };
            rgba.extend([intensity, intensity, intensity, (a * 255.0).round() as u8]);
        }
        let bitmap = image::RgbaImage::from_raw(out_w, out_h, rgba)?;
        let image = Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(bitmap)]));
        Some(Outlined { image, width: out_w, height: out_h })
    }
}

/// Grows `mask` (rows of `width`) by a disc of `radius`: each pixel becomes
/// the strongest one within that distance.
fn dilate(mask: &[u8], width: usize, radius: usize) -> Vec<u8> {
    let height = mask.len() / width;
    // How far the disc reaches to either side, for each row above and below.
    let reach: Vec<usize> = (0..=radius).map(|dy| (radius * radius - dy * dy).isqrt()).collect();
    let mut out = mask.to_vec();
    for y in 0..height {
        for x in 0..width {
            let i = y * width + x;
            let a = mask[i];
            // Inside a glyph there is nothing to do: whatever this pixel's
            // disc covers, that of one nearer to the edge covers as well.
            let inside = a == 255
                && x > 0
                && x + 1 < width
                && y > 0
                && y + 1 < height
                && [i - 1, i + 1, i - width, i + width].iter().all(|&n| mask[n] == 255);
            if a == 0 || inside {
                continue;
            }
            for row in y.saturating_sub(radius)..(y + radius + 1).min(height) {
                let side = reach[row.abs_diff(y)];
                let (from, to) = (x.saturating_sub(side), (x + side + 1).min(width));
                for out in &mut out[row * width + from..row * width + to] {
                    *out = (*out).max(a);
                }
            }
        }
    }
    out
}

/// Room around the text for its stroke, in device pixels.
pub fn padding(font: f32, scale: f32) -> u32 {
    (font * scale / 16.0).max(1.2 * scale).ceil() as u32 + 3
}

/// Device pixels to draw text at for a window's scale. `MAVPLAYER_SUBTITLE_SS=2`
/// draws it at twice the size, to compare.
pub fn raster_scale(window_scale: f32) -> f32 {
    static SUPERSAMPLING: LazyLock<f32> =
        LazyLock::new(|| if std::env::var("MAVPLAYER_SUBTITLE_SS").as_deref() == Ok("2") { 2.0 } else { 1.0 });
    (window_scale * *SUPERSAMPLING).clamp(0.5, 8.0)
}

/// How far the stroke reaches beyond its line, in logical pixels.
pub fn stroke_reach(font: f32, window_scale: f32) -> f32 {
    let scale = raster_scale(window_scale);
    padding(font, scale) as f32 / scale
}

pub fn cache_key(text: &str, family: &str, weight: u16, font: f32, width: f32, scale: f32) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    family.hash(&mut hasher);
    weight.hash(&mut hasher);
    font.to_bits().hash(&mut hasher);
    width.to_bits().hash(&mut hasher);
    scale.to_bits().hash(&mut hasher);
    hasher.finish()
}

pub fn render_line(text: &str, family: &str, weight: u16, font: f32, width: f32, scale: f32) -> Option<Outlined> {
    RASTERIZER.with(|r| r.borrow_mut().render(text, family, weight, font, width, scale))
}

#[cfg(test)]
mod tests {
    use super::dilate;

    #[test]
    fn dilating_takes_the_strongest_pixel_in_reach() {
        let (width, height) = (41usize, 23usize);
        // Blobs with soft edges, some touching the border, and a speck.
        let mask: Vec<u8> = (0..width * height)
            .map(|i| {
                let (x, y) = ((i % width) as f32, (i / width) as f32);
                let blob = |cx: f32, cy: f32, r: f32| (r - (x - cx).hypot(y - cy)).clamp(0.0, 1.0);
                (blob(9.0, 9.0, 7.5).max(blob(39.0, 20.0, 6.2)).max(blob(24.0, 3.0, 0.6)) * 255.0) as u8
            })
            .collect();
        for radius in [1, 2, 5, 9] {
            let expected: Vec<u8> = (0..width * height)
                .map(|i| {
                    let near = |j: &usize| {
                        let (dx, dy) = ((i % width).abs_diff(j % width), (i / width).abs_diff(j / width));
                        dx * dx + dy * dy <= radius * radius
                    };
                    (0..width * height).filter(near).map(|j| mask[j]).max().unwrap_or(0)
                })
                .collect();
            assert_eq!(dilate(&mask, width, radius), expected, "radius {radius}");
        }
    }
}
