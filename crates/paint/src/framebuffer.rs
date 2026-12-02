//! Fast 2D software framebuffer and drawing primitives.

/// Pixel format is `0xFF_RR_GG_BB` (opaque alpha in top byte, compatible with
/// `softbuffer` and `minifb` zero-copy blitting).
#[derive(Debug, Clone)]
pub struct Framebuffer {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u32>,
}

/// Integer clipping rectangle in framebuffer coordinates (`x0..x1`, `y0..y1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipRect {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl ClipRect {
    #[inline]
    pub const fn new(x0: i32, y0: i32, x1: i32, y1: i32) -> Self {
        Self { x0, y0, x1, y1 }
    }

    #[inline]
    pub const fn full(width: u32, height: u32) -> Self {
        Self {
            x0: 0,
            y0: 0,
            x1: width as i32,
            y1: height as i32,
        }
    }

    #[inline]
    pub fn intersect(self, other: Self) -> Self {
        Self {
            x0: self.x0.max(other.x0),
            y0: self.y0.max(other.y0),
            x1: self.x1.min(other.x1),
            y1: self.y1.min(other.y1),
        }
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.x0 >= self.x1 || self.y0 >= self.y1
    }
}

/// Border stroke style for each of the four sides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StrokeStyle {
    #[default]
    None,
    Solid,
    Dashed,
    Dotted,
    Double,
}

/// Pack RGB into `0xFF_RR_GG_BB`.
#[inline]
pub const fn pack_rgb(r: u8, g: u8, b: u8) -> u32 {
    0xFF00_0000 | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
}

/// Fast integer alpha blend of `(r, g, b, a)` over an opaque `dst` (`0xFF_RR_GG_BB`).
#[inline]
pub const fn blend_over(dst: u32, r: u8, g: u8, b: u8, a: u8) -> u32 {
    if a == 255 {
        return pack_rgb(r, g, b);
    }
    if a == 0 {
        return dst;
    }
    let alpha = a as u32;
    let inv = 255 - alpha;

    let dr = (dst >> 16) & 0xFF;
    let dg = (dst >> 8) & 0xFF;
    let db = dst & 0xFF;

    // Exact rounding approximation for / 255: (v + 1 + (v >> 8)) >> 8
    let rr = r as u32 * alpha + dr * inv + 128;
    let rg = g as u32 * alpha + dg * inv + 128;
    let rb = b as u32 * alpha + db * inv + 128;

    let out_r = (rr + (rr >> 8)) >> 8;
    let out_g = (rg + (rg >> 8)) >> 8;
    let out_b = (rb + (rb >> 8)) >> 8;

    0xFF00_0000 | (out_r << 16) | (out_g << 8) | out_b
}

impl Framebuffer {
    /// Allocate a framebuffer filled with `bg_rgba` (typically opaque white).
    pub fn new(width: u32, height: u32, bg_rgba: [u8; 4]) -> Self {
        let len = (width as usize).saturating_mul(height as usize);
        let fill = pack_rgb(bg_rgba[0], bg_rgba[1], bg_rgba[2]);
        Self {
            width,
            height,
            pixels: vec![fill; len],
        }
    }

    /// Resize the framebuffer in place and clear to `bg_rgba`.
    pub fn resize(&mut self, width: u32, height: u32, bg_rgba: [u8; 4]) {
        self.width = width;
        self.height = height;
        let len = (width as usize).saturating_mul(height as usize);
        let fill = pack_rgb(bg_rgba[0], bg_rgba[1], bg_rgba[2]);
        self.pixels.resize(len, fill);
        self.pixels.fill(fill);
    }

    /// Clear the entire framebuffer to an opaque RGB color.
    #[inline]
    pub fn clear(&mut self, rgba: [u8; 4]) {
        let fill = pack_rgb(rgba[0], rgba[1], rgba[2]);
        self.pixels.fill(fill);
    }

    /// Shift pixels inside `clip` vertically by `-delta_y` pixels (positive `delta_y`
    /// scrolls content upward to reveal new content at the bottom).
    pub fn scroll_vertical(&mut self, clip: ClipRect, delta_y: i32) {
        let clip = clip.intersect(self.full_clip());
        if clip.is_empty() || delta_y == 0 {
            return;
        }
        let h = clip.y1 - clip.y0;
        let abs_d = delta_y.abs();
        if abs_d >= h {
            return;
        }
        let stride = self.width as usize;
        let x0 = clip.x0 as usize;
        let x1 = clip.x1 as usize;

        // Fast path: full-width clip can shift the entire contiguous slice in one memmove.
        if x0 == 0 && x1 == stride {
            let start = (clip.y0 as usize) * stride;
            let end = (clip.y1 as usize) * stride;
            let shift = (abs_d as usize) * stride;
            if delta_y > 0 {
                self.pixels.copy_within(start + shift..end, start);
            } else {
                self.pixels.copy_within(start..end - shift, start + shift);
            }
            return;
        }

        let row_len = x1 - x0;
        if delta_y > 0 {
            for y in clip.y0..(clip.y1 - delta_y) {
                let src = ((y + delta_y) as usize) * stride + x0;
                let dst = (y as usize) * stride + x0;
                self.pixels.copy_within(src..src + row_len, dst);
            }
        } else {
            let d = -delta_y;
            for y in ((clip.y0 + d)..clip.y1).rev() {
                let src = ((y - d) as usize) * stride + x0;
                let dst = (y as usize) * stride + x0;
                self.pixels.copy_within(src..src + row_len, dst);
            }
        }
    }

    #[inline]
    pub const fn full_clip(&self) -> ClipRect {
        ClipRect::full(self.width, self.height)
    }

    /// Fill an axis-aligned rectangle clipped to `clip`.
    pub fn fill_rect(&mut self, x: f32, y: f32, w: f32, h: f32, rgba: [u8; 4], clip: ClipRect) {
        if rgba[3] == 0 || w <= 0.0 || h <= 0.0 || clip.is_empty() {
            return;
        }
        // CSS pixel snapping: snap both edges with `round()` so an integer-sized box at a
        // fractional offset keeps its exact pixel width/height and adjacent boxes share a
        // crisp seam without 1px overlap. Preserve subpixel hairlines (`0 < w < 1`).
        let rx0 = x.round() as i32;
        let ry0 = y.round() as i32;
        let mut rx1 = (x + w).round() as i32;
        let mut ry1 = (y + h).round() as i32;
        if rx1 == rx0 && w > 0.0 {
            rx1 = rx0 + 1;
        }
        if ry1 == ry0 && h > 0.0 {
            ry1 = ry0 + 1;
        }
        let x0 = rx0.max(clip.x0).max(0);
        let y0 = ry0.max(clip.y0).max(0);
        let x1 = rx1.min(clip.x1).min(self.width as i32);
        let y1 = ry1.min(clip.y1).min(self.height as i32);

        if x0 >= x1 || y0 >= y1 {
            return;
        }

        let stride = self.width as usize;
        let ux0 = x0 as usize;
        let ux1 = x1 as usize;

        if rgba[3] == 255 {
            let color = pack_rgb(rgba[0], rgba[1], rgba[2]);
            for row in y0..y1 {
                let start = (row as usize) * stride + ux0;
                let end = (row as usize) * stride + ux1;
                self.pixels[start..end].fill(color);
            }
        } else {
            let [r, g, b, a] = rgba;
            for row in y0..y1 {
                let start = (row as usize) * stride + ux0;
                let end = (row as usize) * stride + ux1;
                for px in &mut self.pixels[start..end] {
                    *px = blend_over(*px, r, g, b, a);
                }
            }
        }
    }

    /// Fill a rectangle with anti-aliased per-corner radii (`[tl, tr, br, bl]`), clipped to `clip`.
    #[allow(clippy::too_many_arguments)]
    pub fn fill_rounded_rect(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radii: [f32; 4],
        rgba: [u8; 4],
        clip: ClipRect,
    ) {
        if rgba[3] == 0 || w <= 0.0 || h <= 0.0 || clip.is_empty() {
            return;
        }
        let radii = normalize_radii(radii, w, h);
        if radii.iter().all(|&r| (r - radii[0]).abs() < 1e-3) {
            self.fill_rounded_rect_uniform(x, y, w, h, radii[0], rgba, clip);
            return;
        }
        let x0 = (x.floor() as i32).max(clip.x0).max(0);
        let y0 = (y.floor() as i32).max(clip.y0).max(0);
        let x1 = ((x + w).ceil() as i32).min(clip.x1).min(self.width as i32);
        let y1 = ((y + h).ceil() as i32).min(clip.y1).min(self.height as i32);
        let (mid_x, mid_y) = (x + w * 0.5, y + h * 0.5);
        let (hx, hy) = (w * 0.5, h * 0.5);
        let stride = self.width as usize;
        for py in y0..y1 {
            for px in x0..x1 {
                let ax = (px as f32 + 0.5) - mid_x;
                let ay = (py as f32 + 0.5) - mid_y;
                let cov = (0.5 - sd_rounded_corners(ax, ay, hx, hy, radii)).clamp(0.0, 1.0);
                if cov <= 0.0 {
                    continue;
                }
                let a = (cov * rgba[3] as f32 + 0.5) as u8;
                let di = py as usize * stride + px as usize;
                self.pixels[di] = blend_over(self.pixels[di], rgba[0], rgba[1], rgba[2], a);
            }
        }
    }

    /// Uniform-radius fill used by `fill_rounded_rect` for the common all-corners-equal case.
    #[allow(clippy::too_many_arguments)]
    fn fill_rounded_rect_uniform(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        rgba: [u8; 4],
        clip: ClipRect,
    ) {
        if rgba[3] == 0 || w <= 0.0 || h <= 0.0 || clip.is_empty() {
            return;
        }
        let r = radius.clamp(0.0, (w * 0.5).min(h * 0.5));
        if r <= 0.5 {
            self.fill_rect(x, y, w, h, rgba, clip);
            return;
        }

        // CSS pixel snapping: snap both edges with `round()` so an integer-sized box at a
        // fractional offset keeps its exact pixel width/height and adjacent boxes share a
        // crisp seam without 1px overlap. Preserve subpixel hairlines (`0 < w < 1`).
        let rx0 = x.round() as i32;
        let ry0 = y.round() as i32;
        let mut rx1 = (x + w).round() as i32;
        let mut ry1 = (y + h).round() as i32;
        if rx1 == rx0 && w > 0.0 {
            rx1 = rx0 + 1;
        }
        if ry1 == ry0 && h > 0.0 {
            ry1 = ry0 + 1;
        }
        let x0 = rx0.max(clip.x0).max(0);
        let y0 = ry0.max(clip.y0).max(0);
        let x1 = rx1.min(clip.x1).min(self.width as i32);
        let y1 = ry1.min(clip.y1).min(self.height as i32);
        if x0 >= x1 || y0 >= y1 {
            return;
        }

        let stride = self.width as usize;
        let [cr, cg, cb, ca] = rgba;
        let opaque_color = pack_rgb(cr, cg, cb);

        // Corner circle centers in framebuffer coordinates.
        let left_cx = x + r;
        let right_cx = x + w - r;
        let top_cy = y + r;
        let bot_cy = y + h - r;

        let mid_y0 = (top_cy.ceil() as i32).clamp(y0, y1);
        let mid_y1 = (bot_cy.floor() as i32).clamp(mid_y0, y1);
        let mid_x0 = (left_cx.ceil() as i32).clamp(x0, x1);
        let mid_x1 = (right_cx.floor() as i32).clamp(mid_x0, x1);

        // Fast-path middle horizontal band (no corner rounding needed).
        if mid_y0 < mid_y1 {
            let ux0 = x0 as usize;
            let ux1 = x1 as usize;
            if ca == 255 {
                for row in mid_y0..mid_y1 {
                    let start = (row as usize) * stride + ux0;
                    let end = (row as usize) * stride + ux1;
                    self.pixels[start..end].fill(opaque_color);
                }
            } else {
                for row in mid_y0..mid_y1 {
                    let start = (row as usize) * stride + ux0;
                    let end = (row as usize) * stride + ux1;
                    for px in &mut self.pixels[start..end] {
                        *px = blend_over(*px, cr, cg, cb, ca);
                    }
                }
            }
        }

        // Top and bottom corner bands.
        let mut draw_corner_band = |row_start: i32, row_end: i32| {
            for py in row_start..row_end {
                let fy = py as f32 + 0.5;
                let dy = if fy < top_cy {
                    top_cy - fy
                } else if fy > bot_cy {
                    fy - bot_cy
                } else {
                    0.0
                };
                let dst_row = (py as usize) * stride;

                // Middle straight span between left and right corners.
                if mid_x0 < mid_x1 {
                    let start = dst_row + mid_x0 as usize;
                    let end = dst_row + mid_x1 as usize;
                    if ca == 255 {
                        self.pixels[start..end].fill(opaque_color);
                    } else {
                        for px in &mut self.pixels[start..end] {
                            *px = blend_over(*px, cr, cg, cb, ca);
                        }
                    }
                }

                // Left corner pixels.
                for px in x0..mid_x0 {
                    let fx = px as f32 + 0.5;
                    let dx = (left_cx - fx).max(0.0);
                    let dist = dx.hypot(dy) - r;
                    let cov = (0.5 - dist).clamp(0.0, 1.0);
                    if cov > 0.0 {
                        let eff_a = (ca as f32 * cov + 0.5) as u8;
                        if eff_a > 0 {
                            let di = dst_row + px as usize;
                            self.pixels[di] = blend_over(self.pixels[di], cr, cg, cb, eff_a);
                        }
                    }
                }

                // Right corner pixels.
                for px in mid_x1..x1 {
                    let fx = px as f32 + 0.5;
                    let dx = (fx - right_cx).max(0.0);
                    let dist = dx.hypot(dy) - r;
                    let cov = (0.5 - dist).clamp(0.0, 1.0);
                    if cov > 0.0 {
                        let eff_a = (ca as f32 * cov + 0.5) as u8;
                        if eff_a > 0 {
                            let di = dst_row + px as usize;
                            self.pixels[di] = blend_over(self.pixels[di], cr, cg, cb, eff_a);
                        }
                    }
                }
            }
        };

        draw_corner_band(y0, mid_y0);
        draw_corner_band(mid_y1, y1);
    }

    /// Draw a 4-sided box border with anti-aliased per-corner outer radii (`[tl, tr, br, bl]`).
    #[allow(clippy::too_many_arguments)]
    pub fn draw_rounded_border(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        widths: [f32; 4],
        colors: [[u8; 4]; 4],
        styles: [StrokeStyle; 4],
        radii: [f32; 4],
        clip: ClipRect,
    ) {
        if w <= 0.0 || h <= 0.0 || clip.is_empty() {
            return;
        }
        let radii = normalize_radii(radii, w, h);
        let [wt, wr, wb, wl] = widths;
        let uniform_solid = wt > 0.0
            && (wt - wr).abs() < 0.01
            && (wt - wb).abs() < 0.01
            && (wt - wl).abs() < 0.01
            && styles.iter().all(|&s| s == StrokeStyle::Solid)
            && colors[0] == colors[1]
            && colors[0] == colors[2]
            && colors[0] == colors[3];
        if !uniform_solid || radii.iter().all(|&r| r <= 0.5) {
            self.draw_border(x, y, w, h, widths, colors, styles, clip);
            return;
        }
        if radii.iter().all(|&r| (r - radii[0]).abs() < 1e-3) {
            self.draw_rounded_border_uniform(x, y, w, h, widths, colors, styles, radii[0], clip);
            return;
        }

        // Per-corner outer radii with a uniform solid border: coverage = outer - inner.
        let rgba = colors[0];
        if rgba[3] == 0 {
            return;
        }
        let bw = wt;
        let x0 = (x.floor() as i32).max(clip.x0).max(0);
        let y0 = (y.floor() as i32).max(clip.y0).max(0);
        let x1 = ((x + w).ceil() as i32).min(clip.x1).min(self.width as i32);
        let y1 = ((y + h).ceil() as i32).min(clip.y1).min(self.height as i32);
        let (mid_x, mid_y) = (x + w * 0.5, y + h * 0.5);
        let (hx, hy) = (w * 0.5, h * 0.5);
        let (hxi, hyi) = (hx - bw, hy - bw);
        let inner_r = radii.map(|r| (r - bw).max(0.0));
        let stride = self.width as usize;
        for py in y0..y1 {
            for px in x0..x1 {
                let ax = (px as f32 + 0.5) - mid_x;
                let ay = (py as f32 + 0.5) - mid_y;
                let cov_o = (0.5 - sd_rounded_corners(ax, ay, hx, hy, radii)).clamp(0.0, 1.0);
                if cov_o <= 0.0 {
                    continue;
                }
                let cov_i = if hxi <= 0.0 || hyi <= 0.0 {
                    0.0
                } else {
                    (0.5 - sd_rounded_corners(ax, ay, hxi, hyi, inner_r)).clamp(0.0, 1.0)
                };
                let cov = cov_o * (1.0 - cov_i);
                if cov <= 0.0 {
                    continue;
                }
                let a = (cov * rgba[3] as f32 + 0.5) as u8;
                let di = py as usize * stride + px as usize;
                self.pixels[di] = blend_over(self.pixels[di], rgba[0], rgba[1], rgba[2], a);
            }
        }
    }

    /// Uniform-radius border used by `draw_rounded_border` for the all-corners-equal case.
    #[allow(clippy::too_many_arguments)]
    fn draw_rounded_border_uniform(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        widths: [f32; 4],
        colors: [[u8; 4]; 4],
        _styles: [StrokeStyle; 4],
        radius: f32,
        clip: ClipRect,
    ) {
        let r = radius.clamp(0.0, (w * 0.5).min(h * 0.5));
        let [wt, _wr, _wb, _wl] = widths;

        let rgba = colors[0];
        if rgba[3] == 0 {
            return;
        }
        let bw = wt;
        // CSS pixel snapping: snap both edges with `round()` so an integer-sized box at a
        // fractional offset keeps its exact pixel width/height and adjacent boxes share a
        // crisp seam without 1px overlap. Preserve subpixel hairlines (`0 < w < 1`).
        let rx0 = x.round() as i32;
        let ry0 = y.round() as i32;
        let mut rx1 = (x + w).round() as i32;
        let mut ry1 = (y + h).round() as i32;
        if rx1 == rx0 && w > 0.0 {
            rx1 = rx0 + 1;
        }
        if ry1 == ry0 && h > 0.0 {
            ry1 = ry0 + 1;
        }
        let x0 = rx0.max(clip.x0).max(0);
        let y0 = ry0.max(clip.y0).max(0);
        let x1 = rx1.min(clip.x1).min(self.width as i32);
        let y1 = ry1.min(clip.y1).min(self.height as i32);
        if x0 >= x1 || y0 >= y1 {
            return;
        }

        // Corner margin covers both the outer radius and border thickness.
        let cs = r.max(bw);
        let cx_left = ((x + cs).ceil() as i32).clamp(x0, x1);
        let cx_right = ((x + w - cs).floor() as i32).clamp(cx_left, x1);
        let cy_top = ((y + cs).ceil() as i32).clamp(y0, y1);
        let cy_bot = ((y + h - cs).floor() as i32).clamp(cy_top, y1);

        // Straight segments strictly outside the 4 corner squares (zero double-blending).
        if cx_left < cx_right {
            let top_clip = ClipRect::new(cx_left, y0, cx_right, y1).intersect(clip);
            self.fill_rect(x, y, w, bw, rgba, top_clip);
            self.fill_rect(x, y + h - bw, w, bw, rgba, top_clip);
        }
        if cy_top < cy_bot {
            let side_clip = ClipRect::new(x0, cy_top, x1, cy_bot).intersect(clip);
            self.fill_rect(x, y, bw, h, rgba, side_clip);
            self.fill_rect(x + w - bw, y, bw, h, rgba, side_clip);
        }

        // Anti-aliased SDF ring in the 4 corner squares.
        let outer_hx = w * 0.5;
        let outer_hy = h * 0.5;
        let mid_x = x + outer_hx;
        let mid_y = y + outer_hy;
        let inner_hx = (outer_hx - bw).max(0.0);
        let inner_hy = (outer_hy - bw).max(0.0);
        let inner_r = (r - bw).max(0.0).min(inner_hx.min(inner_hy));
        let has_inner = inner_hx > 0.0 && inner_hy > 0.0;

        let stride = self.width as usize;
        let [cr, cg, cb, ca] = rgba;

        let corner_boxes = [
            (x0, y0, cx_left, cy_top),
            (cx_right, y0, x1, cy_top),
            (x0, cy_bot, cx_left, y1),
            (cx_right, cy_bot, x1, y1),
        ];

        for (bx0, by0, bx1, by1) in corner_boxes {
            if bx0 >= bx1 || by0 >= by1 {
                continue;
            }
            for py in by0..by1 {
                let ay = ((py as f32 + 0.5) - mid_y).abs();
                let dst_row = (py as usize) * stride;
                for px in bx0..bx1 {
                    let ax = ((px as f32 + 0.5) - mid_x).abs();
                    let sd_outer = sd_rounded_box(ax, ay, outer_hx, outer_hy, r);
                    let cov_outer = (0.5 - sd_outer).clamp(0.0, 1.0);
                    if cov_outer <= 0.0 {
                        continue;
                    }
                    let cov_inner = if has_inner {
                        let sd_inner = sd_rounded_box(ax, ay, inner_hx, inner_hy, inner_r);
                        (0.5 - sd_inner).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let cov = (cov_outer - cov_inner).clamp(0.0, 1.0);
                    if cov > 0.0 {
                        let eff_a = (ca as f32 * cov + 0.5) as u8;
                        if eff_a > 0 {
                            let di = dst_row + px as usize;
                            self.pixels[di] = blend_over(self.pixels[di], cr, cg, cb, eff_a);
                        }
                    }
                }
            }
        }
    }

    /// Draw a 4-sided box border (`widths` / `colors` / `styles` in `[top, right, bottom, left]` order).
    #[allow(clippy::too_many_arguments)]
    pub fn draw_border(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        widths: [f32; 4],
        colors: [[u8; 4]; 4],
        styles: [StrokeStyle; 4],
        clip: ClipRect,
    ) {
        if w <= 0.0 || h <= 0.0 || clip.is_empty() {
            return;
        }
        let [wt, wr, wb, wl] = widths;
        let [ct, cr, cb, cl] = colors;
        let [st, sr, sb, sl] = styles;

        // Top
        if wt > 0.0 && st != StrokeStyle::None && ct[3] > 0 {
            self.draw_horizontal_stroke(x, y, w, wt, ct, st, clip);
        }
        // Bottom
        if wb > 0.0 && sb != StrokeStyle::None && cb[3] > 0 {
            self.draw_horizontal_stroke(x, y + h - wb, w, wb, cb, sb, clip);
        }
        // Left
        if wl > 0.0 && sl != StrokeStyle::None && cl[3] > 0 {
            self.draw_vertical_stroke(x, y, wl, h, cl, sl, clip);
        }
        // Right
        if wr > 0.0 && sr != StrokeStyle::None && cr[3] > 0 {
            self.draw_vertical_stroke(x + w - wr, y, wr, h, cr, sr, clip);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_horizontal_stroke(
        &mut self,
        x: f32,
        y: f32,
        len: f32,
        thickness: f32,
        color: [u8; 4],
        style: StrokeStyle,
        clip: ClipRect,
    ) {
        match style {
            StrokeStyle::None => {}
            StrokeStyle::Solid => self.fill_rect(x, y, len, thickness, color, clip),
            StrokeStyle::Double => {
                if thickness < 3.0 {
                    self.fill_rect(x, y, len, thickness, color, clip);
                } else {
                    let stripe = (thickness / 3.0).floor().max(1.0);
                    self.fill_rect(x, y, len, stripe, color, clip);
                    self.fill_rect(x, y + thickness - stripe, len, stripe, color, clip);
                }
            }
            StrokeStyle::Dashed => {
                let dash = (thickness * 3.0).max(4.0);
                let gap = (thickness * 2.0).max(3.0);
                let mut cx = x;
                let end = x + len;
                while cx < end {
                    let seg = dash.min(end - cx);
                    self.fill_rect(cx, y, seg, thickness, color, clip);
                    cx += dash + gap;
                }
            }
            StrokeStyle::Dotted => {
                // Place dots on whole device pixels: a 1px dot at a fractional x would cover two
                // pixels and, at a 2px step, render a dotted line as solid.
                let dot = thickness.max(1.0).round();
                let step = dot * 2.0;
                let mut cx = x.round();
                let end = (x + len).round();
                while cx < end {
                    let seg = dot.min(end - cx);
                    self.fill_rect(cx, y, seg, thickness, color, clip);
                    cx += step;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_vertical_stroke(
        &mut self,
        x: f32,
        y: f32,
        thickness: f32,
        len: f32,
        color: [u8; 4],
        style: StrokeStyle,
        clip: ClipRect,
    ) {
        match style {
            StrokeStyle::None => {}
            StrokeStyle::Solid => self.fill_rect(x, y, thickness, len, color, clip),
            StrokeStyle::Double => {
                if thickness < 3.0 {
                    self.fill_rect(x, y, thickness, len, color, clip);
                } else {
                    let stripe = (thickness / 3.0).floor().max(1.0);
                    self.fill_rect(x, y, stripe, len, color, clip);
                    self.fill_rect(x + thickness - stripe, y, stripe, len, color, clip);
                }
            }
            StrokeStyle::Dashed => {
                let dash = (thickness * 3.0).max(4.0);
                let gap = (thickness * 2.0).max(3.0);
                let mut cy = y;
                let end = y + len;
                while cy < end {
                    let seg = dash.min(end - cy);
                    self.fill_rect(x, cy, thickness, seg, color, clip);
                    cy += dash + gap;
                }
            }
            StrokeStyle::Dotted => {
                // Whole-pixel dot placement (see `draw_horizontal_stroke`).
                let dot = thickness.max(1.0).round();
                let step = dot * 2.0;
                let mut cy = y.round();
                let end = (y + len).round();
                while cy < end {
                    let seg = dot.min(end - cy);
                    self.fill_rect(x, cy, thickness, seg, color, clip);
                    cy += step;
                }
            }
        }
    }

    /// Draw a line from `(x0, y0)` to `(x1, y1)` with `thickness` pixels.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_line(
        &mut self,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        thickness: f32,
        rgba: [u8; 4],
        clip: ClipRect,
    ) {
        if rgba[3] == 0 || thickness <= 0.0 || clip.is_empty() {
            return;
        }
        let dx = x1 - x0;
        let dy = y1 - y0;
        if dy.abs() < 0.01 {
            let lx = x0.min(x1);
            let lw = dx.abs();
            self.fill_rect(lx, y0 - thickness * 0.5, lw, thickness, rgba, clip);
            return;
        }
        if dx.abs() < 0.01 {
            let ly = y0.min(y1);
            let lh = dy.abs();
            self.fill_rect(x0 - thickness * 0.5, ly, thickness, lh, rgba, clip);
            return;
        }
        let steps = dx.abs().max(dy.abs()).ceil().max(1.0) as i32;
        let half = thickness * 0.5;
        for i in 0..=steps {
            let t = i as f32 / steps as f32;
            let px = x0 + dx * t;
            let py = y0 + dy * t;
            self.fill_rect(px - half, py - half, thickness, thickness, rgba, clip);
        }
    }

    /// Blit an RGBA8 image into `[dst_x, dst_y, dst_w, dst_h]` with clipping and
    /// bilinear scaling (or 1:1 copy when dimensions match).
    #[allow(clippy::too_many_arguments)]
    pub fn blit_rgba(
        &mut self,
        dst_x: f32,
        dst_y: f32,
        dst_w: f32,
        dst_h: f32,
        src_w: u32,
        src_h: u32,
        src_rgba: &[u8],
        clip: ClipRect,
    ) {
        if src_w == 0 || src_h == 0 || dst_w <= 0.0 || dst_h <= 0.0 || clip.is_empty() {
            return;
        }
        let expected_len = (src_w as usize).saturating_mul(src_h as usize).saturating_mul(4);
        if src_rgba.len() < expected_len {
            return;
        }

        let rx0 = dst_x.round() as i32;
        let ry0 = dst_y.round() as i32;
        let mut rx1 = (dst_x + dst_w).round() as i32;
        let mut ry1 = (dst_y + dst_h).round() as i32;
        if rx1 == rx0 && dst_w > 0.0 {
            rx1 = rx0 + 1;
        }
        if ry1 == ry0 && dst_h > 0.0 {
            ry1 = ry0 + 1;
        }
        let x0 = rx0.max(clip.x0).max(0);
        let y0 = ry0.max(clip.y0).max(0);
        let x1 = rx1.min(clip.x1).min(self.width as i32);
        let y1 = ry1.min(clip.y1).min(self.height as i32);

        if x0 >= x1 || y0 >= y1 {
            return;
        }

        let stride = self.width as usize;
        let sw = src_w as usize;
        let sh = src_h as usize;

        let is_1to1_size =
            (dst_w - src_w as f32).abs() < 0.01 && (dst_h - src_h as f32).abs() < 0.01;

        if is_1to1_size {
            let ox = dst_x.round() as i32;
            let oy = dst_y.round() as i32;
            let x0 = ox.max(clip.x0).max(0);
            let y0 = oy.max(clip.y0).max(0);
            let x1 = (ox + sw as i32).min(clip.x1).min(self.width as i32);
            let y1 = (oy + sh as i32).min(clip.y1).min(self.height as i32);
            if x0 >= x1 || y0 >= y1 {
                return;
            }
            let sx_start = (x0 - ox) as usize;
            let count = (x1 - x0) as usize;
            for py in y0..y1 {
                let sy = (py - oy) as usize;
                let dst_start = (py as usize) * stride + x0 as usize;
                let src_start = (sy * sw + sx_start) * 4;
                let dst_slice = &mut self.pixels[dst_start..dst_start + count];
                let src_slice = &src_rgba[src_start..src_start + count * 4];
                for (dst_px, s) in dst_slice.iter_mut().zip(src_slice.chunks_exact(4)) {
                    let a = s[3];
                    if a == 255 {
                        *dst_px = pack_rgb(s[0], s[1], s[2]);
                    } else if a != 0 {
                        *dst_px = blend_over(*dst_px, s[0], s[1], s[2], a);
                    }
                }
            }
            return;
        }

        // Fixed-point bilinear scaling for smooth downscaling/upscaling.
        let scale_x = src_w as f32 / dst_w;
        let scale_y = src_h as f32 / dst_h;
        let max_sx = (sw - 1) as f32;
        let max_sy = (sh - 1) as f32;

        // Precompute horizontal sample offsets (byte offsets into row) and 8-bit weights.
        let count = (x1 - x0) as usize;
        let mut x_samples: Vec<(usize, usize, u32)> = Vec::with_capacity(count);
        for px in x0..x1 {
            let fx = ((px as f32 + 0.5 - dst_x) * scale_x - 0.5).clamp(0.0, max_sx);
            let sx0 = fx.floor() as usize;
            let sx1 = (sx0 + 1).min(sw - 1);
            let tx_fp = ((fx - sx0 as f32) * 256.0).round() as u32;
            x_samples.push((sx0 * 4, sx1 * 4, tx_fp.min(256)));
        }

        for py in y0..y1 {
            let fy = ((py as f32 + 0.5 - dst_y) * scale_y - 0.5).clamp(0.0, max_sy);
            let sy0 = fy.floor() as usize;
            let sy1 = (sy0 + 1).min(sh - 1);
            let ty_fp = (((fy - sy0 as f32) * 256.0).round() as u32).min(256);
            let ity_fp = 256 - ty_fp;

            let dst_start = (py as usize) * stride + x0 as usize;
            let dst_slice = &mut self.pixels[dst_start..dst_start + count];
            let row0 = &src_rgba[sy0 * sw * 4..(sy0 + 1) * sw * 4];
            let row1 = &src_rgba[sy1 * sw * 4..(sy1 + 1) * sw * 4];

            for (dst_px, &(i0, i1, tx_fp)) in dst_slice.iter_mut().zip(x_samples.iter()) {
                let itx_fp = 256 - tx_fp;
                let w00 = itx_fp * ity_fp;
                let w10 = tx_fp * ity_fp;
                let w01 = itx_fp * ty_fp;
                let w11 = tx_fp * ty_fp;

                let a = ((row0[i0 + 3] as u32 * w00
                    + row0[i1 + 3] as u32 * w10
                    + row1[i0 + 3] as u32 * w01
                    + row1[i1 + 3] as u32 * w11
                    + 32768)
                    >> 16) as u8;
                if a == 0 {
                    continue;
                }
                let r = ((row0[i0] as u32 * w00
                    + row0[i1] as u32 * w10
                    + row1[i0] as u32 * w01
                    + row1[i1] as u32 * w11
                    + 32768)
                    >> 16) as u8;
                let g = ((row0[i0 + 1] as u32 * w00
                    + row0[i1 + 1] as u32 * w10
                    + row1[i0 + 1] as u32 * w01
                    + row1[i1 + 1] as u32 * w11
                    + 32768)
                    >> 16) as u8;
                let b = ((row0[i0 + 2] as u32 * w00
                    + row0[i1 + 2] as u32 * w10
                    + row1[i0 + 2] as u32 * w01
                    + row1[i1 + 2] as u32 * w11
                    + 32768)
                    >> 16) as u8;

                if a == 255 {
                    *dst_px = pack_rgb(r, g, b);
                } else {
                    *dst_px = blend_over(*dst_px, r, g, b, a);
                }
            }
        }
    }
}

/// CSS `border-radius` overlap rule: if adjacent radii along any side exceed that side's length,
/// all radii are scaled by the same factor so the largest fits. Input and output: `[tl, tr, br, bl]`.
pub fn normalize_radii(radii: [f32; 4], w: f32, h: f32) -> [f32; 4] {
    let r = radii.map(|v| v.max(0.0));
    let ratio = |len: f32, sum: f32| if sum > 0.0 { len / sum } else { f32::INFINITY };
    let f = ratio(w, r[0] + r[1])
        .min(ratio(h, r[1] + r[2]))
        .min(ratio(w, r[2] + r[3]))
        .min(ratio(h, r[3] + r[0]))
        .min(1.0);
    r.map(|v| v * f)
}

/// Signed distance to a rounded box whose corner radius depends on the quadrant of `(ax, ay)`
/// relative to the center. `radii` is `[tl, tr, br, bl]`; `ax`/`ay` may have any sign.
#[inline]
fn sd_rounded_corners(ax: f32, ay: f32, hx: f32, hy: f32, radii: [f32; 4]) -> f32 {
    let r = match (ax >= 0.0, ay >= 0.0) {
        (false, false) => radii[0],
        (true, false) => radii[1],
        (true, true) => radii[2],
        (false, true) => radii[3],
    };
    sd_rounded_box(ax.abs(), ay.abs(), hx, hy, r)
}

/// Exact signed distance from `(ax, ay)` (non-negative offsets from box center) to a rounded box
/// with half-extents `(hx, hy)` and corner radius `r`. Negative inside, positive outside.
#[inline]
fn sd_rounded_box(ax: f32, ay: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = ax - (hx - r);
    let qy = ay - (hy - r);
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

/// Saved backdrop region for anti-aliased rounded-rect overflow clipping.
pub struct RoundedClipLayer {
    pub rect: [f32; 4],
    /// Per-corner radii `[tl, tr, br, bl]`.
    pub radius: [f32; 4],
    pub bounds: ClipRect,
    norm_radii: [f32; 4],
    edge_x0: i32,
    edge_x1: i32,
    edge_y0: i32,
    edge_y1: i32,
    skip_x0: i32,
    skip_x1: i32,
    skip_y0: i32,
    skip_y1: i32,
    saved: Vec<u32>,
}

impl RoundedClipLayer {
    #[inline]
    fn row_x_ranges(&self, py: i32) -> [(i32, i32); 2] {
        let bx0 = self.bounds.x0;
        let bx1 = self.bounds.x1;
        if py >= self.edge_y0 && py < self.edge_y1 {
            let (sx0, sx1) = if py >= self.skip_y0 && py < self.skip_y1 {
                (self.edge_x0, self.edge_x1)
            } else {
                (self.skip_x0, self.skip_x1)
            };
            if sx0 < sx1 {
                let left_end = sx0.clamp(bx0, bx1);
                let right_start = sx1.clamp(bx0, bx1);
                if left_end < right_start {
                    return [(bx0, left_end), (right_start, bx1)];
                }
            }
        }
        [(bx0, bx1), (bx1, bx1)]
    }

    /// Snapshot only the boundary/corner framebuffer pixels inside `bounds` that can be masked.
    pub fn begin(fb: &Framebuffer, rect: [f32; 4], radius: [f32; 4], clip: ClipRect) -> Self {
        let bounds = ClipRect::new(
            rect[0].floor() as i32,
            rect[1].floor() as i32,
            (rect[0] + rect[2]).ceil() as i32,
            (rect[1] + rect[3]).ceil() as i32,
        )
        .intersect(clip)
        .intersect(fb.full_clip());

        let norm_radii = normalize_radii(radius, rect[2].max(0.0), rect[3].max(0.0));
        let max_top = norm_radii[0].max(norm_radii[1]);
        let max_bot = norm_radii[2].max(norm_radii[3]);
        let max_left = norm_radii[0].max(norm_radii[3]);
        let max_right = norm_radii[1].max(norm_radii[2]);

        let mut layer = Self {
            rect,
            radius,
            bounds,
            norm_radii,
            edge_x0: (rect[0] + 1.0).ceil() as i32,
            edge_x1: (rect[0] + rect[2] - 1.0).floor() as i32,
            edge_y0: (rect[1] + 1.0).ceil() as i32,
            edge_y1: (rect[1] + rect[3] - 1.0).floor() as i32,
            skip_x0: (rect[0] + max_left + 1.0).ceil() as i32,
            skip_x1: (rect[0] + rect[2] - max_right - 1.0).floor() as i32,
            skip_y0: (rect[1] + max_top + 1.0).ceil() as i32,
            skip_y1: (rect[1] + rect[3] - max_bot - 1.0).floor() as i32,
            saved: Vec::new(),
        };

        if !bounds.is_empty() && norm_radii.iter().any(|&r| r > 0.5) {
            let stride = fb.width as usize;
            for py in bounds.y0..bounds.y1 {
                let row = (py as usize) * stride;
                for (rx0, rx1) in layer.row_x_ranges(py) {
                    if rx0 < rx1 {
                        layer
                            .saved
                            .extend_from_slice(&fb.pixels[row + rx0 as usize..row + rx1 as usize]);
                    }
                }
            }
        }
        layer
    }

    /// Mask the drawn content against the rounded rectangle and composite over the saved backdrop.
    pub fn finish(self, fb: &mut Framebuffer) {
        if self.bounds.is_empty() || self.rect[2] <= 0.0 || self.rect[3] <= 0.0 {
            return;
        }
        let radii = self.norm_radii;
        if radii.iter().all(|&r| r <= 0.5) {
            return;
        }
        let hx = self.rect[2] * 0.5;
        let hy = self.rect[3] * 0.5;
        let mid_x = self.rect[0] + hx;
        let mid_y = self.rect[1] + hy;
        let stride = fb.width as usize;
        let mut si = 0usize;

        for py in self.bounds.y0..self.bounds.y1 {
            let ay = (py as f32 + 0.5) - mid_y;
            let dst_row = (py as usize) * stride;
            for (rx0, rx1) in self.row_x_ranges(py) {
                for px in rx0..rx1 {
                    let ax = (px as f32 + 0.5) - mid_x;
                    let sd = sd_rounded_corners(ax, ay, hx, hy, radii);
                    let cov = (0.5 - sd).clamp(0.0, 1.0);
                    if cov < 1.0 {
                        let di = dst_row + px as usize;
                        let bg = self.saved[si];
                        if cov <= 0.0 {
                            fb.pixels[di] = bg;
                        } else {
                            let fg = fb.pixels[di];
                            let fr = ((fg >> 16) & 0xFF) as u8;
                            let fg_g = ((fg >> 8) & 0xFF) as u8;
                            let fb_b = (fg & 0xFF) as u8;
                            let fa = (cov * 255.0 + 0.5) as u8;
                            fb.pixels[di] = blend_over(bg, fr, fg_g, fb_b, fa);
                        }
                    }
                    si += 1;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounded_clip_layer_masks_corners() {
        let mut fb = Framebuffer::new(20, 20, [255, 255, 255, 255]);
        let clip = fb.full_clip();
        let layer = RoundedClipLayer::begin(&fb, [0.0, 0.0, 20.0, 20.0], [10.0; 4], clip);
        fb.fill_rect(0.0, 0.0, 20.0, 20.0, [0, 0, 255, 255], clip);
        layer.finish(&mut fb);
        // Corner (0, 0) should be restored to white; center (10, 10) should be blue.
        assert_eq!(fb.pixels[0], pack_rgb(255, 255, 255));
        assert_eq!(fb.pixels[10 * 20 + 10], pack_rgb(0, 0, 255));
    }
}
