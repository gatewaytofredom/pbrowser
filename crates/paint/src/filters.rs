//! CSS compositing and filter effects (`backdrop-filter`, `mix-blend-mode`, `isolation`).

use crate::framebuffer::{ClipRect, Framebuffer, pack_rgb};

/// CSS `<blend-mode>` values for `mix-blend-mode` and `background-blend-mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BlendMode {
    #[default]
    Normal,
    Multiply,
    Screen,
    Overlay,
    Darken,
    Lighten,
    ColorDodge,
    ColorBurn,
    HardLight,
    SoftLight,
    Difference,
    Exclusion,
    Hue,
    Saturation,
    Color,
    Luminosity,
}

impl BlendMode {
    /// Parse a CSS `<blend-mode>` keyword.
    pub fn from_css(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "normal" => Some(Self::Normal),
            "multiply" => Some(Self::Multiply),
            "screen" => Some(Self::Screen),
            "overlay" => Some(Self::Overlay),
            "darken" => Some(Self::Darken),
            "lighten" => Some(Self::Lighten),
            "color-dodge" => Some(Self::ColorDodge),
            "color-burn" => Some(Self::ColorBurn),
            "hard-light" => Some(Self::HardLight),
            "soft-light" => Some(Self::SoftLight),
            "difference" => Some(Self::Difference),
            "exclusion" => Some(Self::Exclusion),
            "hue" => Some(Self::Hue),
            "saturation" => Some(Self::Saturation),
            "color" => Some(Self::Color),
            "luminosity" => Some(Self::Luminosity),
            _ => None,
        }
    }
}

/// CSS `isolation` property.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Isolation {
    #[default]
    Auto,
    Isolate,
}

impl Isolation {
    /// Parse a CSS `isolation` keyword.
    pub fn from_css(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "isolate" => Some(Self::Isolate),
            _ => None,
        }
    }
}

/// Basic CSS `backdrop-filter` / `filter` operations.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BackdropFilter {
    Blur(f32),
    Brightness(f32),
    Contrast(f32),
    Grayscale(f32),
    Invert(f32),
    Opacity(f32),
    Saturate(f32),
    Sepia(f32),
}

fn lum(c: [f32; 3]) -> f32 {
    0.3 * c[0] + 0.59 * c[1] + 0.11 * c[2]
}

fn clip_color(mut c: [f32; 3]) -> [f32; 3] {
    let l = lum(c);
    let n = c[0].min(c[1]).min(c[2]);
    let x = c[0].max(c[1]).max(c[2]);
    if n < 0.0 && l > n {
        for v in &mut c {
            *v = l + ((*v - l) * l) / (l - n);
        }
    }
    if x > 1.0 && x > l {
        for v in &mut c {
            *v = l + ((*v - l) * (1.0 - l)) / (x - l);
        }
    }
    c
}

fn set_lum(c: [f32; 3], l: f32) -> [f32; 3] {
    let d = l - lum(c);
    clip_color([c[0] + d, c[1] + d, c[2] + d])
}

fn sat(c: [f32; 3]) -> f32 {
    c[0].max(c[1]).max(c[2]) - c[0].min(c[1]).min(c[2])
}

fn set_sat(mut c: [f32; 3], s: f32) -> [f32; 3] {
    let mut idx = [0usize, 1, 2];
    idx.sort_by(|&a, &b| c[a].total_cmp(&c[b]));
    let (min_i, mid_i, max_i) = (idx[0], idx[1], idx[2]);
    if c[max_i] > c[min_i] {
        c[mid_i] = ((c[mid_i] - c[min_i]) * s) / (c[max_i] - c[min_i]);
        c[max_i] = s;
    } else {
        c[mid_i] = 0.0;
        c[max_i] = 0.0;
    }
    c[min_i] = 0.0;
    c
}

fn blend_separable(mode: BlendMode, b: f32, s: f32) -> f32 {
    match mode {
        BlendMode::Normal => s,
        BlendMode::Multiply => b * s,
        BlendMode::Screen => b + s - b * s,
        BlendMode::Overlay => {
            if b <= 0.5 {
                2.0 * b * s
            } else {
                1.0 - 2.0 * (1.0 - b) * (1.0 - s)
            }
        }
        BlendMode::Darken => b.min(s),
        BlendMode::Lighten => b.max(s),
        BlendMode::ColorDodge => {
            if b == 0.0 {
                0.0
            } else if s >= 1.0 {
                1.0
            } else {
                (b / (1.0 - s)).min(1.0)
            }
        }
        BlendMode::ColorBurn => {
            if b >= 1.0 {
                1.0
            } else if s == 0.0 {
                0.0
            } else {
                1.0 - ((1.0 - b) / s).min(1.0)
            }
        }
        BlendMode::HardLight => {
            if s <= 0.5 {
                2.0 * b * s
            } else {
                1.0 - 2.0 * (1.0 - b) * (1.0 - s)
            }
        }
        BlendMode::SoftLight => {
            if s <= 0.5 {
                b - (1.0 - 2.0 * s) * b * (1.0 - b)
            } else {
                let d = if b <= 0.25 {
                    ((16.0 * b - 12.0) * b + 4.0) * b
                } else {
                    b.sqrt()
                };
                b + (2.0 * s - 1.0) * (d - b)
            }
        }
        BlendMode::Difference => (b - s).abs(),
        BlendMode::Exclusion => b + s - 2.0 * b * s,
        BlendMode::Hue | BlendMode::Saturation | BlendMode::Color | BlendMode::Luminosity => s,
    }
}

/// Blend normalized RGB `[0.0..=1.0]` backdrop and source colors using `mode`.
pub fn blend_rgb(mode: BlendMode, b: [f32; 3], s: [f32; 3]) -> [f32; 3] {
    match mode {
        BlendMode::Hue => set_lum(set_sat(s, sat(b)), lum(b)),
        BlendMode::Saturation => set_lum(set_sat(b, sat(s)), lum(b)),
        BlendMode::Color => set_lum(s, lum(b)),
        BlendMode::Luminosity => set_lum(b, lum(s)),
        _ => [
            blend_separable(mode, b[0], s[0]),
            blend_separable(mode, b[1], s[1]),
            blend_separable(mode, b[2], s[2]),
        ],
    }
}

/// Composite a single RGBA8 `src` pixel over `dst` using `mode`.
pub fn composite_pixel(mode: BlendMode, dst: [u8; 4], src: [u8; 4]) -> [u8; 4] {
    let sa = src[3] as f32 / 255.0;
    if sa <= 0.0 {
        return dst;
    }
    let da = dst[3] as f32 / 255.0;
    let b = [
        dst[0] as f32 / 255.0,
        dst[1] as f32 / 255.0,
        dst[2] as f32 / 255.0,
    ];
    let s = [
        src[0] as f32 / 255.0,
        src[1] as f32 / 255.0,
        src[2] as f32 / 255.0,
    ];
    let blended = blend_rgb(mode, b, s);

    let out_a = sa + da * (1.0 - sa);
    if out_a <= 0.0 {
        return [0, 0, 0, 0];
    }
    let mut out = [0u8; 4];
    for i in 0..3 {
        let cs = (1.0 - da) * s[i] + da * blended[i];
        let premul = sa * cs + (1.0 - sa) * da * b[i];
        let unpremul = (premul / out_a).clamp(0.0, 1.0);
        out[i] = (unpremul * 255.0 + 0.5) as u8;
    }
    out[3] = (out_a.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
    out
}

/// Blend an RGBA8 `src` buffer onto `dst` using `mode`.
pub fn blend_buffer(dst: &mut [u8], src: &[u8], mode: BlendMode) {
    let len = dst.len().min(src.len()) & !3;
    for i in (0..len).step_by(4) {
        let d = [dst[i], dst[i + 1], dst[i + 2], dst[i + 3]];
        let s = [src[i], src[i + 1], src[i + 2], src[i + 3]];
        let out = composite_pixel(mode, d, s);
        dst[i..i + 4].copy_from_slice(&out);
    }
}

/// Composite an isolated group framebuffer onto `dst_fb` at `(dst_x, dst_y)` with `mode`.
pub fn composite_isolated_group(
    dst_fb: &mut Framebuffer,
    group_fb: &Framebuffer,
    dst_x: i32,
    dst_y: i32,
    mode: BlendMode,
    clip: ClipRect,
) {
    let x0 = dst_x.max(clip.x0).max(0);
    let y0 = dst_y.max(clip.y0).max(0);
    let x1 = (dst_x + group_fb.width as i32)
        .min(clip.x1)
        .min(dst_fb.width as i32);
    let y1 = (dst_y + group_fb.height as i32)
        .min(clip.y1)
        .min(dst_fb.height as i32);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    let dw = dst_fb.width as usize;
    let gw = group_fb.width as usize;
    for py in y0..y1 {
        let gy = (py - dst_y) as usize;
        let dy = py as usize;
        for px in x0..x1 {
            let gx = (px - dst_x) as usize;
            let dx = px as usize;
            let sp = group_fb.pixels[gy * gw + gx];
            let sa = ((sp >> 24) & 0xFF) as u8;
            if sa == 0 {
                continue;
            }
            let dp = dst_fb.pixels[dy * dw + dx];
            let dst_rgba = [
                ((dp >> 16) & 0xFF) as u8,
                ((dp >> 8) & 0xFF) as u8,
                (dp & 0xFF) as u8,
                ((dp >> 24) & 0xFF) as u8,
            ];
            let src_rgba = [
                ((sp >> 16) & 0xFF) as u8,
                ((sp >> 8) & 0xFF) as u8,
                (sp & 0xFF) as u8,
                sa,
            ];
            let out = composite_pixel(mode, dst_rgba, src_rgba);
            dst_fb.pixels[dy * dw + dx] = pack_rgb(out[0], out[1], out[2]);
        }
    }
}

/// Apply `backdrop-filter` operations to the region `rect ∩ clip` of `fb`.
pub fn apply_backdrop_filters(
    fb: &mut Framebuffer,
    rect: [f32; 4],
    filters: &[BackdropFilter],
    clip: ClipRect,
) {
    if filters.is_empty() || rect[2] <= 0.0 || rect[3] <= 0.0 || clip.is_empty() {
        return;
    }
    let x0 = (rect[0].floor() as i32).max(clip.x0).max(0);
    let y0 = (rect[1].floor() as i32).max(clip.y0).max(0);
    let x1 = ((rect[0] + rect[2]).ceil() as i32)
        .min(clip.x1)
        .min(fb.width as i32);
    let y1 = ((rect[1] + rect[3]).ceil() as i32)
        .min(clip.y1)
        .min(fb.height as i32);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    let stride = fb.width as usize;
    for &filter in filters {
        match filter {
            BackdropFilter::Blur(radius) => {
                let r = radius.round().clamp(0.0, 32.0) as i32;
                if r <= 0 {
                    continue;
                }
                let rw = (x1 - x0) as usize;
                let rh = (y1 - y0) as usize;
                let mut temp = vec![0u32; rw * rh];
                // Horizontal box pass
                for py in y0..y1 {
                    let row = (py as usize) * stride;
                    let trow = ((py - y0) as usize) * rw;
                    for px in x0..x1 {
                        let kx0 = (px - r).max(x0);
                        let kx1 = (px + r).min(x1 - 1);
                        let count = (kx1 - kx0 + 1) as u32;
                        let (mut sr, mut sg, mut sb) = (0u32, 0u32, 0u32);
                        for kx in kx0..=kx1 {
                            let p = fb.pixels[row + kx as usize];
                            sr += (p >> 16) & 0xFF;
                            sg += (p >> 8) & 0xFF;
                            sb += p & 0xFF;
                        }
                        temp[trow + (px - x0) as usize] =
                            pack_rgb((sr / count) as u8, (sg / count) as u8, (sb / count) as u8);
                    }
                }
                // Vertical box pass
                for py in y0..y1 {
                    let row = (py as usize) * stride;
                    let ky0 = (py - r).max(y0);
                    let ky1 = (py + r).min(y1 - 1);
                    let count = (ky1 - ky0 + 1) as u32;
                    for px in x0..x1 {
                        let tx = (px - x0) as usize;
                        let (mut sr, mut sg, mut sb) = (0u32, 0u32, 0u32);
                        for ky in ky0..=ky1 {
                            let p = temp[((ky - y0) as usize) * rw + tx];
                            sr += (p >> 16) & 0xFF;
                            sg += (p >> 8) & 0xFF;
                            sb += p & 0xFF;
                        }
                        fb.pixels[row + px as usize] =
                            pack_rgb((sr / count) as u8, (sg / count) as u8, (sb / count) as u8);
                    }
                }
            }
            _ => {
                for py in y0..y1 {
                    let row = (py as usize) * stride;
                    for px in x0..x1 {
                        let p = fb.pixels[row + px as usize];
                        let mut r = ((p >> 16) & 0xFF) as f32 / 255.0;
                        let mut g = ((p >> 8) & 0xFF) as f32 / 255.0;
                        let mut b = (p & 0xFF) as f32 / 255.0;
                        match filter {
                            BackdropFilter::Brightness(k) => {
                                r *= k;
                                g *= k;
                                b *= k;
                            }
                            BackdropFilter::Contrast(k) => {
                                r = (r - 0.5) * k + 0.5;
                                g = (g - 0.5) * k + 0.5;
                                b = (b - 0.5) * k + 0.5;
                            }
                            BackdropFilter::Grayscale(amt) => {
                                let t = amt.clamp(0.0, 1.0);
                                let l = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                                r = r + (l - r) * t;
                                g = g + (l - g) * t;
                                b = b + (l - b) * t;
                            }
                            BackdropFilter::Invert(amt) => {
                                let t = amt.clamp(0.0, 1.0);
                                r = r + ((1.0 - r) - r) * t;
                                g = g + ((1.0 - g) - g) * t;
                                b = b + ((1.0 - b) - b) * t;
                            }
                            BackdropFilter::Opacity(amt) => {
                                let t = amt.clamp(0.0, 1.0);
                                r = 1.0 + (r - 1.0) * t;
                                g = 1.0 + (g - 1.0) * t;
                                b = 1.0 + (b - 1.0) * t;
                            }
                            BackdropFilter::Saturate(k) => {
                                let l = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                                r = l + (r - l) * k;
                                g = l + (g - l) * k;
                                b = l + (b - l) * k;
                            }
                            BackdropFilter::Sepia(amt) => {
                                let t = amt.clamp(0.0, 1.0);
                                let sr = (0.393 * r + 0.769 * g + 0.189 * b).min(1.0);
                                let sg = (0.349 * r + 0.686 * g + 0.168 * b).min(1.0);
                                let sb = (0.272 * r + 0.534 * g + 0.131 * b).min(1.0);
                                r = r + (sr - r) * t;
                                g = g + (sg - g) * t;
                                b = b + (sb - b) * t;
                            }
                            BackdropFilter::Blur(_) => {}
                        }
                        fb.pixels[row + px as usize] = pack_rgb(
                            (r.clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            (g.clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                            (b.clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blend_modes_multiply_screen_difference() {
        let dst = [128, 255, 0, 255];
        let src = [255, 128, 255, 255];
        let mul = composite_pixel(BlendMode::Multiply, dst, src);
        assert_eq!(mul, [128, 128, 0, 255]);

        let scr = composite_pixel(BlendMode::Screen, [0, 0, 0, 255], [100, 150, 200, 255]);
        assert_eq!(scr, [100, 150, 200, 255]);

        let diff = composite_pixel(
            BlendMode::Difference,
            [200, 100, 50, 255],
            [50, 100, 200, 255],
        );
        assert_eq!(diff, [150, 0, 150, 255]);
    }

    #[test]
    fn isolated_group_composites_onto_backdrop() {
        let mut dst = Framebuffer::new(8, 8, [255, 255, 255, 255]);
        let group = Framebuffer::new(4, 4, [255, 0, 0, 255]);
        let clip = dst.full_clip();
        composite_isolated_group(&mut dst, &group, 2, 2, BlendMode::Multiply, clip);
        assert_eq!(dst.pixels[0], pack_rgb(255, 255, 255));
        assert_eq!(dst.pixels[3 * 8 + 3], pack_rgb(255, 0, 0));
    }

    #[test]
    fn backdrop_filter_invert_and_blur() {
        let mut fb = Framebuffer::new(8, 8, [0, 0, 0, 255]);
        let clip = fb.full_clip();
        apply_backdrop_filters(&mut fb, [0.0, 0.0, 4.0, 4.0], &[BackdropFilter::Invert(1.0)], clip);
        assert_eq!(fb.pixels[0], pack_rgb(255, 255, 255));
        assert_eq!(fb.pixels[5 * 8 + 5], pack_rgb(0, 0, 0));

        apply_backdrop_filters(&mut fb, [0.0, 0.0, 8.0, 8.0], &[BackdropFilter::Blur(1.0)], clip);
        // Boundary pixel (3, 3) should be blurred between 255 and 0.
        let p = fb.pixels[3 * 8 + 3];
        let r = (p >> 16) & 0xFF;
        assert!(r > 0 && r < 255, "expected blurred value, got {r}");
    }
}
