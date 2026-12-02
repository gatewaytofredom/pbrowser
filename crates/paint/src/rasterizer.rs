//! DisplayList software rasterizer.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

use layout::{DrawCmd, FontId, FontSet, LayoutArena, PaintChunk};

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
    /// SVG markup the raster came from; backgrounds re-rasterize it at their tile size.
    pub svg_source: Option<String>,
}

/// Map from image `src` (raw or resolved) to decoded RGBA image.
pub type ImageMap = HashMap<String, PaintImage>;

const DEFAULT_SCALED_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_CACHED_IMAGE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ScaledImageKey {
    src: String,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
}

/// Cache of pre-scaled RGBA8 images keyed by `(src, src_w, src_h, dst_w, dst_h)`
/// so repeated scroll frames can blit scaled images via the 1:1 fast path.
#[derive(Debug, Clone)]
pub struct ScaledImageCache {
    entries: HashMap<ScaledImageKey, PaintImage>,
    total_bytes: usize,
    max_bytes: usize,
}

impl Default for ScaledImageCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ScaledImageCache {
    pub fn new() -> Self {
        Self {
            entries: HashMap::new(),
            total_bytes: 0,
            max_bytes: DEFAULT_SCALED_CACHE_MAX_BYTES,
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }

    fn get_or_scale(
        &mut self,
        src: &str,
        img: &PaintImage,
        dst_w: u32,
        dst_h: u32,
    ) -> Option<&PaintImage> {
        let out_bytes = (dst_w as usize).checked_mul(dst_h as usize)?.checked_mul(4)?;
        if out_bytes == 0 || out_bytes > MAX_CACHED_IMAGE_BYTES {
            return None;
        }
        let key = ScaledImageKey {
            src: src.to_string(),
            src_w: img.width,
            src_h: img.height,
            dst_w,
            dst_h,
        };
        if !self.entries.contains_key(&key) {
            let scaled = scale_rgba_bilinear(img, dst_w, dst_h)?;
            if self.total_bytes.saturating_add(out_bytes) > self.max_bytes {
                self.clear();
            }
            self.total_bytes += out_bytes;
            self.entries.insert(key.clone(), scaled);
        }
        self.entries.get(&key)
    }
}

fn scale_rgba_bilinear(img: &PaintImage, dst_w: u32, dst_h: u32) -> Option<PaintImage> {
    if img.width == 0 || img.height == 0 || dst_w == 0 || dst_h == 0 {
        return None;
    }
    let sw = img.width as usize;
    let sh = img.height as usize;
    let expected = sw.checked_mul(sh)?.checked_mul(4)?;
    if img.rgba.len() < expected {
        return None;
    }
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let mut out = vec![0u8; dw * dh * 4];

    let scale_x = img.width as f32 / dst_w as f32;
    let scale_y = img.height as f32 / dst_h as f32;
    let max_sx = (sw - 1) as f32;
    let max_sy = (sh - 1) as f32;

    let mut x_samples: Vec<(usize, usize, u32)> = Vec::with_capacity(dw);
    for px in 0..dw {
        let fx = ((px as f32 + 0.5) * scale_x - 0.5).clamp(0.0, max_sx);
        let sx0 = fx.floor() as usize;
        let sx1 = (sx0 + 1).min(sw - 1);
        let tx_fp = (((fx - sx0 as f32) * 256.0).round() as u32).min(256);
        x_samples.push((sx0 * 4, sx1 * 4, tx_fp));
    }

    for py in 0..dh {
        let fy = ((py as f32 + 0.5) * scale_y - 0.5).clamp(0.0, max_sy);
        let sy0 = fy.floor() as usize;
        let sy1 = (sy0 + 1).min(sh - 1);
        let ty_fp = (((fy - sy0 as f32) * 256.0).round() as u32).min(256);
        let ity_fp = 256 - ty_fp;

        let row0 = &img.rgba[sy0 * sw * 4..(sy0 + 1) * sw * 4];
        let row1 = &img.rgba[sy1 * sw * 4..(sy1 + 1) * sw * 4];
        let dst_row = &mut out[py * dw * 4..(py + 1) * dw * 4];

        for (dst_px, &(i0, i1, tx_fp)) in dst_row.chunks_exact_mut(4).zip(x_samples.iter()) {
            let itx_fp = 256 - tx_fp;
            let w00 = itx_fp * ity_fp;
            let w10 = tx_fp * ity_fp;
            let w01 = itx_fp * ty_fp;
            let w11 = tx_fp * ty_fp;

            dst_px[0] = ((row0[i0] as u32 * w00
                + row0[i1] as u32 * w10
                + row1[i0] as u32 * w01
                + row1[i1] as u32 * w11
                + 32768)
                >> 16) as u8;
            dst_px[1] = ((row0[i0 + 1] as u32 * w00
                + row0[i1 + 1] as u32 * w10
                + row1[i0 + 1] as u32 * w01
                + row1[i1 + 1] as u32 * w11
                + 32768)
                >> 16) as u8;
            dst_px[2] = ((row0[i0 + 2] as u32 * w00
                + row0[i1 + 2] as u32 * w10
                + row1[i0 + 2] as u32 * w01
                + row1[i1 + 2] as u32 * w11
                + 32768)
                >> 16) as u8;
            dst_px[3] = ((row0[i0 + 3] as u32 * w00
                + row0[i1 + 3] as u32 * w10
                + row1[i0 + 3] as u32 * w01
                + row1[i1 + 3] as u32 * w11
                + 32768)
                >> 16) as u8;
        }
    }

    Some(PaintImage {
        width: dst_w,
        height: dst_h,
        rgba: out,
        svg_source: None,
    })
}

/// Per-command-category timing and culling statistics collected by `paint_display_list_profiled`.
#[derive(Debug, Clone, Default)]
pub struct CmdStats {
    pub count: u64,
    pub culled: u64,
    pub total_ns: u64,
    pub max_ns: u64,
}

impl CmdStats {
    pub fn record(&mut self, ns: u64, culled: bool) {
        self.count += 1;
        if culled {
            self.culled += 1;
        }
        self.total_ns += ns;
        if ns > self.max_ns {
            self.max_ns = ns;
        }
    }

    pub fn merge(&mut self, other: &Self) {
        self.count += other.count;
        self.culled += other.culled;
        self.total_ns += other.total_ns;
        if other.max_ns > self.max_ns {
            self.max_ns = other.max_ns;
        }
    }
}

/// Sample of an individual slow draw command (>= 0.25ms).
#[derive(Debug, Clone, Default)]
pub struct SlowCmdSample {
    pub kind: &'static str,
    pub us: f64,
    pub rect: [f32; 4],
    pub detail: String,
}

/// Detailed per-command profiling breakdown for a single `paint_display_list_profiled` call.
#[derive(Debug, Clone, Default)]
pub struct PaintProfile {
    pub canvas_clear_ns: u64,
    /// Display-list chunks skipped wholesale because they were off-screen.
    pub chunks_skipped: u64,
    pub push_clip: CmdStats,
    pub push_rounded_clip: CmdStats,
    pub pop_rounded_clip: CmdStats,
    pub fill_rect: CmdStats,
    pub background_image: CmdStats,
    pub border_rect: CmdStats,
    pub draw_text: CmdStats,
    pub draw_svg: CmdStats,
    pub draw_image: CmdStats,
    pub draw_line: CmdStats,
    pub outline_rect: CmdStats,
    pub slow_cmds: Vec<SlowCmdSample>,
}

impl PaintProfile {
    pub fn merge(&mut self, other: &Self) {
        self.canvas_clear_ns += other.canvas_clear_ns;
        self.chunks_skipped += other.chunks_skipped;
        self.push_clip.merge(&other.push_clip);
        self.push_rounded_clip.merge(&other.push_rounded_clip);
        self.pop_rounded_clip.merge(&other.pop_rounded_clip);
        self.fill_rect.merge(&other.fill_rect);
        self.background_image.merge(&other.background_image);
        self.border_rect.merge(&other.border_rect);
        self.draw_text.merge(&other.draw_text);
        self.draw_svg.merge(&other.draw_svg);
        self.draw_image.merge(&other.draw_image);
        self.draw_line.merge(&other.draw_line);
        self.outline_rect.merge(&other.outline_rect);
        for s in &other.slow_cmds {
            if self.slow_cmds.len() < 128 {
                self.slow_cmds.push(s.clone());
            }
        }
    }
}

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

struct RasterState {
    base_clip: ClipRect,
    doc_ox: f32,
    doc_oy: f32,
    fixed_ox: f32,
    fixed_oy: f32,
    clip_stack: Vec<ClipRect>,
    fixed_clip_stack: Vec<ClipRect>,
    fixed_depth: u32,
    rounded_clip_stack: Vec<(RoundedClipLayer, bool)>,
    non_fixed_rounded_depth: usize,
    capturing_fixed_depth: u32,
    deferred_fixed_cmds: Vec<DrawCmd>,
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
    let mut local_scaled_cache = ScaledImageCache::new();
    paint_display_list_cached(
        fb,
        layout,
        fonts,
        images,
        glyph_cache,
        &mut local_scaled_cache,
        opts,
    );
}

static CHUNK_SKIPPING: AtomicBool = AtomicBool::new(true);

/// Enables or disables off-screen chunk skipping (on by default); used to verify that skipping
/// never changes the rendered pixels.
pub fn set_chunk_skipping(enabled: bool) {
    CHUNK_SKIPPING.store(enabled, Ordering::Relaxed);
}

/// Viewport-relative bounding boxes of each top-level `position: fixed` layer in the display
/// list (conservative: ancestor clips are ignored, text height is estimated).
pub fn fixed_layer_bounds(layout: &LayoutArena, viewport_width: f32) -> Vec<ClipRect> {
    fn grow(acc: &mut Option<[f32; 4]>, r: [f32; 4]) {
        if r[2] <= 0.0 && r[3] <= 0.0 {
            return;
        }
        let (x1, y1) = (r[0] + r[2], r[1] + r[3]);
        *acc = Some(match *acc {
            None => [r[0], r[1], x1, y1],
            Some(a) => [a[0].min(r[0]), a[1].min(r[1]), a[2].max(x1), a[3].max(y1)],
        });
    }
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut acc: Option<[f32; 4]> = None;
    for cmd in &layout.display_list {
        match cmd {
            DrawCmd::PushFixedLayer => depth += 1,
            DrawCmd::PopFixedLayer => {
                depth = depth.saturating_sub(1);
                if depth == 0
                    && let Some(b) = acc.take()
                {
                    out.push(ClipRect::new(
                        b[0].floor() as i32,
                        b[1].floor() as i32,
                        b[2].ceil() as i32,
                        b[3].ceil() as i32,
                    ));
                }
            }
            _ if depth == 0 => {}
            other => {
                if let Some(mut r) = other.bounds() {
                    if !r[2].is_finite() {
                        r[2] = (viewport_width - r[0]).max(0.0);
                    }
                    grow(&mut acc, r);
                }
            }
        }
    }
    out
}

/// Screen regions that must be repainted after `Framebuffer::scroll_vertical(.., delta)` on a
/// page with fixed layers: each fixed layer's rect plus the ghost its old pixels left behind
/// (`delta` rows up/down). `origin_y` offsets viewport-relative rects into framebuffer rows.
pub fn fixed_repaint_regions(
    fixed: &[ClipRect],
    delta: i32,
    origin_y: i32,
    vp_clip: ClipRect,
) -> Vec<ClipRect> {
    fixed
        .iter()
        .map(|r| {
            let (y0, y1) = (r.y0 + origin_y, r.y1 + origin_y);
            ClipRect::new(r.x0, y0.min(y0 - delta), r.x1, y1.max(y1 - delta)).intersect(vp_clip)
        })
        .filter(|r| !r.is_empty())
        .collect()
}

/// Rasterize `layout.display_list` into `fb`, reusing `scaled_cache` across frames.
pub fn paint_display_list_cached(
    fb: &mut Framebuffer,
    layout: &LayoutArena,
    fonts: &FontSet,
    images: &ImageMap,
    glyph_cache: &mut GlyphCache,
    scaled_cache: &mut ScaledImageCache,
    opts: PaintOptions,
) {
    paint_display_list_inner(
        fb,
        layout,
        fonts,
        images,
        glyph_cache,
        scaled_cache,
        opts,
        None,
    );
}

/// Rasterize `layout.display_list` into `fb` while recording per-command profiling stats.
pub fn paint_display_list_profiled(
    fb: &mut Framebuffer,
    layout: &LayoutArena,
    fonts: &FontSet,
    images: &ImageMap,
    glyph_cache: &mut GlyphCache,
    scaled_cache: &mut ScaledImageCache,
    opts: PaintOptions,
    profile: &mut PaintProfile,
) {
    paint_display_list_inner(
        fb,
        layout,
        fonts,
        images,
        glyph_cache,
        scaled_cache,
        opts,
        Some(profile),
    );
}

#[allow(clippy::too_many_arguments)]
fn paint_display_list_inner(
    fb: &mut Framebuffer,
    layout: &LayoutArena,
    fonts: &FontSet,
    images: &ImageMap,
    glyph_cache: &mut GlyphCache,
    scaled_cache: &mut ScaledImageCache,
    opts: PaintOptions,
    mut profile: Option<&mut PaintProfile>,
) {
    let base_clip = opts
        .viewport_clip
        .map(|c| c.intersect(fb.full_clip()))
        .unwrap_or_else(|| fb.full_clip());
    if base_clip.is_empty() {
        return;
    }

    let clear_t0 = profile.as_ref().map(|_| std::time::Instant::now());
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
    if let (Some(t0), Some(p)) = (clear_t0, profile.as_deref_mut()) {
        p.canvas_clear_ns += t0.elapsed().as_nanos() as u64;
    }

    let doc_ox = opts.viewport_offset_x - opts.scroll_x;
    let doc_oy = opts.viewport_offset_y - opts.scroll_y;

    let mut clip_stack: Vec<ClipRect> = Vec::with_capacity(16);
    clip_stack.push(base_clip);

    let mut state = RasterState {
        base_clip,
        doc_ox,
        doc_oy,
        fixed_ox: opts.viewport_offset_x,
        fixed_oy: opts.viewport_offset_y,
        clip_stack,
        fixed_clip_stack: Vec::with_capacity(4),
        fixed_depth: 0,
        rounded_clip_stack: Vec::with_capacity(4),
        non_fixed_rounded_depth: 0,
        capturing_fixed_depth: 0,
        deferred_fixed_cmds: Vec::new(),
    };

    execute_draw_cmds(
        fb,
        &layout.display_list,
        fonts,
        images,
        glyph_cache,
        scaled_cache,
        &mut state,
        profile.as_deref_mut(),
        if CHUNK_SKIPPING.load(Ordering::Relaxed) { layout.paint_chunks() } else { &[] },
    );

    if !state.deferred_fixed_cmds.is_empty() {
        state.non_fixed_rounded_depth = 0;
        state.capturing_fixed_depth = 0;
        let deferred = std::mem::take(&mut state.deferred_fixed_cmds);
        execute_draw_cmds(
            fb,
            &deferred,
            fonts,
            images,
            glyph_cache,
            scaled_cache,
            &mut state,
            profile,
            &[],
        );
    }

    // Draw focus outline around the currently focused form control, if any.
    if let Some(frect) = opts.focused_rect {
        let tx = frect[0] + doc_ox - 1.0;
        let ty = frect[1] + doc_oy - 1.0;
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

#[allow(clippy::too_many_arguments)]
fn execute_draw_cmds(
    fb: &mut Framebuffer,
    cmds: &[DrawCmd],
    fonts: &FontSet,
    images: &ImageMap,
    glyph_cache: &mut GlyphCache,
    scaled_cache: &mut ScaledImageCache,
    state: &mut RasterState,
    mut profile: Option<&mut PaintProfile>,
    chunks: &[PaintChunk],
) {
    let base_clip = state.base_clip;

    let mut iter = cmds.iter().enumerate();
    let mut next_chunk = 0usize;
    while let Some((idx, cmd)) = iter.next() {
        // Off-screen skipping: at a chunk start, jump over a whole state-neutral chunk whose
        // document-space extent lies outside the viewport clip.
        if let Some(chunk) = chunks.get(next_chunk)
            && chunk.start == idx
        {
            next_chunk += 1;
            if chunk.skippable
                && state.fixed_depth == 0
                && state.capturing_fixed_depth == 0
                && (chunk.y1 + state.doc_oy < base_clip.y0 as f32
                    || chunk.y0 + state.doc_oy > base_clip.y1 as f32)
            {
                if let Some(p) = profile.as_deref_mut() {
                    p.chunks_skipped += 1;
                }
                // The first command was consumed above; drop the rest of the chunk.
                iter.nth((chunk.end - chunk.start).saturating_sub(2));
                continue;
            }
        }
        if state.capturing_fixed_depth > 0 {
            match cmd {
                DrawCmd::PushFixedLayer => {
                    state.capturing_fixed_depth += 1;
                }
                DrawCmd::PopFixedLayer => {
                    state.capturing_fixed_depth = state.capturing_fixed_depth.saturating_sub(1);
                }
                _ => {}
            }
            state.deferred_fixed_cmds.push(cmd.clone());
            continue;
        }
        if state.non_fixed_rounded_depth > 0
            && state.fixed_depth == 0
            && matches!(cmd, DrawCmd::PushFixedLayer)
        {
            state.capturing_fixed_depth = 1;
            state.deferred_fixed_cmds.push(DrawCmd::PushFixedLayer);
            continue;
        }

        let in_fixed = state.fixed_depth > 0;
        let (ox, oy) = if in_fixed {
            (state.fixed_ox, state.fixed_oy)
        } else {
            (state.doc_ox, state.doc_oy)
        };
        let clip = if in_fixed {
            *state.fixed_clip_stack.last().unwrap_or(&base_clip)
        } else {
            *state.clip_stack.last().unwrap_or(&base_clip)
        };
        let cmd_t0 = profile.as_ref().map(|_| std::time::Instant::now());
        let mut was_culled = false;
        match cmd {
            DrawCmd::PushFixedLayer => {
                if state.fixed_depth == 0 {
                    state.fixed_clip_stack.clear();
                    state.fixed_clip_stack.push(base_clip);
                }
                state.fixed_depth += 1;
            }
            DrawCmd::PopFixedLayer => {
                state.fixed_depth = state.fixed_depth.saturating_sub(1);
                if state.fixed_depth == 0 {
                    state.fixed_clip_stack.clear();
                }
            }
            DrawCmd::PushClip { rect } => {
                let tx = rect[0] + ox;
                let ty = rect[1] + oy;
                let next = ClipRect::new(
                    tx.round() as i32,
                    ty.round() as i32,
                    (tx + rect[2]).round() as i32,
                    (ty + rect[3]).round() as i32,
                )
                .intersect(clip);
                if in_fixed {
                    state.fixed_clip_stack.push(next);
                } else {
                    state.clip_stack.push(next);
                }
            }
            DrawCmd::PopClip => {
                let active_stack = if in_fixed {
                    &mut state.fixed_clip_stack
                } else {
                    &mut state.clip_stack
                };
                if active_stack.len() > 1 {
                    active_stack.pop();
                }
            }
            DrawCmd::PushRoundedClip { rect, radii } => {
                let tx = rect[0] + ox;
                let ty = rect[1] + oy;
                let layer = begin_rounded_clip(fb, [tx, ty, rect[2], rect[3]], *radii, clip);
                state.rounded_clip_stack.push((layer, in_fixed));
                if !in_fixed {
                    state.non_fixed_rounded_depth += 1;
                }
                let next = ClipRect::new(
                    tx.round() as i32,
                    ty.round() as i32,
                    (tx + rect[2]).round() as i32,
                    (ty + rect[3]).round() as i32,
                )
                .intersect(clip);
                if in_fixed {
                    state.fixed_clip_stack.push(next);
                } else {
                    state.clip_stack.push(next);
                }
            }
            DrawCmd::PopRoundedClip => {
                let active_stack = if in_fixed {
                    &mut state.fixed_clip_stack
                } else {
                    &mut state.clip_stack
                };
                if active_stack.len() > 1 {
                    active_stack.pop();
                }
                if let Some((layer, layer_fixed)) = state.rounded_clip_stack.pop() {
                    end_rounded_clip(fb, layer);
                    if !layer_fixed {
                        state.non_fixed_rounded_depth =
                            state.non_fixed_rounded_depth.saturating_sub(1);
                        if state.non_fixed_rounded_depth == 0
                            && !state.deferred_fixed_cmds.is_empty()
                        {
                            let deferred = std::mem::take(&mut state.deferred_fixed_cmds);
                            execute_draw_cmds(
                                fb,
                                &deferred,
                                fonts,
                                images,
                                glyph_cache,
                                scaled_cache,
                                state,
                                profile.as_deref_mut(),
                                &[],
                            );
                        }
                    }
                }
            }
            DrawCmd::FillRect {
                rect,
                color,
                border_radius,
            } => {
                if clip.is_empty() || color.a == 0 {
                    was_culled = true;
                } else {
                let tx = rect[0] + ox;
                let ty = rect[1] + oy;
                if ty + rect[3] <= clip.y0 as f32
                    || ty >= clip.y1 as f32
                    || tx + rect[2] <= clip.x0 as f32
                    || tx >= clip.x1 as f32
                {
                    was_culled = true;
                } else if border_radius.iter().any(|&r| r > 0) {
                    fb.fill_rounded_rect(
                        tx,
                        ty,
                        rect[2],
                        rect[3],
                        border_radius.map(|r| r as f32),
                        color.to_rgba_bytes(),
                        clip,
                    );
                } else {
                    fb.fill_rect(tx, ty, rect[2], rect[3], color.to_rgba_bytes(), clip);
                }
                }
            }
            DrawCmd::BackgroundImage {
                rect,
                bg,
                border_radius,
            } => {
                if clip.is_empty() || rect[2] <= 0.0 || rect[3] <= 0.0 {
                    was_culled = true;
                } else {
                    let tx = rect[0] + ox;
                    let ty = rect[1] + oy;
                    if ty + rect[3] <= clip.y0 as f32
                        || ty >= clip.y1 as f32
                        || tx + rect[2] <= clip.x0 as f32
                        || tx >= clip.x1 as f32
                    {
                        was_culled = true;
                    } else {
                        let radii = border_radius.map(|r| r as f32);
                        let layer = if radii.iter().any(|&r| r > 0.0) {
                            Some(begin_rounded_clip(fb, [tx, ty, rect[2], rect[3]], radii, clip))
                        } else {
                            None
                        };
                        crate::background::paint_background_image(
                            fb,
                            [tx, ty, rect[2], rect[3]],
                            bg,
                            images,
                            clip,
                        );
                        if let Some(layer) = layer {
                            end_rounded_clip(fb, layer);
                        }
                    }
                }
            }
            DrawCmd::BorderRect {
                rect,
                widths,
                styles: border_styles,
                color,
                border_radius,
            } => {
                if clip.is_empty() || color.a == 0 {
                    was_culled = true;
                } else {
                let tx = rect[0] + ox;
                let ty = rect[1] + oy;
                if ty + rect[3] <= clip.y0 as f32
                    || ty >= clip.y1 as f32
                    || tx + rect[2] <= clip.x0 as f32
                    || tx >= clip.x1 as f32
                {
                    was_culled = true;
                } else {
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
                if border_radius.iter().any(|&r| r > 0) {
                    fb.draw_rounded_border(
                        tx,
                        ty,
                        rect[2],
                        rect[3],
                        *widths,
                        [rgba; 4],
                        styles,
                        border_radius.map(|r| r as f32),
                        clip,
                    );
                } else {
                    fb.draw_border(tx, ty, rect[2], rect[3], *widths, [rgba; 4], styles, clip);
                }
                }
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
                width,
                letter_spacing,
            } => {
                if clip.is_empty() || color.a == 0 || text.is_empty() {
                    was_culled = true;
                } else {
                let tx = *x + ox;
                let tb = *baseline + oy;
                // Quick vertical & horizontal culling.
                // O(1) left-edge cull: a run ending (plus one em of glyph overhang slack) before
                // the clip's left edge draws nothing, e.g. `text-indent: -999em` image replacement.
                if tb + *font_size * 0.5 < clip.y0 as f32
                    || tb - *font_size * 1.3 > clip.y1 as f32
                    || tx > clip.x1 as f32
                    || tx + *width + *font_size < clip.x0 as f32
                {
                    was_culled = true;
                } else {
                // Draw each same-face segment with its own face: the primary Liberation face
                // where it has the glyph, DejaVu otherwise (see `FontSet::glyph_face`).
                let mut cursor = tx;
                let mut seg_start = 0usize;
                let mut seg_face = fonts.glyph_face(*font_id, ' ');
                for (i, ch) in text.char_indices() {
                    let face = fonts.glyph_face(*font_id, ch);
                    if face.1 != seg_face.1 {
                        if let Some(font) = seg_face.0 {
                            cursor += glyph_cache.draw_text_spaced(
                                fb,
                                font,
                                seg_face.1,
                                &text[seg_start..i],
                                cursor,
                                tb,
                                *font_size,
                                color.to_rgba_bytes(),
                                clip,
                                *letter_spacing,
                            );
                        }
                        seg_start = i;
                        seg_face = face;
                    }
                }
                if let Some(font) = seg_face.0 {
                    glyph_cache.draw_text_spaced(
                        fb,
                        font,
                        seg_face.1,
                        &text[seg_start..],
                        cursor,
                        tb,
                        *font_size,
                        color.to_rgba_bytes(),
                        clip,
                        *letter_spacing,
                    );
                }
                }
                }
            }
            DrawCmd::DrawSvg {
                rect,
                xml,
                current_color,
            } => {
                if clip.is_empty() || rect[2] <= 0.0 || rect[3] <= 0.0 {
                    was_culled = true;
                } else {
                let tx = rect[0] + ox;
                let ty = rect[1] + oy;
                if ty + rect[3] <= clip.y0 as f32
                    || ty >= clip.y1 as f32
                    || tx + rect[2] <= clip.x0 as f32
                    || tx >= clip.x1 as f32
                {
                    was_culled = true;
                } else {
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
                }
            }
            DrawCmd::DrawImage {
                rect,
                src,
                alt,
                node_id: _,
            } => {
                if clip.is_empty() {
                    was_culled = true;
                } else {
                let tx = rect[0] + ox;
                let ty = rect[1] + oy;
                let w = rect[2];
                let h = rect[3];
                if ty + h <= clip.y0 as f32
                    || ty >= clip.y1 as f32
                    || tx + w <= clip.x0 as f32
                    || tx >= clip.x1 as f32
                {
                    was_culled = true;
                } else if let Some(img) = images.get(src.as_str()) {
                    let tw = w.round().max(0.0) as u32;
                    let th = h.round().max(0.0) as u32;
                    if tw > 0
                        && th > 0
                        && (tw != img.width || th != img.height)
                        && let Some(scaled) = scaled_cache.get_or_scale(src.as_str(), img, tw, th)
                    {
                        fb.blit_rgba(
                            tx,
                            ty,
                            scaled.width as f32,
                            scaled.height as f32,
                            scaled.width,
                            scaled.height,
                            &scaled.rgba,
                            clip,
                        );
                    } else {
                        fb.blit_rgba(tx, ty, w, h, img.width, img.height, &img.rgba, clip);
                    }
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
                    was_culled = true;
                } else {
                let tx1 = *x1 + ox;
                let ty1 = *y1 + oy;
                let tx2 = *x2 + ox;
                let ty2 = *y2 + oy;
                let min_y = ty1.min(ty2) - *thickness;
                let max_y = ty1.max(ty2) + *thickness;
                if max_y < clip.y0 as f32 || min_y > clip.y1 as f32 {
                    was_culled = true;
                } else {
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
            DrawCmd::OutlineRect {
                rect,
                width,
                style,
                color,
                offset,
                border_radius,
            } => {
                if clip.is_empty() || color.a == 0 || *width <= 0.0 {
                    was_culled = true;
                } else {
                let outset = *offset + *width;
                let ow = rect[2] + 2.0 * outset;
                let oh = rect[3] + 2.0 * outset;
                if ow <= 0.0 || oh <= 0.0 {
                    was_culled = true;
                } else {
                let tx = rect[0] + ox - outset;
                let ty = rect[1] + oy - outset;
                if ty + oh <= clip.y0 as f32
                    || ty >= clip.y1 as f32
                    || tx + ow <= clip.x0 as f32
                    || tx >= clip.x1 as f32
                {
                    was_culled = true;
                } else {
                let stroke = match style {
                    css::BorderStyle::None | css::BorderStyle::Hidden => {
                        was_culled = true;
                        StrokeStyle::None
                    }
                    css::BorderStyle::Double => StrokeStyle::Double,
                    css::BorderStyle::Dashed => StrokeStyle::Dashed,
                    css::BorderStyle::Dotted => StrokeStyle::Dotted,
                    _ => StrokeStyle::Solid,
                };
                if !was_culled {
                let rgba = color.to_rgba_bytes();
                let radii = border_radius.map(|r| {
                    (r as f32 + outset).clamp(0.0, (ow * 0.5).min(oh * 0.5))
                });
                if radii.iter().any(|&r| r > 0.5) && border_radius.iter().any(|&r| r > 0) {
                    fb.draw_rounded_border(
                        tx,
                        ty,
                        ow,
                        oh,
                        [*width; 4],
                        [rgba; 4],
                        [stroke; 4],
                        radii,
                        clip,
                    );
                } else {
                    fb.draw_border(
                        tx,
                        ty,
                        ow,
                        oh,
                        [*width; 4],
                        [rgba; 4],
                        [stroke; 4],
                        clip,
                    );
                }
                }
                }
                }
                }
            }
        }
        if let (Some(t0), Some(p)) = (cmd_t0, profile.as_deref_mut()) {
            let ns = t0.elapsed().as_nanos() as u64;
            let (stats, kind, rect, detail) = match cmd {
                DrawCmd::PushClip { rect } => (&mut p.push_clip, "PushClip", *rect, String::new()),
                DrawCmd::PushRoundedClip { rect, .. } => {
                    (&mut p.push_rounded_clip, "PushRoundedClip", *rect, String::new())
                }
                DrawCmd::PopRoundedClip => {
                    (&mut p.pop_rounded_clip, "PopRoundedClip", [0.0; 4], String::new())
                }
                DrawCmd::FillRect { rect, .. } => (&mut p.fill_rect, "FillRect", *rect, String::new()),
                DrawCmd::BackgroundImage { rect, bg, .. } => {
                    let desc = match &bg.image {
                        css::BackgroundImage::LinearGradient(_) => "linear-gradient".to_string(),
                        css::BackgroundImage::RadialGradient(_) => "radial-gradient".to_string(),
                        css::BackgroundImage::Url(u) => {
                            let s: &str = u.as_ref();
                            s.chars().take(60).collect()
                        }
                        css::BackgroundImage::None => "none".to_string(),
                    };
                    (&mut p.background_image, "BackgroundImage", *rect, desc)
                }
                DrawCmd::BorderRect { rect, .. } => {
                    (&mut p.border_rect, "BorderRect", *rect, String::new())
                }
                DrawCmd::DrawText { x, y, width, text, .. } => (
                    &mut p.draw_text,
                    "DrawText",
                    [*x, *y, *width, 0.0],
                    text.chars().take(40).collect(),
                ),
                DrawCmd::DrawSvg { rect, xml, .. } => (
                    &mut p.draw_svg,
                    "DrawSvg",
                    *rect,
                    format!("svg_bytes={}", xml.len()),
                ),
                DrawCmd::DrawImage { rect, src, .. } => (
                    &mut p.draw_image,
                    "DrawImage",
                    *rect,
                    src.chars().take(60).collect(),
                ),
                DrawCmd::DrawLine { x1, y1, x2, y2, .. } => (
                    &mut p.draw_line,
                    "DrawLine",
                    [*x1, *y1, *x2 - *x1, *y2 - *y1],
                    String::new(),
                ),
                DrawCmd::OutlineRect { rect, .. } => {
                    (&mut p.outline_rect, "OutlineRect", *rect, String::new())
                }
                DrawCmd::PushFixedLayer | DrawCmd::PopFixedLayer | DrawCmd::PopClip => {
                    (&mut p.push_clip, "PushPopMeta", [0.0; 4], String::new())
                }
            };
            stats.record(ns, was_culled);
            if ns >= 250_000 && p.slow_cmds.len() < 64 {
                p.slow_cmds.push(SlowCmdSample {
                    kind,
                    us: ns as f64 / 1000.0,
                    rect,
                    detail,
                });
            }
        }
    }
}

/// Begin an anti-aliased rounded-rect clip layer.
pub fn begin_rounded_clip(
    fb: &Framebuffer,
    rect: [f32; 4],
    radii: [f32; 4],
    clip: ClipRect,
) -> RoundedClipLayer {
    RoundedClipLayer::begin(fb, rect, radii, clip)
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

#[cfg(test)]
mod fixed_layer_tests {
    use super::*;
    use css::Color;

    fn fill(rect: [f32; 4]) -> DrawCmd {
        DrawCmd::FillRect { rect, color: Color::default(), border_radius: [0; 4] }
    }

    #[test]
    fn bounds_cover_each_top_level_fixed_layer_only() {
        let mut arena = LayoutArena::new(0, 800.0, 600.0);
        arena.display_list = vec![
            fill([0.0, 500.0, 50.0, 50.0]), // in-flow: ignored
            DrawCmd::PushFixedLayer,
            fill([0.0, 0.0, 800.0, 48.0]),
            DrawCmd::PushFixedLayer, // nested layers merge into the outer one
            fill([10.0, 10.0, 100.0, 60.0]),
            DrawCmd::PopFixedLayer,
            DrawCmd::PopFixedLayer,
            DrawCmd::PushFixedLayer,
            fill([700.0, 300.0, 100.0, 100.0]),
            DrawCmd::PopFixedLayer,
        ];
        assert_eq!(
            fixed_layer_bounds(&arena, 800.0),
            vec![ClipRect::new(-4, -4, 804, 74), ClipRect::new(696, 296, 804, 404)] // 4px AA slack
        );
    }

    #[test]
    fn repaint_regions_include_ghost_of_old_position() {
        let vp = ClipRect::new(0, 30, 800, 630);
        let fixed = [ClipRect::new(0, 0, 800, 48), ClipRect::new(700, 300, 800, 400)];
        // Scrolled down 100px: pixels moved up, so the old copy of each layer is 100px higher.
        let regions = fixed_repaint_regions(&fixed, 100, 30, vp);
        assert_eq!(regions, vec![ClipRect::new(0, 30, 800, 78), ClipRect::new(700, 230, 800, 430)]);
        // Scrolled up 100px: the ghost is 100px lower.
        let regions = fixed_repaint_regions(&fixed, -100, 30, vp);
        assert_eq!(regions[0], ClipRect::new(0, 30, 800, 178));
    }

    #[test]
    fn chunk_index_cuts_only_outside_clips_and_flags_unsafe_chunks() {
        use layout::{PAINT_CHUNK_LEN, build_paint_chunks};
        let mut cmds = Vec::new();
        // Chunk 0: plain fills at y = 0..~100 (long enough to close).
        cmds.extend((0..PAINT_CHUNK_LEN).map(|i| fill([0.0, (i % 100) as f32, 10.0, 1.0])));
        // Chunk 1: a clip pair that straddles the minimum length must stay in one chunk.
        cmds.extend((0..PAINT_CHUNK_LEN - 1).map(|_| fill([0.0, 5000.0, 10.0, 10.0])));
        cmds.push(DrawCmd::PushClip { rect: [0.0, 5000.0, 10.0, 10.0] });
        cmds.push(fill([0.0, 5000.0, 10.0, 10.0]));
        cmds.push(DrawCmd::PopClip);
        // Chunk 2: contains a fixed layer.
        cmds.extend((0..PAINT_CHUNK_LEN - 2).map(|_| fill([0.0, 9000.0, 10.0, 10.0])));
        cmds.push(DrawCmd::PushFixedLayer);
        cmds.push(DrawCmd::PopFixedLayer);
        let chunks = build_paint_chunks(&cmds);
        assert_eq!(chunks.len(), 3);
        assert_eq!((chunks[0].start, chunks[0].end), (0, PAINT_CHUNK_LEN));
        assert!(chunks[0].skippable && chunks[0].y0 < 0.0 && chunks[0].y1 < 110.0);
        assert_eq!(chunks[1].end - chunks[1].start, PAINT_CHUNK_LEN + 2, "clip pair kept whole");
        assert!(chunks[1].skippable && chunks[1].y0 > 4900.0 && chunks[1].y1 < 5100.0);
        assert!(!chunks[2].skippable, "fixed-layer markers must not be skipped");
    }
}
