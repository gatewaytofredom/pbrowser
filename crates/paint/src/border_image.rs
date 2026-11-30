//! CSS `border-image` slicing and rendering (gradients, SVG, 9-slice).

use crate::background::{rasterize_linear_gradient, rasterize_radial_gradient};
use crate::framebuffer::{ClipRect, Framebuffer};
use css::{LinearGradient, RadialGradient};

/// A single edge value for `border-image-slice`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SliceValue {
    /// Pixel/unitless number offset from the image edge.
    Number(f32),
    /// Percentage of the image dimension (`0.0..=100.0`).
    Percentage(f32),
}

impl SliceValue {
    fn resolve(self, dim: f32) -> f32 {
        match self {
            SliceValue::Number(v) => v.max(0.0).min(dim),
            SliceValue::Percentage(p) => (p / 100.0 * dim).max(0.0).min(dim),
        }
    }
}

/// CSS `border-image-slice` specification (top, right, bottom, left, fill).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BorderImageSlice {
    pub top: SliceValue,
    pub right: SliceValue,
    pub bottom: SliceValue,
    pub left: SliceValue,
    pub fill: bool,
}

impl Default for BorderImageSlice {
    fn default() -> Self {
        Self {
            top: SliceValue::Percentage(100.0),
            right: SliceValue::Percentage(100.0),
            bottom: SliceValue::Percentage(100.0),
            left: SliceValue::Percentage(100.0),
            fill: false,
        }
    }
}

impl BorderImageSlice {
    /// Resolve slice offsets in source image pixels `[top, right, bottom, left]`.
    pub fn resolve(&self, img_w: f32, img_h: f32) -> [f32; 4] {
        [
            self.top.resolve(img_h),
            self.right.resolve(img_w),
            self.bottom.resolve(img_h),
            self.left.resolve(img_w),
        ]
    }
}

/// A single edge value for `border-image-width`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BorderImageWidthValue {
    Length(f32),
    Percentage(f32),
    Number(f32),
    Auto,
}

impl BorderImageWidthValue {
    fn resolve(self, box_dim: f32, border_width: f32, slice_px: f32) -> f32 {
        match self {
            BorderImageWidthValue::Length(px) => px.max(0.0),
            BorderImageWidthValue::Percentage(p) => (p / 100.0 * box_dim).max(0.0),
            BorderImageWidthValue::Number(n) => (n * border_width).max(0.0),
            BorderImageWidthValue::Auto => {
                if slice_px > 0.0 {
                    slice_px
                } else {
                    border_width.max(0.0)
                }
            }
        }
    }
}

/// A single edge value for `border-image-outset`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BorderImageOutsetValue {
    Length(f32),
    Number(f32),
}

impl BorderImageOutsetValue {
    fn resolve(self, border_width: f32) -> f32 {
        match self {
            BorderImageOutsetValue::Length(px) => px.max(0.0),
            BorderImageOutsetValue::Number(n) => (n * border_width).max(0.0),
        }
    }
}

/// CSS `border-image-repeat` mode for horizontal/vertical edges.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BorderImageRepeat {
    #[default]
    Stretch,
    Repeat,
    Round,
    Space,
}

/// Full specification for rendering a 9-slice `border-image`.
#[derive(Debug, Clone, PartialEq)]
pub struct BorderImageSpec {
    pub slice: BorderImageSlice,
    pub width: [BorderImageWidthValue; 4],
    pub outset: [BorderImageOutsetValue; 4],
    pub repeat_x: BorderImageRepeat,
    pub repeat_y: BorderImageRepeat,
}

impl Default for BorderImageSpec {
    fn default() -> Self {
        Self {
            slice: BorderImageSlice::default(),
            width: [BorderImageWidthValue::Number(1.0); 4],
            outset: [BorderImageOutsetValue::Length(0.0); 4],
            repeat_x: BorderImageRepeat::Stretch,
            repeat_y: BorderImageRepeat::Stretch,
        }
    }
}

/// Expand 1-4 CSS box-edge values `[top, right, bottom, left]`.
pub fn expand_four_values<T: Copy>(vals: &[T]) -> Option<[T; 4]> {
    match vals.len() {
        1 => Some([vals[0], vals[0], vals[0], vals[0]]),
        2 => Some([vals[0], vals[1], vals[0], vals[1]]),
        3 => Some([vals[0], vals[1], vals[2], vals[1]]),
        4 => Some([vals[0], vals[1], vals[2], vals[3]]),
        _ => None,
    }
}

/// Resolve destination border-image widths `[top, right, bottom, left]` with CSS
/// proportional scaling when opposite sides overlap.
pub fn resolve_border_image_widths(
    widths: [BorderImageWidthValue; 4],
    area_w: f32,
    area_h: f32,
    border_widths: [f32; 4],
    slices: [f32; 4],
) -> [f32; 4] {
    let mut w = [
        widths[0].resolve(area_h, border_widths[0], slices[0]),
        widths[1].resolve(area_w, border_widths[1], slices[1]),
        widths[2].resolve(area_h, border_widths[2], slices[2]),
        widths[3].resolve(area_w, border_widths[3], slices[3]),
    ];

    let mut scale = 1.0_f32;
    let h_sum = w[1] + w[3];
    if h_sum > area_w && h_sum > 0.0 {
        scale = scale.min(area_w / h_sum);
    }
    let v_sum = w[0] + w[2];
    if v_sum > area_h && v_sum > 0.0 {
        scale = scale.min(area_h / v_sum);
    }
    if scale < 1.0 {
        for v in &mut w {
            *v *= scale;
        }
    }
    w
}

/// Resolve destination border-image outsets `[top, right, bottom, left]`.
pub fn resolve_border_image_outsets(
    outsets: [BorderImageOutsetValue; 4],
    border_widths: [f32; 4],
) -> [f32; 4] {
    [
        outsets[0].resolve(border_widths[0]),
        outsets[1].resolve(border_widths[1]),
        outsets[2].resolve(border_widths[2]),
        outsets[3].resolve(border_widths[3]),
    ]
}

fn extract_subimage(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    sx: u32,
    sy: u32,
    sw: u32,
    sh: u32,
) -> Vec<u8> {
    let mut out = vec![0u8; (sw * sh * 4) as usize];
    for row in 0..sh {
        let src_y = (sy + row).min(src_h - 1) as usize;
        let dst_off = (row * sw * 4) as usize;
        let src_off = (src_y * src_w as usize + sx as usize) * 4;
        let len = (sw as usize) * 4;
        if src_off + len <= src.len() {
            out[dst_off..dst_off + len].copy_from_slice(&src[src_off..src_off + len]);
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn blit_tiled_edge(
    fb: &mut Framebuffer,
    sub: &[u8],
    sw: u32,
    sh: u32,
    dst_x: f32,
    dst_y: f32,
    dst_w: f32,
    dst_h: f32,
    repeat: BorderImageRepeat,
    horizontal: bool,
    clip: ClipRect,
) {
    if sw == 0 || sh == 0 || dst_w <= 0.0 || dst_h <= 0.0 {
        return;
    }
    match repeat {
        BorderImageRepeat::Stretch => {
            fb.blit_rgba(dst_x, dst_y, dst_w, dst_h, sw, sh, sub, clip);
        }
        BorderImageRepeat::Repeat | BorderImageRepeat::Round | BorderImageRepeat::Space => {
            let tile_w = if horizontal {
                (sw as f32 * (dst_h / sh as f32)).max(1.0)
            } else {
                dst_w
            };
            let tile_h = if horizontal {
                dst_h
            } else {
                (sh as f32 * (dst_w / sw as f32)).max(1.0)
            };
            if horizontal {
                let count = ((dst_w / tile_w).ceil() as usize).max(1);
                let step = if repeat == BorderImageRepeat::Round {
                    dst_w / count as f32
                } else {
                    tile_w
                };
                for i in 0..count {
                    let tx = dst_x + i as f32 * step;
                    let tw = step.min(dst_x + dst_w - tx);
                    if tw > 0.0 {
                        let sub_clip = ClipRect::new(
                            tx.floor() as i32,
                            dst_y.floor() as i32,
                            (tx + tw).ceil() as i32,
                            (dst_y + dst_h).ceil() as i32,
                        )
                        .intersect(clip);
                        fb.blit_rgba(tx, dst_y, step, dst_h, sw, sh, sub, sub_clip);
                    }
                }
            } else {
                let count = ((dst_h / tile_h).ceil() as usize).max(1);
                let step = if repeat == BorderImageRepeat::Round {
                    dst_h / count as f32
                } else {
                    tile_h
                };
                for i in 0..count {
                    let ty = dst_y + i as f32 * step;
                    let th = step.min(dst_y + dst_h - ty);
                    if th > 0.0 {
                        let sub_clip = ClipRect::new(
                            dst_x.floor() as i32,
                            ty.floor() as i32,
                            (dst_x + dst_w).ceil() as i32,
                            (ty + th).ceil() as i32,
                        )
                        .intersect(clip);
                        fb.blit_rgba(dst_x, ty, dst_w, step, sw, sh, sub, sub_clip);
                    }
                }
            }
        }
    }
}

/// Render a 9-slice `border-image` from an RGBA8 source image into `fb`.
#[allow(clippy::too_many_arguments)]
pub fn paint_border_image(
    fb: &mut Framebuffer,
    box_rect: [f32; 4],
    border_widths: [f32; 4],
    src_rgba: &[u8],
    src_w: u32,
    src_h: u32,
    spec: &BorderImageSpec,
    clip: ClipRect,
) {
    if src_w == 0
        || src_h == 0
        || src_rgba.len() < (src_w * src_h * 4) as usize
        || clip.is_empty()
    {
        return;
    }

    let outsets = resolve_border_image_outsets(spec.outset, border_widths);
    let area_x = box_rect[0] - outsets[3];
    let area_y = box_rect[1] - outsets[0];
    let area_w = (box_rect[2] + outsets[1] + outsets[3]).max(0.0);
    let area_h = (box_rect[3] + outsets[0] + outsets[2]).max(0.0);
    if area_w <= 0.0 || area_h <= 0.0 {
        return;
    }

    let slices = spec.slice.resolve(src_w as f32, src_h as f32);
    let dst_w = resolve_border_image_widths(spec.width, area_w, area_h, border_widths, slices);

    let st = (slices[0].round() as u32).min(src_h);
    let sr = (slices[1].round() as u32).min(src_w);
    let sb = (slices[2].round() as u32).min(src_h);
    let sl = (slices[3].round() as u32).min(src_w);

    let sc_x0 = sl.min(src_w);
    let sc_x1 = src_w.saturating_sub(sr).max(sc_x0);
    let sc_y0 = st.min(src_h);
    let sc_y1 = src_h.saturating_sub(sb).max(sc_y0);

    let dt = dst_w[0];
    let dr = dst_w[1];
    let db = dst_w[2];
    let dl = dst_w[3];
    let dc_w = (area_w - dl - dr).max(0.0);
    let dc_h = (area_h - dt - db).max(0.0);

    // 4 corners
    let corners = [
        (0, 0, sc_x0, sc_y0, area_x, area_y, dl, dt),
        (
            sc_x1,
            0,
            src_w - sc_x1,
            sc_y0,
            area_x + dl + dc_w,
            area_y,
            dr,
            dt,
        ),
        (
            0,
            sc_y1,
            sc_x0,
            src_h - sc_y1,
            area_x,
            area_y + dt + dc_h,
            dl,
            db,
        ),
        (
            sc_x1,
            sc_y1,
            src_w - sc_x1,
            src_h - sc_y1,
            area_x + dl + dc_w,
            area_y + dt + dc_h,
            dr,
            db,
        ),
    ];
    for (sx, sy, sw, sh, dx, dy, dw, dh) in corners {
        if sw > 0 && sh > 0 && dw > 0.0 && dh > 0.0 {
            let sub = extract_subimage(src_rgba, src_w, src_h, sx, sy, sw, sh);
            fb.blit_rgba(dx, dy, dw, dh, sw, sh, &sub, clip);
        }
    }

    // Top & bottom edges
    let sc_w = sc_x1 - sc_x0;
    let sc_h = sc_y1 - sc_y0;
    if sc_w > 0 && dc_w > 0.0 {
        if sc_y0 > 0 && dt > 0.0 {
            let sub = extract_subimage(src_rgba, src_w, src_h, sc_x0, 0, sc_w, sc_y0);
            blit_tiled_edge(
                fb,
                &sub,
                sc_w,
                sc_y0,
                area_x + dl,
                area_y,
                dc_w,
                dt,
                spec.repeat_x,
                true,
                clip,
            );
        }
        let sb_h = src_h - sc_y1;
        if sb_h > 0 && db > 0.0 {
            let sub = extract_subimage(src_rgba, src_w, src_h, sc_x0, sc_y1, sc_w, sb_h);
            blit_tiled_edge(
                fb,
                &sub,
                sc_w,
                sb_h,
                area_x + dl,
                area_y + dt + dc_h,
                dc_w,
                db,
                spec.repeat_x,
                true,
                clip,
            );
        }
    }

    // Left & right edges
    if sc_h > 0 && dc_h > 0.0 {
        if sc_x0 > 0 && dl > 0.0 {
            let sub = extract_subimage(src_rgba, src_w, src_h, 0, sc_y0, sc_x0, sc_h);
            blit_tiled_edge(
                fb,
                &sub,
                sc_x0,
                sc_h,
                area_x,
                area_y + dt,
                dl,
                dc_h,
                spec.repeat_y,
                false,
                clip,
            );
        }
        let sr_w = src_w - sc_x1;
        if sr_w > 0 && dr > 0.0 {
            let sub = extract_subimage(src_rgba, src_w, src_h, sc_x1, sc_y0, sr_w, sc_h);
            blit_tiled_edge(
                fb,
                &sub,
                sr_w,
                sc_h,
                area_x + dl + dc_w,
                area_y + dt,
                dr,
                dc_h,
                spec.repeat_y,
                false,
                clip,
            );
        }
    }

    // Optional center fill
    if spec.slice.fill && sc_w > 0 && sc_h > 0 && dc_w > 0.0 && dc_h > 0.0 {
        let sub = extract_subimage(src_rgba, src_w, src_h, sc_x0, sc_y0, sc_w, sc_h);
        fb.blit_rgba(
            area_x + dl,
            area_y + dt,
            dc_w,
            dc_h,
            sc_w,
            sc_h,
            &sub,
            clip,
        );
    }
}

/// Gradient source for `paint_border_image_gradient`.
pub enum BorderImageGradient<'a> {
    Linear(&'a LinearGradient),
    Radial(&'a RadialGradient),
}

/// Rasterize a CSS gradient (`LinearGradient` / `RadialGradient`) and
/// paint it as a 9-slice `border-image`.
#[allow(clippy::too_many_arguments)]
pub fn paint_border_image_gradient(
    fb: &mut Framebuffer,
    box_rect: [f32; 4],
    border_widths: [f32; 4],
    gradient: BorderImageGradient<'_>,
    spec: &BorderImageSpec,
    clip: ClipRect,
) {
    let outsets = resolve_border_image_outsets(spec.outset, border_widths);
    let w = (box_rect[2] + outsets[1] + outsets[3]).ceil().max(1.0) as u32;
    let h = (box_rect[3] + outsets[0] + outsets[2]).ceil().max(1.0) as u32;
    let mut tmp = Framebuffer::new(w, h, [0, 0, 0, 0]);
    let tmp_clip = tmp.full_clip();
    let rect = [0.0, 0.0, w as f32, h as f32];
    match gradient {
        BorderImageGradient::Linear(g) => rasterize_linear_gradient(&mut tmp, rect, g, tmp_clip),
        BorderImageGradient::Radial(g) => rasterize_radial_gradient(&mut tmp, rect, g, tmp_clip),
    }
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for &p in &tmp.pixels {
        rgba.push(((p >> 16) & 0xFF) as u8);
        rgba.push(((p >> 8) & 0xFF) as u8);
        rgba.push((p & 0xFF) as u8);
        rgba.push(255);
    }
    paint_border_image(fb, box_rect, border_widths, &rgba, w, h, spec, clip);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framebuffer::pack_rgb;

    #[test]
    fn three_value_width_and_outset_expand() {
        let w = expand_four_values(&[
            BorderImageWidthValue::Length(4.0),
            BorderImageWidthValue::Length(8.0),
            BorderImageWidthValue::Length(12.0),
        ])
        .expect("3-value width");
        assert_eq!(w[0], BorderImageWidthValue::Length(4.0));
        assert_eq!(w[1], BorderImageWidthValue::Length(8.0));
        assert_eq!(w[2], BorderImageWidthValue::Length(12.0));
        assert_eq!(w[3], BorderImageWidthValue::Length(8.0));

        let o = expand_four_values(&[
            BorderImageOutsetValue::Length(2.0),
            BorderImageOutsetValue::Number(1.5),
            BorderImageOutsetValue::Length(6.0),
        ])
        .expect("3-value outset");
        let resolved_o = resolve_border_image_outsets(o, [4.0; 4]);
        assert_eq!(resolved_o, [2.0, 6.0, 6.0, 6.0]);
    }

    #[test]
    fn overlapping_slices_and_widths_scale_proportionally() {
        let slice = BorderImageSlice {
            top: SliceValue::Number(15.0),
            right: SliceValue::Number(15.0),
            bottom: SliceValue::Number(15.0),
            left: SliceValue::Number(15.0),
            fill: false,
        };
        let resolved_slices = slice.resolve(20.0, 20.0);
        assert_eq!(resolved_slices, [15.0, 15.0, 15.0, 15.0]);

        // Opposite widths sum to 40 > area_w (20), so all widths scale by 0.5.
        let scaled = resolve_border_image_widths(
            [BorderImageWidthValue::Length(20.0); 4],
            20.0,
            20.0,
            [4.0; 4],
            resolved_slices,
        );
        assert_eq!(scaled, [10.0, 10.0, 10.0, 10.0]);
    }

    #[test]
    fn gradient_border_image_renders_corners_and_leaves_center_empty() {
        let mut fb = Framebuffer::new(24, 24, [255, 255, 255, 255]);
        let clip = fb.full_clip();
        let spec = BorderImageSpec {
            slice: BorderImageSlice {
                top: SliceValue::Number(4.0),
                right: SliceValue::Number(4.0),
                bottom: SliceValue::Number(4.0),
                left: SliceValue::Number(4.0),
                fill: false,
            },
            width: [BorderImageWidthValue::Length(4.0); 4],
            outset: [BorderImageOutsetValue::Length(0.0); 4],
            repeat_x: BorderImageRepeat::Stretch,
            repeat_y: BorderImageRepeat::Stretch,
        };
        let grad = LinearGradient {
            angle_deg: 90.0,
            stops: vec![
                css::GradientStop {
                    color: css::Color::rgb(255, 0, 0),
                    position: None,
                },
                css::GradientStop {
                    color: css::Color::rgb(0, 0, 255),
                    position: None,
                },
            ],
            repeating: false,
        };
        paint_border_image_gradient(
            &mut fb,
            [2.0, 2.0, 20.0, 20.0],
            [4.0; 4],
            BorderImageGradient::Linear(&grad),
            &spec,
            clip,
        );
        // Top-left border corner should be non-white, center should remain white.
        assert_ne!(fb.pixels[3 * 24 + 3], pack_rgb(255, 255, 255));
        assert_eq!(fb.pixels[12 * 24 + 12], pack_rgb(255, 255, 255));
    }
}
