//! Anti-aliased TrueType text rasterizer with glyph caching over `fontdue`.

use std::collections::HashMap;

use crate::framebuffer::{ClipRect, Framebuffer, blend_over};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct GlyphKey {
    font_id: u8,
    ch: char,
    /// Font size quantized to 0.25px increments for high cache hit rate.
    size_quarters: u16,
}

struct CachedGlyph {
    metrics: fontdue::Metrics,
    bitmap: Vec<u8>,
}

/// Persistent glyph rasterization cache across frames.
#[derive(Default)]
pub struct GlyphCache {
    glyphs: HashMap<GlyphKey, CachedGlyph>,
}

impl GlyphCache {
    pub fn new() -> Self {
        Self {
            glyphs: HashMap::with_capacity(1024),
        }
    }

    pub fn len(&self) -> usize {
        self.glyphs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.glyphs.is_empty()
    }

    fn get_or_rasterize(
        &mut self,
        font: &fontdue::Font,
        font_id: u8,
        ch: char,
        size: f32,
    ) -> &CachedGlyph {
        let clamped = size.clamp(1.0, 256.0);
        let size_quarters = (clamped * 4.0).round() as u16;
        let key = GlyphKey {
            font_id,
            ch,
            size_quarters,
        };
        let quantized_size = size_quarters as f32 * 0.25;
        self.glyphs.entry(key).or_insert_with(|| {
            let (metrics, bitmap) = font.rasterize(ch, quantized_size);
            CachedGlyph { metrics, bitmap }
        })
    }

    /// Measure the horizontal advance width of `text` at `size` px.
    pub fn measure_text(&mut self, font: &fontdue::Font, font_id: u8, text: &str, size: f32) -> f32 {
        let mut w = 0.0f32;
        for ch in text.chars() {
            let g = self.get_or_rasterize(font, font_id, ch, size);
            w += g.metrics.advance_width;
        }
        w
    }

    /// Rasterize `text` onto `fb` starting at `(x, baseline_y)` clipped to `clip`.
    /// Returns the total horizontal advance width.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_text(
        &mut self,
        fb: &mut Framebuffer,
        font: &fontdue::Font,
        font_id: u8,
        text: &str,
        x: f32,
        baseline_y: f32,
        size: f32,
        rgba: [u8; 4],
        clip: ClipRect,
    ) -> f32 {
        if rgba[3] == 0 || text.is_empty() || clip.is_empty() || size <= 0.0 {
            return 0.0;
        }

        // Fast vertical reject: rough bounding box around baseline.
        let top_approx = (baseline_y - size * 1.25).floor() as i32;
        let bot_approx = (baseline_y + size * 0.5).ceil() as i32;
        if bot_approx <= clip.y0 || top_approx >= clip.y1 {
            return 0.0;
        }

        let [r, g, b, a] = rgba;
        let stride = fb.width as usize;
        let fb_w = fb.width as i32;
        let fb_h = fb.height as i32;

        let mut cursor_x = x;
        for ch in text.chars() {
            let glyph = self.get_or_rasterize(font, font_id, ch, size);
            let m = &glyph.metrics;

            if m.width > 0 && m.height > 0 {
                let gx0 = (cursor_x.round() as i32) + m.xmin;
                let gy0 = (baseline_y.round() as i32) - (m.height as i32) - m.ymin;
                let gx1 = gx0 + m.width as i32;
                let gy1 = gy0 + m.height as i32;

                let cx0 = gx0.max(clip.x0).max(0);
                let cy0 = gy0.max(clip.y0).max(0);
                let cx1 = gx1.min(clip.x1).min(fb_w);
                let cy1 = gy1.min(clip.y1).min(fb_h);

                if cx0 < cx1 && cy0 < cy1 {
                    let gw = m.width;
                    let bitmap = &glyph.bitmap;
                    for py in cy0..cy1 {
                        let by = (py - gy0) as usize;
                        let dst_row = (py as usize) * stride;
                        let src_row = by * gw;
                        for px in cx0..cx1 {
                            let bx = (px - gx0) as usize;
                            let cov = bitmap[src_row + bx];
                            if cov == 0 {
                                continue;
                            }
                            let eff_a = if a == 255 {
                                cov
                            } else {
                                ((cov as u32 * a as u32 + 128) / 255) as u8
                            };
                            if eff_a == 0 {
                                continue;
                            }
                            let di = dst_row + px as usize;
                            fb.pixels[di] = blend_over(fb.pixels[di], r, g, b, eff_a);
                        }
                    }
                }
            }

            cursor_x += m.advance_width;
            if cursor_x > clip.x1 as f32 + size {
                break;
            }
        }

        cursor_x - x
    }
}
