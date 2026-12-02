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

/// Separable box blur of radius `r` over `rect = [x0, y0, x1, y1]` (edges clamp to the rect).
/// Uses sliding-window sums, so cost is independent of `r`; results equal a direct
/// per-pixel average (`sum / count` in integer arithmetic).
fn box_blur_region(fb: &mut Framebuffer, rect: [i32; 4], r: i32) {
    let [x0, y0, x1, y1] = rect;
    let (rw, rh) = ((x1 - x0) as usize, (y1 - y0) as usize);
    let stride = fb.width as usize;
    let channels = |p: u32| [(p >> 16) & 0xFF, (p >> 8) & 0xFF, p & 0xFF];
    let average = |sum: [u32; 3], count: u32| {
        pack_rgb((sum[0] / count) as u8, (sum[1] / count) as u8, (sum[2] / count) as u8)
    };

    // Horizontal pass: fb -> temp.
    let mut temp = vec![0u32; rw * rh];
    for py in y0..y1 {
        let row = &fb.pixels[(py as usize) * stride + x0 as usize..][..rw];
        let out = &mut temp[((py - y0) as usize) * rw..][..rw];
        let mut sum = [0u32; 3];
        // Window for column 0 is [0, min(r, rw-1)].
        for p in &row[..(r as usize).min(rw - 1) + 1] {
            let c = channels(*p);
            (sum[0], sum[1], sum[2]) = (sum[0] + c[0], sum[1] + c[1], sum[2] + c[2]);
        }
        for (i, o) in out.iter_mut().enumerate() {
            let (lo, hi) = ((i as i32 - r).max(0), (i as i32 + r).min(rw as i32 - 1));
            *o = average(sum, (hi - lo + 1) as u32);
            // Slide to column i + 1.
            if i as i32 + r + 1 <= rw as i32 - 1 {
                let c = channels(row[i + r as usize + 1]);
                (sum[0], sum[1], sum[2]) = (sum[0] + c[0], sum[1] + c[1], sum[2] + c[2]);
            }
            if i as i32 - r >= 0 {
                let c = channels(row[i - r as usize]);
                (sum[0], sum[1], sum[2]) = (sum[0] - c[0], sum[1] - c[1], sum[2] - c[2]);
            }
        }
    }

    // Vertical pass: temp -> fb, one running sum per column.
    let mut sums = vec![[0u32; 3]; rw];
    for ky in 0..(r as usize).min(rh - 1) + 1 {
        for (col, s) in sums.iter_mut().enumerate() {
            let c = channels(temp[ky * rw + col]);
            (s[0], s[1], s[2]) = (s[0] + c[0], s[1] + c[1], s[2] + c[2]);
        }
    }
    for i in 0..rh {
        let (lo, hi) = ((i as i32 - r).max(0), (i as i32 + r).min(rh as i32 - 1));
        let count = (hi - lo + 1) as u32;
        let dst = &mut fb.pixels[((y0 as usize) + i) * stride + x0 as usize..][..rw];
        for (d, s) in dst.iter_mut().zip(&sums) {
            *d = average(*s, count);
        }
        if i as i32 + r + 1 <= rh as i32 - 1 {
            let add = (i + r as usize + 1) * rw;
            for (col, s) in sums.iter_mut().enumerate() {
                let c = channels(temp[add + col]);
                (s[0], s[1], s[2]) = (s[0] + c[0], s[1] + c[1], s[2] + c[2]);
            }
        }
        if i as i32 - r >= 0 {
            let sub = (i - r as usize) * rw;
            for (col, s) in sums.iter_mut().enumerate() {
                let c = channels(temp[sub + col]);
                (s[0], s[1], s[2]) = (s[0] - c[0], s[1] - c[1], s[2] - c[2]);
            }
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
                box_blur_region(fb, [x0, y0, x1, y1], r);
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

    /// Direct O(r) reference implementation the sliding-window blur must match exactly.
    fn naive_blur(fb: &mut Framebuffer, [x0, y0, x1, y1]: [i32; 4], r: i32) {
        let stride = fb.width as usize;
        let (rw, rh) = ((x1 - x0) as usize, (y1 - y0) as usize);
        let mut temp = vec![0u32; rw * rh];
        let avg = |v: Vec<u32>| {
            let n = v.len() as u32;
            let s = v.iter().fold([0u32; 3], |a, p| {
                [a[0] + ((p >> 16) & 0xFF), a[1] + ((p >> 8) & 0xFF), a[2] + (p & 0xFF)]
            });
            pack_rgb((s[0] / n) as u8, (s[1] / n) as u8, (s[2] / n) as u8)
        };
        for py in y0..y1 {
            for px in x0..x1 {
                let v = ((px - r).max(x0)..=(px + r).min(x1 - 1))
                    .map(|kx| fb.pixels[(py as usize) * stride + kx as usize])
                    .collect();
                temp[((py - y0) as usize) * rw + (px - x0) as usize] = avg(v);
            }
        }
        for py in y0..y1 {
            for px in x0..x1 {
                let v = ((py - r).max(y0)..=(py + r).min(y1 - 1))
                    .map(|ky| temp[((ky - y0) as usize) * rw + (px - x0) as usize])
                    .collect();
                fb.pixels[(py as usize) * stride + px as usize] = avg(v);
            }
        }
    }

    #[test]
    fn sliding_box_blur_matches_direct_average_exactly() {
        for (w, h, r) in [(37u32, 29u32, 5), (8, 8, 12), (1, 9, 3), (20, 1, 32), (64, 48, 12)] {
            let mut a = Framebuffer::new(w + 6, h + 4, [0, 0, 0, 255]);
            let mut seed = 0x1234_5678u32;
            for p in a.pixels.iter_mut() {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                *p = seed & 0x00FF_FFFF;
            }
            let mut b = a.clone();
            let rect = [3, 2, 3 + w as i32, 2 + h as i32];
            box_blur_region(&mut a, rect, r);
            naive_blur(&mut b, rect, r);
            assert_eq!(a.pixels, b.pixels, "w={w} h={h} r={r}");
        }
    }

    /// `cargo test -p paint --release -- --ignored --nocapture blur_bench`
    #[test]
    #[ignore]
    fn blur_bench() {
        let (w, h) = (320u32, 240u32);
        let mut base = Framebuffer::new(w, h, [0, 0, 0, 255]);
        for (i, p) in base.pixels.iter_mut().enumerate() {
            *p = (i as u32).wrapping_mul(2654435761) & 0x00FF_FFFF;
        }
        for r in [4, 12, 32] {
            let time = |f: &dyn Fn(&mut Framebuffer)| {
                let mut fb = base.clone();
                let t0 = std::time::Instant::now();
                for _ in 0..20 {
                    f(&mut fb);
                }
                t0.elapsed().as_secs_f64() * 1000.0 / 20.0
            };
            let rect = [0, 0, w as i32, h as i32];
            let naive = time(&|fb| naive_blur(fb, rect, r));
            let sliding = time(&|fb| box_blur_region(fb, rect, r));
            println!("blur {w}x{h} r={r}: naive {naive:.2} ms, sliding {sliding:.2} ms ({:.1}x)", naive / sliding);
        }
    }
}
