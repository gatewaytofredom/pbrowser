//! CSS `background-image` (`url(...)`, `data:image/svg+xml`, `linear-gradient()`,
//! `radial-gradient()`), `background-size`, `background-position`, and `background-repeat`
//! software rasterizer.

use css::{
    BackgroundImage, BackgroundRepeat, BackgroundSize, BackgroundStyle, Color, CompactLength,
    GradientStop, LinearGradient, RadialGradient,
};

use crate::framebuffer::{ClipRect, Framebuffer, blend_over, pack_rgb};
use crate::rasterizer::ImageMap;
use crate::svg::{rasterize_svg, rasterize_svg_region};

/// Paints a resolved `BackgroundStyle` layer inside `rect = [x, y, w, h]`, clipped to `clip`.
pub fn paint_background_image(
    fb: &mut Framebuffer,
    rect: [f32; 4],
    bg: &BackgroundStyle,
    images: &ImageMap,
    clip: ClipRect,
) {
    let [bx, by, bw, bh] = rect;
    if bw <= 0.0 || bh <= 0.0 || clip.is_empty() {
        return;
    }
    let bx0 = bx.round() as i32;
    let by0 = by.round() as i32;
    let mut bx1 = (bx + bw).round() as i32;
    let mut by1 = (by + bh).round() as i32;
    if bx1 == bx0 && bw > 0.0 {
        bx1 = bx0 + 1;
    }
    if by1 == by0 && bh > 0.0 {
        by1 = by0 + 1;
    }
    let box_clip = ClipRect::new(bx0, by0, bx1, by1).intersect(clip);
    if box_clip.is_empty() {
        return;
    }
    // Positioning and sizing use the padding box (`background-origin: padding-box`); clipping
    // stays on the border box (`background-clip: border-box`).
    let [inset_t, inset_r, inset_b, inset_l] = bg.origin_inset;
    let (px, py) = (bx + inset_l, by + inset_t);
    let pw = (bw - inset_l - inset_r).max(0.0);
    let ph = (bh - inset_t - inset_b).max(0.0);
    if pw <= 0.0 || ph <= 0.0 {
        return;
    }

    match &bg.image {
        BackgroundImage::None => {}
        BackgroundImage::LinearGradient(grad) => {
            let (tw, th) = resolve_tile_size(pw, ph, None, bg.size);
            let (ox, oy) = resolve_position(pw, ph, tw, th, bg.position.x, bg.position.y);
            let tile_rect = [px + ox, py + oy, tw, th];
            for t in tile_placements(bg.repeat, [bx, by, bw, bh], [bx, by, bw, bh], tile_rect) {
                rasterize_linear_gradient(fb, t, grad, box_clip);
            }
        }
        BackgroundImage::RadialGradient(grad) => {
            let (tw, th) = resolve_tile_size(pw, ph, None, bg.size);
            let (ox, oy) = resolve_position(pw, ph, tw, th, bg.position.x, bg.position.y);
            let tile_rect = [px + ox, py + oy, tw, th];
            for t in tile_placements(bg.repeat, [bx, by, bw, bh], [bx, by, bw, bh], tile_rect) {
                rasterize_radial_gradient(fb, t, grad, box_clip);
            }
        }
        BackgroundImage::Url(url) => {
            // SVG backgrounds (data: URIs or fetched files) are re-rasterized from their markup at
            // the tile size, not from a raster made at the intrinsic size.
            let svg_src = decode_data_svg(url.as_ref())
                .or_else(|| images.get(url.as_ref()).and_then(|img| img.svg_source.clone()));
            if let Some(svg_xml) = svg_src {
                let intrinsic = crate::svg::svg_intrinsic_size(&svg_xml);
                if intrinsic.is_some_and(|(iw, ih)| iw <= 0.0 || ih <= 0.0) {
                    return;
                }
                let (mut tw, mut th) = resolve_tile_size(pw, ph, intrinsic, bg.size);
                let rep_x = matches!(bg.repeat, BackgroundRepeat::Repeat | BackgroundRepeat::RepeatX);
                let rep_y = matches!(bg.repeat, BackgroundRepeat::Repeat | BackgroundRepeat::RepeatY);
                if rep_x && tw <= 0.0 {
                    tw = 0.5;
                }
                if rep_y && th <= 0.0 {
                    th = 0.5;
                }
                if tw <= 0.0 || th <= 0.0 {
                    return;
                }
                let (ox, oy) = resolve_position(pw, ph, tw, th, bg.position.x, bg.position.y);
                if (tw > 1024.0 || th > 1024.0)
                    && ox <= 0.0
                    && oy <= 0.0
                    && ox + tw >= pw
                    && oy + th >= ph
                {
                    let cw = bw.ceil().clamp(1.0, 1024.0) as u32;
                    let ch = bh.ceil().clamp(1.0, 1024.0) as u32;
                    if let Some(img) =
                        rasterize_svg_region(&svg_xml, tw, th, -ox, -oy, cw, ch, [0, 0, 0, 255])
                    {
                        fb.blit_rgba(bx, by, bw, bh, img.width, img.height, &img.rgba, box_clip);
                    }
                    return;
                }
                let rw = tw.round().clamp(1.0, 1024.0) as u32;
                let rh = th.round().clamp(1.0, 1024.0) as u32;
                if let Some(img) = rasterize_svg(&svg_xml, rw, rh, [0, 0, 0, 255]) {
                    blit_repeated(
                        fb,
                        [bx, by, bw, bh],
                        [px + ox, py + oy, tw, th],
                        [bx, by, bw, bh],
                        bg.repeat,
                        img.width,
                        img.height,
                        &img.rgba,
                        box_clip,
                    );
                }
            } else if let Some(img) = images.get(url.as_ref()) {
                let (tw, th) = resolve_tile_size(
                    bw,
                    bh,
                    Some((img.width as f32, img.height as f32)),
                    bg.size,
                );
                if tw <= 0.0 || th <= 0.0 {
                    return;
                }
                let (ox, oy) = resolve_position(pw, ph, tw, th, bg.position.x, bg.position.y);
                blit_repeated(
                    fb,
                    [bx, by, bw, bh],
                    [px + ox, py + oy, tw, th],
                    [bx, by, bw, bh],
                    bg.repeat,
                    img.width,
                    img.height,
                    &img.rgba,
                    box_clip,
                );
            }
        }
    }
}

/// Resolves `background-size` given box dimensions and optional intrinsic image dimensions.
pub fn resolve_tile_size(
    box_w: f32,
    box_h: f32,
    intrinsic: Option<(f32, f32)>,
    size: BackgroundSize,
) -> (f32, f32) {
    match size {
        BackgroundSize::Auto => intrinsic.unwrap_or((box_w, box_h)),
        BackgroundSize::Cover => {
            let Some((iw, ih)) = intrinsic.filter(|(w, h)| *w > 0.0 && *h > 0.0) else {
                return (box_w, box_h);
            };
            let scale = (box_w / iw).max(box_h / ih);
            (iw * scale, ih * scale)
        }
        BackgroundSize::Contain => {
            let Some((iw, ih)) = intrinsic.filter(|(w, h)| *w > 0.0 && *h > 0.0) else {
                return (box_w, box_h);
            };
            let scale = (box_w / iw).min(box_h / ih);
            (iw * scale, ih * scale)
        }
        BackgroundSize::Explicit(w_spec, h_spec) => {
            let w_opt = if w_spec.is_auto() {
                None
            } else {
                Some(w_spec.resolve_or_zero(box_w).max(0.0))
            };
            let h_opt = if h_spec.is_auto() {
                None
            } else {
                Some(h_spec.resolve_or_zero(box_h).max(0.0))
            };
            match (w_opt, h_opt) {
                (Some(w), Some(h)) => (w, h),
                (Some(w), None) => {
                    let h = intrinsic
                        .filter(|(iw, _)| *iw > 0.0)
                        .map(|(iw, ih)| w * (ih / iw))
                        .unwrap_or(box_h);
                    (w, h)
                }
                (None, Some(h)) => {
                    let w = intrinsic
                        .filter(|(_, ih)| *ih > 0.0)
                        .map(|(iw, ih)| h * (iw / ih))
                        .unwrap_or(box_w);
                    (w, h)
                }
                (None, None) => intrinsic.unwrap_or((box_w, box_h)),
            }
        }
    }
}

fn resolve_position(
    box_w: f32,
    box_h: f32,
    tile_w: f32,
    tile_h: f32,
    px: CompactLength,
    py: CompactLength,
) -> (f32, f32) {
    let rx = if px.is_percent() {
        px.resolve_or_zero(box_w - tile_w)
    } else {
        px.resolve_or_zero(box_w)
    };
    let ry = if py.is_percent() {
        py.resolve_or_zero(box_h - tile_h)
    } else {
        py.resolve_or_zero(box_h)
    };
    (rx, ry)
}

#[allow(clippy::too_many_arguments)]
/// Every tile rectangle `[x, y, w, h]` for `background-repeat`, over the tile at `tile_rect`, limited
/// to the painting `box_rect`. Repeated axes step by the tile size from the `background-position`
/// offset. `space` / `round` spread whole tiles across `area`, which is the border box: that is
/// where the WPT reference places them (`gradient-repeat-spaced-with-borders`).
fn tile_placements(
    repeat: BackgroundRepeat,
    area: [f32; 4],
    box_rect: [f32; 4],
    tile_rect: [f32; 4],
) -> Vec<[f32; 4]> {
    const MAX_PLACEMENTS: usize = 1 << 16;
    let [ax, ay, aw, ah] = area;
    let [bx, by, bw, bh] = box_rect;
    let [tx, ty, tw, th] = tile_rect;
    if tw <= 0.0 || th <= 0.0 {
        return Vec::new();
    }
    if matches!(repeat, BackgroundRepeat::Space | BackgroundRepeat::Round) {
        let xs = axis_tiles(repeat, ax, aw, tw, tx);
        let ys = axis_tiles(repeat, ay, ah, th, ty);
        let mut out = Vec::with_capacity(xs.len() * ys.len());
        for &(y, h) in &ys {
            for &(x, w) in &xs {
                out.push([x, y, w, h]);
            }
        }
        return out;
    }
    let rep_x = matches!(repeat, BackgroundRepeat::Repeat | BackgroundRepeat::RepeatX);
    let rep_y = matches!(repeat, BackgroundRepeat::Repeat | BackgroundRepeat::RepeatY);
    let xs: Vec<f32> = if rep_x {
        let mut sx = tx;
        while sx > bx {
            sx -= tw;
        }
        while sx + tw <= bx {
            sx += tw;
        }
        let step = tw.max(1.0);
        (0..)
            .map(|i| sx + i as f32 * step)
            .take_while(|&x| x < bx + bw)
            .take(MAX_PLACEMENTS)
            .collect()
    } else {
        vec![tx]
    };
    let ys: Vec<f32> = if rep_y {
        let mut sy = ty;
        while sy > by {
            sy -= th;
        }
        while sy + th <= by {
            sy += th;
        }
        let step = th.max(1.0);
        (0..)
            .map(|i| sy + i as f32 * step)
            .take_while(|&y| y < by + bh)
            .take(MAX_PLACEMENTS)
            .collect()
    } else {
        vec![ty]
    };
    let mut out = Vec::new();
    for &y in &ys {
        for &x in &xs {
            if out.len() >= MAX_PLACEMENTS {
                return out;
            }
            out.push([x, y, tw, th]);
        }
    }
    out
}

/// Tile placements `(start, length)` along one axis for `space` / `round`, over the positioning
/// area `[area_start, area_start + area_len)`. `tile_start` is the `background-position` offset
/// used when the axis fits only one whole tile (`space`).
fn axis_tiles(
    repeat: BackgroundRepeat,
    area_start: f32,
    area_len: f32,
    tile_len: f32,
    tile_start: f32,
) -> Vec<(f32, f32)> {
    const MAX_TILES: f32 = 4096.0;
    if tile_len <= 0.0 || area_len <= 0.0 {
        return Vec::new();
    }
    match repeat {
        BackgroundRepeat::Round => {
            let n = (area_len / tile_len).round().clamp(1.0, MAX_TILES);
            let len = area_len / n;
            (0..n as usize)
                .map(|i| (area_start + i as f32 * len, len))
                .collect()
        }
        BackgroundRepeat::Space => {
            let n = (area_len / tile_len).floor();
            if n <= 1.0 {
                return vec![(tile_start, tile_len)];
            }
            let n = n.min(MAX_TILES);
            let gap = (area_len - n * tile_len) / (n - 1.0);
            (0..n as usize)
                .map(|i| (area_start + i as f32 * (tile_len + gap), tile_len))
                .collect()
        }
        _ => vec![(tile_start, tile_len)],
    }
}

fn blit_repeated(
    fb: &mut Framebuffer,
    box_rect: [f32; 4],
    tile_rect: [f32; 4],
    area: [f32; 4],
    repeat: BackgroundRepeat,
    src_w: u32,
    src_h: u32,
    rgba: &[u8],
    clip: ClipRect,
) {
    let [bx, by, bw, bh] = box_rect;
    let [tx, ty, tw, th] = tile_rect;
    if tw <= 0.0 || th <= 0.0 {
        return;
    }
    if matches!(repeat, BackgroundRepeat::Space | BackgroundRepeat::Round) {
        let [ax, ay, aw, ah] = area;
        let xs = axis_tiles(repeat, ax, aw, tw, tx);
        let ys = axis_tiles(repeat, ay, ah, th, ty);
        for &(y, h) in &ys {
            for &(x, w) in &xs {
                fb.blit_rgba(x, y, w, h, src_w, src_h, rgba, clip);
            }
        }
        return;
    }

    let rep_x = matches!(repeat, BackgroundRepeat::Repeat | BackgroundRepeat::RepeatX);
    let rep_y = matches!(repeat, BackgroundRepeat::Repeat | BackgroundRepeat::RepeatY);

    let (start_x, end_x) = if rep_x {
        let mut sx = tx;
        while sx > bx {
            sx -= tw;
        }
        while sx + tw <= bx {
            sx += tw;
        }
        (sx, bx + bw)
    } else {
        (tx, tx + tw)
    };

    let (start_y, end_y) = if rep_y {
        let mut sy = ty;
        while sy > by {
            sy -= th;
        }
        while sy + th <= by {
            sy += th;
        }
        (sy, by + bh)
    } else {
        (ty, ty + th)
    };

    // Guard against near-zero tile sizes creating excessive iterations.
    let draw_w = if rep_x && tw < 1.0 { 1.0 } else { tw };
    let draw_h = if rep_y && th < 1.0 { 1.0 } else { th };
    let step_x = if rep_x { tw.max(1.0) } else { tw };
    let step_y = if rep_y { th.max(1.0) } else { th };
    let mut cy = start_y;
    let mut y_iters = 0usize;
    while cy < end_y && y_iters < 4096 {
        let mut cx = start_x;
        let mut x_iters = 0usize;
        while cx < end_x && x_iters < 4096 {
            fb.blit_rgba(cx, cy, draw_w, draw_h, src_w, src_h, rgba, clip);
            if !rep_x {
                break;
            }
            cx += step_x;
            x_iters += 1;
        }
        if !rep_y {
            break;
        }
        cy += step_y;
        y_iters += 1;
    }
}

/// Builds a 1D RGBA8 color lookup table over `t in [0.0, 1.0]` for fast gradient sampling.
fn build_gradient_lut(stops: &[(f32, Color)], repeating: bool, len: usize) -> (Vec<[u8; 4]>, bool) {
    let mut lut = Vec::with_capacity(len);
    let mut all_opaque = true;
    let denom = (len - 1).max(1) as f32;
    for i in 0..len {
        let t = i as f32 / denom;
        let rgba = sample_stops(stops, t, repeating);
        if rgba[3] != 255 {
            all_opaque = false;
        }
        lut.push(rgba);
    }
    (lut, all_opaque)
}

#[inline]
fn sample_lut(lut: &[[u8; 4]], t: f32, repeating: bool) -> [u8; 4] {
    let u = if repeating {
        let f = t.rem_euclid(1.0);
        if f >= 1.0 { 0.0 } else { f }
    } else {
        t.clamp(0.0, 1.0)
    };
    let idx = ((u * (lut.len() - 1) as f32) + 0.5) as usize;
    lut[idx.min(lut.len() - 1)]
}

/// Rasterizes a CSS `linear-gradient(...)` inside `rect = [x, y, w, h]`, clipped to `clip`.
pub fn rasterize_linear_gradient(
    fb: &mut Framebuffer,
    rect: [f32; 4],
    grad: &LinearGradient,
    clip: ClipRect,
) {
    let [x, y, w, h] = rect;
    if w <= 0.0 || h <= 0.0 || grad.stops.is_empty() || clip.is_empty() {
        return;
    }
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
    let x1 = rx1.min(clip.x1).min(fb.width as i32);
    let y1 = ry1.min(clip.y1).min(fb.height as i32);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    // CSS angle: 0deg = up (0, -1), 90deg = right (1, 0), 180deg = down (0, 1).
    let rad = grad.angle_deg.to_radians();
    let dx = rad.sin();
    let dy = -rad.cos();
    let grad_len = (w * dx.abs()) + (h * dy.abs());
    let stops = resolve_stops(&grad.stops, grad_len.max(1.0));
    if stops.is_empty() {
        return;
    }

    let cx = x + w * 0.5;
    let cy = y + h * 0.5;
    let half_len = grad_len * 0.5;
    let inv_len = if grad_len > 1e-6 { 1.0 / grad_len } else { 0.0 };
    let stride = fb.width as usize;

    // Fast path 1: vertical gradient (0deg / 180deg) — constant color per row.
    if dx.abs() < 1e-5 {
        for py in y0..y1 {
            let fy = py as f32 + 0.5 - cy;
            let t = (fy * dy + half_len) * inv_len;
            let [r, g, b, a] = sample_stops(&stops, t, grad.repeating);
            if a == 0 {
                continue;
            }
            let row = (py as usize) * stride;
            if a == 255 {
                fb.pixels[row + x0 as usize..row + x1 as usize].fill(pack_rgb(r, g, b));
            } else {
                for px in x0..x1 {
                    let di = row + px as usize;
                    fb.pixels[di] = blend_over(fb.pixels[di], r, g, b, a);
                }
            }
        }
        return;
    }

    // Fast path 2: horizontal gradient (90deg / 270deg) — compute 1 row, replicate vertically.
    if dy.abs() < 1e-5 {
        let span = (x1 - x0) as usize;
        let mut row_rgba: Vec<[u8; 4]> = Vec::with_capacity(span);
        let mut all_opaque = true;
        for px in x0..x1 {
            let fx = px as f32 + 0.5 - cx;
            let t = (fx * dx + half_len) * inv_len;
            let rgba = sample_stops(&stops, t, grad.repeating);
            if rgba[3] != 255 {
                all_opaque = false;
            }
            row_rgba.push(rgba);
        }
        if all_opaque {
            let row_packed: Vec<u32> = row_rgba
                .iter()
                .map(|&[r, g, b, _]| pack_rgb(r, g, b))
                .collect();
            for py in y0..y1 {
                let row = (py as usize) * stride;
                fb.pixels[row + x0 as usize..row + x1 as usize].copy_from_slice(&row_packed);
            }
        } else {
            for py in y0..y1 {
                let row = (py as usize) * stride;
                for (i, &[r, g, b, a]) in row_rgba.iter().enumerate() {
                    if a > 0 {
                        let di = row + x0 as usize + i;
                        fb.pixels[di] = blend_over(fb.pixels[di], r, g, b, a);
                    }
                }
            }
        }
        return;
    }

    // General angled gradient: precompute 1D LUT and incremental step along X.
    let lut_len = (grad_len.ceil() as usize).clamp(256, 2048);
    let (lut, all_opaque) = build_gradient_lut(&stops, grad.repeating, lut_len);
    let lut_scale = (lut_len - 1) as f32;
    let dt_dx = dx * inv_len;
    let base_fx = x0 as f32 + 0.5 - cx;

    if all_opaque && !grad.repeating {
        let packed_lut: Vec<u32> = lut.iter().map(|&[r, g, b, _]| pack_rgb(r, g, b)).collect();
        for py in y0..y1 {
            let fy = py as f32 + 0.5 - cy;
            let row = (py as usize) * stride;
            let mut t = (base_fx * dx + fy * dy + half_len) * inv_len;
            for px in x0..x1 {
                let idx = ((t.clamp(0.0, 1.0) * lut_scale) + 0.5) as usize;
                fb.pixels[row + px as usize] = packed_lut[idx];
                t += dt_dx;
            }
        }
    } else {
        for py in y0..y1 {
            let fy = py as f32 + 0.5 - cy;
            let row = (py as usize) * stride;
            let mut t = (base_fx * dx + fy * dy + half_len) * inv_len;
            for px in x0..x1 {
                let [r, g, b, a] = sample_lut(&lut, t, grad.repeating);
                if a == 255 {
                    fb.pixels[row + px as usize] = pack_rgb(r, g, b);
                } else if a > 0 {
                    let di = row + px as usize;
                    fb.pixels[di] = blend_over(fb.pixels[di], r, g, b, a);
                }
                t += dt_dx;
            }
        }
    }
}

/// Rasterizes a CSS `radial-gradient(...)` inside `rect = [x, y, w, h]`, clipped to `clip`.
pub fn rasterize_radial_gradient(
    fb: &mut Framebuffer,
    rect: [f32; 4],
    grad: &RadialGradient,
    clip: ClipRect,
) {
    let [x, y, w, h] = rect;
    if w <= 0.0 || h <= 0.0 || grad.stops.is_empty() || clip.is_empty() {
        return;
    }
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
    let x1 = rx1.min(clip.x1).min(fb.width as i32);
    let y1 = ry1.min(clip.y1).min(fb.height as i32);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    let cx = x + grad.cx.resolve_or_zero(w);
    let cy = y + grad.cy.resolve_or_zero(h);
    let dx_max = (cx - x).abs().max((x + w - cx).abs());
    let dy_max = (cy - y).abs().max((y + h - cy).abs());
    let (rx, ry) = if grad.is_circle {
        let r = dx_max.hypot(dy_max).max(1.0);
        (r, r)
    } else {
        // Farthest-corner ellipse radii.
        let scale = std::f32::consts::SQRT_2;
        ((dx_max * scale).max(1.0), (dy_max * scale).max(1.0))
    };

    let stops = resolve_stops(&grad.stops, rx.max(ry));
    if stops.is_empty() {
        return;
    }

    let inv_rx = 1.0 / rx;
    let inv_ry = 1.0 / ry;
    let stride = fb.width as usize;

    let lut_len = (rx.max(ry).ceil() as usize).clamp(256, 2048);
    let (lut, all_opaque) = build_gradient_lut(&stops, grad.repeating, lut_len);
    let lut_scale = (lut_len - 1) as f32;

    if all_opaque && !grad.repeating {
        let packed_lut: Vec<u32> = lut.iter().map(|&[r, g, b, _]| pack_rgb(r, g, b)).collect();
        let edge_packed = *packed_lut.last().unwrap();
        for py in y0..y1 {
            let ny = (py as f32 + 0.5 - cy) * inv_ry;
            let ny2 = ny * ny;
            let row = (py as usize) * stride;
            let mut nx = (x0 as f32 + 0.5 - cx) * inv_rx;
            for px in x0..x1 {
                let d2 = nx * nx + ny2;
                fb.pixels[row + px as usize] = if d2 >= 1.0 {
                    edge_packed
                } else {
                    let idx = ((d2.sqrt() * lut_scale) + 0.5) as usize;
                    packed_lut[idx]
                };
                nx += inv_rx;
            }
        }
    } else {
        for py in y0..y1 {
            let ny = (py as f32 + 0.5 - cy) * inv_ry;
            let ny2 = ny * ny;
            let row = (py as usize) * stride;
            let mut nx = (x0 as f32 + 0.5 - cx) * inv_rx;
            for px in x0..x1 {
                let t = (nx * nx + ny2).sqrt();
                let [r, g, b, a] = sample_lut(&lut, t, grad.repeating);
                if a == 255 {
                    fb.pixels[row + px as usize] = pack_rgb(r, g, b);
                } else if a > 0 {
                    let di = row + px as usize;
                    fb.pixels[di] = blend_over(fb.pixels[di], r, g, b, a);
                }
                nx += inv_rx;
            }
        }
    }
}

fn resolve_stops(stops: &[GradientStop], total_len: f32) -> Vec<(f32, Color)> {
    if stops.is_empty() {
        return Vec::new();
    }
    let n = stops.len();
    let mut out: Vec<(Option<f32>, Color)> = stops
        .iter()
        .map(|s| {
            let pos = s.position.map(|l| {
                if l.is_percent() {
                    l.resolve_or_zero(1.0)
                } else {
                    l.resolve_or_zero(total_len) / total_len
                }
            });
            (pos, s.color)
        })
        .collect();

    if out[0].0.is_none() {
        out[0].0 = Some(0.0);
    }
    if n > 1 && out[n - 1].0.is_none() {
        out[n - 1].0 = Some(1.0);
    }

    // Fill intermediate unspecified stop positions by linear interpolation.
    let mut i = 0;
    while i < n {
        if out[i].0.is_none() {
            let start = i - 1;
            let mut end = i + 1;
            while end < n && out[end].0.is_none() {
                end += 1;
            }
            let p0 = out[start].0.unwrap_or(0.0);
            let p1 = out[end].0.unwrap_or(1.0);
            let span = (end - start) as f32;
            for k in 1..(end - start) {
                out[start + k].0 = Some(p0 + (p1 - p0) * (k as f32 / span));
            }
            i = end;
        } else {
            i += 1;
        }
    }

    out.into_iter().map(|(p, c)| (p.unwrap_or(0.0), c)).collect()
}

fn sample_stops(stops: &[(f32, Color)], raw_t: f32, repeating: bool) -> [u8; 4] {
    let first_p = stops[0].0;
    let last_p = stops[stops.len() - 1].0;
    let t = if repeating && (last_p - first_p) > 1e-6 {
        first_p + (raw_t - first_p).rem_euclid(last_p - first_p)
    } else {
        raw_t
    };
    if t <= first_p {
        return stops[0].1.to_rgba_bytes();
    }
    if t >= last_p {
        return stops[stops.len() - 1].1.to_rgba_bytes();
    }
    for w in stops.windows(2) {
        let (p0, c0) = w[0];
        let (p1, c1) = w[1];
        if t <= p1 {
            let span = p1 - p0;
            let frac = if span > 1e-6 {
                ((t - p0) / span).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let lerp = |a: u8, b: u8| -> u8 {
                (a as f32 + (b as f32 - a as f32) * frac + 0.5)
                    .clamp(0.0, 255.0) as u8
            };
            return [
                lerp(c0.r, c1.r),
                lerp(c0.g, c1.g),
                lerp(c0.b, c1.b),
                lerp(c0.a, c1.a),
            ];
        }
    }
    stops[stops.len() - 1].1.to_rgba_bytes()
}

fn decode_data_svg(url: &str) -> Option<String> {
    let rest = url.strip_prefix("data:image/svg+xml")?;
    let comma = rest.find(',')?;
    let payload = &rest[comma + 1..];
    let bytes = payload.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::framebuffer::pack_rgb;
    use css::{BackgroundPosition, CompactLength};
    use std::sync::Arc;

    #[test]
    fn linear_and_radial_gradient_render() {
        let mut fb = Framebuffer::new(20, 10, [255, 255, 255, 255]);
        let grad = LinearGradient {
            angle_deg: 90.0,
            repeating: false,
            stops: vec![
                GradientStop {
                    color: Color::rgb(255, 0, 0),
                    position: None,
                },
                GradientStop {
                    color: Color::rgb(0, 0, 255),
                    position: None,
                },
            ],
        };
        let clip = fb.full_clip();
        rasterize_linear_gradient(&mut fb, [0.0, 0.0, 20.0, 10.0], &grad, clip);
        let left = fb.pixels[0];
        let right = fb.pixels[19];
        assert!(left != right);
        assert!(((left >> 16) & 0xFF) > 200);
        assert!((right & 0xFF) > 200);

        let mut fb2 = Framebuffer::new(20, 20, [255, 255, 255, 255]);
        let rgrad = RadialGradient {
            cx: CompactLength::percent(50.0),
            cy: CompactLength::percent(50.0),
            is_circle: true,
            repeating: false,
            stops: vec![
                GradientStop {
                    color: Color::rgb(0, 255, 0),
                    position: None,
                },
                GradientStop {
                    color: Color::rgb(0, 0, 0),
                    position: None,
                },
            ],
        };
        let clip2 = fb2.full_clip();
        rasterize_radial_gradient(&mut fb2, [0.0, 0.0, 20.0, 20.0], &rgrad, clip2);
        let center = fb2.pixels[10 * 20 + 10];
        assert!(((center >> 8) & 0xFF) > 200);
    }

    #[test]
    fn svg_background_repeat_and_position() {
        let mut fb = Framebuffer::new(40, 20, [255, 255, 255, 255]);
        let svg_url = "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='10' height='10'%3E%3Crect width='10' height='10' fill='green'/%3E%3C/svg%3E";
        let bg = BackgroundStyle {
            origin: Default::default(),
            origin_inset: [0.0; 4],
            image: BackgroundImage::Url(Arc::from(svg_url)),
            size: BackgroundSize::Auto,
            position: BackgroundPosition::default(),
            repeat: BackgroundRepeat::Repeat,
            clip_text: false,
        };
        let clip = fb.full_clip();
        paint_background_image(&mut fb, [0.0, 0.0, 40.0, 20.0], &bg, &ImageMap::new(), clip);
        assert_eq!(fb.pixels[0], pack_rgb(0, 128, 0));
        assert_eq!(fb.pixels[15 * 40 + 35], pack_rgb(0, 128, 0));
    }

    #[test]
    fn background_size_near_zero_svg_does_not_hang() {
        let (tw, th) = resolve_tile_size(
            100.0,
            100.0,
            Some((50.0, 50.0)),
            BackgroundSize::Explicit(CompactLength::px(0.5), CompactLength::px(0.5)),
        );
        assert!((tw - 0.5).abs() < 1e-4);
        assert!((th - 0.5).abs() < 1e-4);
        let (tw0, th0) = resolve_tile_size(
            100.0,
            100.0,
            Some((50.0, 50.0)),
            BackgroundSize::Explicit(CompactLength::px(0.2), CompactLength::px(0.2)),
        );
        assert_eq!(tw0, 0.0);
        assert_eq!(th0, 0.0);
    }

    #[test]
    fn oversized_svg_viewport_test() {
        let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='20000' height='676' viewBox='0 0 20000 676'><rect x='80' y='80' width='80' height='80' fill='green'/></svg>";
        let url = format!("data:image/svg+xml,{}", svg);
        let bg = BackgroundStyle {
            origin: Default::default(),
            origin_inset: [0.0; 4],
            image: BackgroundImage::Url(Arc::from(url)),
            position: BackgroundPosition {
                x: CompactLength::px(-100.0),
                y: CompactLength::px(-100.0),
            },
            size: BackgroundSize::Auto,
            repeat: BackgroundRepeat::NoRepeat,
            clip_text: false,
        };
        let mut fb = Framebuffer::new(800, 600, [255, 255, 255, 255]);
        let clip = fb.full_clip();
        paint_background_image(&mut fb, [0.0, 0.0, 40.0, 40.0], &bg, &ImageMap::new(), clip);
        assert_eq!(fb.pixels[0], pack_rgb(0, 128, 0));
    }
}
