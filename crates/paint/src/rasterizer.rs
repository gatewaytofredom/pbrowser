//! DisplayList software rasterizer.

use std::collections::HashMap;

use layout::{DrawCmd, FontId, FontSet, LayoutArena};

use crate::border_image::{BorderImageSpec, paint_border_image};
use crate::filters::{
    BackdropFilter, BlendMode, apply_backdrop_filters, composite_isolated_group,
};
use crate::framebuffer::{ClipRect, Framebuffer, RoundedClipLayer, StrokeStyle};
use crate::text::GlyphCache;

/// Decoded RGBA8 image ready for blitting.
#[derive(Debug, Clone)]
pub struct PaintImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Map from image `src` (raw or resolved) to decoded RGBA image.
pub type ImageMap = HashMap<String, PaintImage>;

/// Viewport transform and clipping parameters for `paint_display_list`.
#[derive(Debug, Clone, Copy, Default)]
pub struct PaintOptions {
    /// Horizontal scroll offset in CSS pixels.
    pub scroll_x: f32,
    /// Vertical scroll offset in CSS pixels.
    pub scroll_y: f32,
    /// X origin of the page viewport inside the target framebuffer.
    pub viewport_offset_x: f32,
    /// Y origin of the page viewport inside the target framebuffer (e.g. chrome height).
    pub viewport_offset_y: f32,
    /// Optional clip rectangle inside the framebuffer (defaults to full framebuffer).
    pub viewport_clip: Option<ClipRect>,
    /// Optional focused form-control rect `[x, y, w, h]` in document coordinates to highlight.
    pub focused_rect: Option<[f32; 4]>,
}

/// Rasterize `layout.display_list` into `fb` using `fonts`, `images`, and `glyph_cache`.
pub fn paint_display_list(
    fb: &mut Framebuffer,
    layout: &LayoutArena,
    fonts: &FontSet,
    images: &ImageMap,
    glyph_cache: &mut GlyphCache,
    opts: PaintOptions,
) {
    let base_clip = opts
        .viewport_clip
        .map(|c| c.intersect(fb.full_clip()))
        .unwrap_or_else(|| fb.full_clip());
    if base_clip.is_empty() {
        return;
    }

    // Fill page canvas background inside `base_clip`.
    let bg = if layout.page_background.a == 0 {
        [255, 255, 255, 255]
    } else {
        layout.page_background.to_rgba_bytes()
    };
    fb.fill_rect(
        base_clip.x0 as f32,
        base_clip.y0 as f32,
        (base_clip.x1 - base_clip.x0) as f32,
        (base_clip.y1 - base_clip.y0) as f32,
        bg,
        base_clip,
    );

    let ox = opts.viewport_offset_x - opts.scroll_x;
    let oy = opts.viewport_offset_y - opts.scroll_y;

    let mut clip_stack: Vec<ClipRect> = Vec::with_capacity(16);
    clip_stack.push(base_clip);
    let mut rounded_clip_stack: Vec<RoundedClipLayer> = Vec::with_capacity(4);

    for cmd in &layout.display_list {
        let clip = *clip_stack.last().unwrap_or(&base_clip);
        match cmd {
            DrawCmd::PushClip { rect } => {
                let tx = rect[0] + ox;
                let ty = rect[1] + oy;
                let next = ClipRect::new(
                    tx.floor() as i32,
                    ty.floor() as i32,
                    (tx + rect[2]).ceil() as i32,
                    (ty + rect[3]).ceil() as i32,
                )
                .intersect(clip);
                clip_stack.push(next);
            }
            DrawCmd::PopClip => {
                if clip_stack.len() > 1 {
                    clip_stack.pop();
                }
            }
            DrawCmd::PushRoundedClip { rect, radii } => {
                let tx = rect[0] + ox;
                let ty = rect[1] + oy;
                let r = radii[0].max(radii[1]).max(radii[2]).max(radii[3]);
                let layer = begin_rounded_clip(fb, [tx, ty, rect[2], rect[3]], r, clip);
                rounded_clip_stack.push(layer);
                let next = ClipRect::new(
                    tx.floor() as i32,
                    ty.floor() as i32,
                    (tx + rect[2]).ceil() as i32,
                    (ty + rect[3]).ceil() as i32,
                )
                .intersect(clip);
                clip_stack.push(next);
            }
            DrawCmd::PopRoundedClip => {
                if clip_stack.len() > 1 {
                    clip_stack.pop();
                }
                if let Some(layer) = rounded_clip_stack.pop() {
                    end_rounded_clip(fb, layer);
                }
            }
            DrawCmd::FillRect {
                rect,
                color,
                border_radius,
            } => {
                if clip.is_empty() || color.a == 0 {
                    continue;
                }
                let tx = rect[0] + ox;
                let ty = rect[1] + oy;
                if ty + rect[3] <= clip.y0 as f32
                    || ty >= clip.y1 as f32
                    || tx + rect[2] <= clip.x0 as f32
                    || tx >= clip.x1 as f32
                {
                    continue;
                }
                if *border_radius > 0 {
                    fb.fill_rounded_rect(
                        tx,
                        ty,
                        rect[2],
                        rect[3],
                        *border_radius as f32,
                        color.to_rgba_bytes(),
                        clip,
                    );
                } else {
                    fb.fill_rect(tx, ty, rect[2], rect[3], color.to_rgba_bytes(), clip);
                }
            }
            DrawCmd::BackgroundImage { rect, bg } => {
                if clip.is_empty() {
                    continue;
                }
                let tx = rect[0] + ox;
                let ty = rect[1] + oy;
                crate::background::paint_background_image(
                    fb,
                    [tx, ty, rect[2], rect[3]],
                    bg,
                    images,
                    clip,
                );
            }
            DrawCmd::BorderRect {
                rect,
                widths,
                styles: border_styles,
                color,
                border_radius,
            } => {
                if clip.is_empty() || color.a == 0 {
                    continue;
                }
                let tx = rect[0] + ox;
                let ty = rect[1] + oy;
                if ty + rect[3] <= clip.y0 as f32
                    || ty >= clip.y1 as f32
                    || tx + rect[2] <= clip.x0 as f32
                    || tx >= clip.x1 as f32
                {
                    continue;
                }
                let rgba = color.to_rgba_bytes();
                let to_stroke = |bs: css::BorderStyle, w: f32| -> StrokeStyle {
                    if w <= 0.0 {
                        return StrokeStyle::None;
                    }
                    match bs {
                        css::BorderStyle::None | css::BorderStyle::Hidden => StrokeStyle::None,
                        css::BorderStyle::Double => StrokeStyle::Double,
                        css::BorderStyle::Dashed => StrokeStyle::Dashed,
                        css::BorderStyle::Dotted => StrokeStyle::Dotted,
                        _ => StrokeStyle::Solid,
                    }
                };
                let styles = [
                    to_stroke(border_styles[0], widths[0]),
                    to_stroke(border_styles[1], widths[1]),
                    to_stroke(border_styles[2], widths[2]),
                    to_stroke(border_styles[3], widths[3]),
                ];
                if *border_radius > 0 {
                    fb.draw_rounded_border(
                        tx,
                        ty,
                        rect[2],
                        rect[3],
                        *widths,
                        [rgba; 4],
                        styles,
                        *border_radius as f32,
                        clip,
                    );
                } else {
                    fb.draw_border(tx, ty, rect[2], rect[3], *widths, [rgba; 4], styles, clip);
                }
            }
            DrawCmd::DrawText {
                x,
                y: _,
                baseline,
                text,
                font_id,
                font_size,
                color,
            } => {
                if clip.is_empty() || color.a == 0 || text.is_empty() {
                    continue;
                }
                let tx = *x + ox;
                let tb = *baseline + oy;
                // Quick vertical & horizontal culling.
                if tb + *font_size * 0.5 < clip.y0 as f32
                    || tb - *font_size * 1.3 > clip.y1 as f32
                    || tx > clip.x1 as f32
                {
                    continue;
                }
                if let Some(font) = fonts.font(*font_id) {
                    glyph_cache.draw_text(
                        fb,
                        font,
                        *font_id as u8,
                        text,
                        tx,
                        tb,
                        *font_size,
                        color.to_rgba_bytes(),
                        clip,
                    );
                }
            }
            DrawCmd::DrawSvg {
                rect,
                xml,
                current_color,
            } => {
                if clip.is_empty() || rect[2] <= 0.0 || rect[3] <= 0.0 {
                    continue;
                }
                let tx = rect[0] + ox;
                let ty = rect[1] + oy;
                if ty + rect[3] <= clip.y0 as f32
                    || ty >= clip.y1 as f32
                    || tx + rect[2] <= clip.x0 as f32
                    || tx >= clip.x1 as f32
                {
                    continue;
                }
                let tw = rect[2].round().clamp(1.0, 1024.0) as u32;
                let th = rect[3].round().clamp(1.0, 1024.0) as u32;
                if let Some(img) =
                    crate::svg::rasterize_svg(xml, tw, th, current_color.to_rgba_bytes())
                {
                    fb.blit_rgba(
                        tx,
                        ty,
                        rect[2],
                        rect[3],
                        img.width,
                        img.height,
                        &img.rgba,
                        clip,
                    );
                }
            }
            DrawCmd::DrawImage {
                rect,
                src,
                alt,
                node_id: _,
            } => {
                if clip.is_empty() {
                    continue;
                }
                let tx = rect[0] + ox;
                let ty = rect[1] + oy;
                let w = rect[2];
                let h = rect[3];
                if ty + h <= clip.y0 as f32
                    || ty >= clip.y1 as f32
                    || tx + w <= clip.x0 as f32
                    || tx >= clip.x1 as f32
                {
                    continue;
                }
                if let Some(img) = images.get(src.as_str()) {
                    fb.blit_rgba(tx, ty, w, h, img.width, img.height, &img.rgba, clip);
                } else if w >= 4.0 && h >= 4.0 {
                    // Subtle placeholder for unloaded/failed images.
                    fb.fill_rect(tx, ty, w, h, [240, 240, 240, 255], clip);
                    fb.draw_border(
                        tx,
                        ty,
                        w,
                        h,
                        [1.0; 4],
                        [[190, 190, 190, 255]; 4],
                        [StrokeStyle::Solid; 4],
                        clip,
                    );
                    if !alt.is_empty()
                        && w >= 20.0
                        && h >= 14.0
                        && let Some(font) = fonts.font(FontId::SansRegular)
                    {
                        let inner_clip = ClipRect::new(
                            (tx + 2.0).floor() as i32,
                            (ty + 2.0).floor() as i32,
                            (tx + w - 2.0).ceil() as i32,
                            (ty + h - 2.0).ceil() as i32,
                        )
                        .intersect(clip);
                        glyph_cache.draw_text(
                            fb,
                            font,
                            FontId::SansRegular as u8,
                            alt,
                            tx + 4.0,
                            ty + 13.0,
                            11.0,
                            [110, 110, 110, 255],
                            inner_clip,
                        );
                    }
                }
            }
            DrawCmd::DrawLine {
                x1,
                y1,
                x2,
                y2,
                thickness,
                color,
            } => {
                if clip.is_empty() || color.a == 0 {
                    continue;
                }
                let tx1 = *x1 + ox;
                let ty1 = *y1 + oy;
                let tx2 = *x2 + ox;
                let ty2 = *y2 + oy;
                let min_y = ty1.min(ty2) - *thickness;
                let max_y = ty1.max(ty2) + *thickness;
                if max_y < clip.y0 as f32 || min_y > clip.y1 as f32 {
                    continue;
                }
                fb.draw_line(
                    tx1,
                    ty1,
                    tx2,
                    ty2,
                    *thickness,
                    color.to_rgba_bytes(),
                    clip,
                );
            }
        }
    }

    // Draw focus outline around the currently focused form control, if any.
    if let Some(frect) = opts.focused_rect {
        let tx = frect[0] + ox - 1.0;
        let ty = frect[1] + oy - 1.0;
        let tw = frect[2] + 2.0;
        let th = frect[3] + 2.0;
        fb.draw_border(
            tx,
            ty,
            tw,
            th,
            [2.0; 4],
            [[37, 99, 235, 255]; 4],
            [StrokeStyle::Solid; 4],
            base_clip,
        );
    }
}

/// Begin an anti-aliased rounded-rect clip layer.
pub fn begin_rounded_clip(
    fb: &Framebuffer,
    rect: [f32; 4],
    radius: f32,
    clip: ClipRect,
) -> RoundedClipLayer {
    RoundedClipLayer::begin(fb, rect, radius, clip)
}

/// Finish an anti-aliased rounded-rect clip layer.
pub fn end_rounded_clip(fb: &mut Framebuffer, layer: RoundedClipLayer) {
    layer.finish(fb);
}

/// Paint a 9-slice `border-image` into `fb`.
#[allow(clippy::too_many_arguments)]
pub fn paint_border_image_layer(
    fb: &mut Framebuffer,
    box_rect: [f32; 4],
    border_widths: [f32; 4],
    src_rgba: &[u8],
    src_w: u32,
    src_h: u32,
    spec: &BorderImageSpec,
    clip: ClipRect,
) {
    paint_border_image(fb, box_rect, border_widths, src_rgba, src_w, src_h, spec, clip);
}

/// Apply `backdrop-filter` effects to `rect ∩ clip` in `fb`.
pub fn paint_backdrop_filter_layer(
    fb: &mut Framebuffer,
    rect: [f32; 4],
    filters: &[BackdropFilter],
    clip: ClipRect,
) {
    apply_backdrop_filters(fb, rect, filters, clip);
}

/// Composite an isolated group framebuffer onto `fb` using `mode`.
pub fn paint_blend_group_layer(
    fb: &mut Framebuffer,
    group_fb: &Framebuffer,
    dst_x: i32,
    dst_y: i32,
    mode: BlendMode,
    clip: ClipRect,
) {
    composite_isolated_group(fb, group_fb, dst_x, dst_y, mode, clip);
}
