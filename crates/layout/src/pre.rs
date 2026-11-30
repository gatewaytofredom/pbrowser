//! Preformatted Formatting Context (`PreFC`): handles `<pre>` and `white-space: pre | pre-wrap`.
//!
//! Preserves spaces, expands `\t` to 8-space tab stops, splits on `\n`/`\r\n`,
//! and maintains monospace glyph alignment without collapsing whitespace.

use core_arena::{NodeId, NodeKind};
use css::{Color, TextDecoration, Visibility, WhiteSpace};

use crate::display_list::DrawCmd;
use crate::fc::{
    BoxEdges, FormattingContext, IntrinsicSizes, LayoutConstraints, LayoutContext, LayoutOutput,
    MAX_LAYOUT_DEPTH, apply_opacity, resolve_block_horizontal, resolve_final_content_height,
};
use crate::fonts::FontId;

const TAB_STOP: usize = 8;

/// Preformatted text formatting context (`<pre>`, `white-space: pre | pre-wrap`).
#[derive(Copy, Clone, Debug, Default)]
pub struct PreFC;

#[derive(Clone, Debug)]
struct PreSegment {
    node_id: NodeId,
    text: String,
    font_id: FontId,
    font_size: f32,
    line_height: f32,
    color: Color,
    decoration: TextDecoration,
    visible: bool,
}

impl FormattingContext for PreFC {
    fn layout(
        &self,
        ctx: &mut LayoutContext<'_>,
        node: NodeId,
        constraints: LayoutConstraints,
    ) -> LayoutOutput {
        let style = *ctx.styles.box_style(node);
        let inh = *ctx.styles.inherited(node);
        let edges = BoxEdges::resolve(&style, constraints.available_width);
        if ctx.is_visually_hidden_sr_only(node) {
            let rect = [constraints.x + edges.margin_left, constraints.y, 0.0, 0.0];
            ctx.arena.record_node_rect(node, rect);
            return LayoutOutput {
                border_box: rect,
                margin_top: edges.margin_top,
                margin_bottom: edges.margin_bottom,
            };
        }
        let (border_x, content_w) =
            resolve_block_horizontal(&style, &edges, constraints.x, constraints.available_width);
        let border_y = constraints.y;

        let content_x = border_x + edges.left_inset();
        let content_y = border_y + edges.top_inset();
        let border_w = content_w + edges.horizontal_pb();

        // Push the `<pre>` container hit-test box BEFORE its child text runs so reverse-order
        // hit-testing finds descendant `<a href>` text boxes on top of the container.
        let pre_box_idx = ctx.arena.rects.len();
        ctx.arena.push_box(node, [border_x, border_y, border_w, 0.0]);

        // Reserve display list indices for background/border/clip so they paint before text.
        let bg_idx = if inh.visibility == Visibility::Visible && !style.background_color.is_transparent()
        {
            let idx = ctx.arena.display_list.len();
            ctx.arena.display_list.push(DrawCmd::FillRect {
                rect: [border_x, border_y, border_w, 0.0],
                color: apply_opacity(style.background_color, style.opacity),
                border_radius: style.border_radius,
            });
            Some(idx)
        } else {
            None
        };

        let border_idx = if inh.visibility == Visibility::Visible
            && style.has_visible_border()
            && !style.border_color.is_transparent()
        {
            let idx = ctx.arena.display_list.len();
            ctx.arena.display_list.push(DrawCmd::BorderRect {
                rect: [border_x, border_y, border_w, 0.0],
                widths: [
                    style.border_top_px(),
                    style.border_right_px(),
                    style.border_bottom_px(),
                    style.border_left_px(),
                ],
                styles: style.border_style,
                color: apply_opacity(style.border_color, style.opacity),
                border_radius: style.border_radius,
            });
            Some(idx)
        } else {
            None
        };

        let clip_idx = if ctx.should_clip(node) {
            let idx = ctx.arena.display_list.len();
            ctx.arena.display_list.push(DrawCmd::PushClip {
                rect: [border_x, border_y, border_w, 0.0],
            });
            Some(idx)
        } else {
            None
        };

        // Collect all descendant text segments preserving exact characters.
        let mut raw_segments = Vec::new();
        collect_pre_segments(ctx, node, &mut raw_segments, 0);

        // Split into lines with 8-space tab expansion.
        let lines = build_pre_lines(&raw_segments);
        let wrap = matches!(inh.white_space, WhiteSpace::PreWrap);
        let default_lh = inh.line_height.max(inh.font_size * 1.2);

        let mut cur_y = content_y;
        let mut max_line_w = 0.0f32;

        for line in lines {
            if line.is_empty() {
                cur_y += default_lh;
                continue;
            }
            let line_h = line
                .iter()
                .map(|s| s.line_height)
                .fold(default_lh, f32::max);

            let mut cur_x = content_x;
            for mut seg in line {
                if wrap && content_w > 0.0 {
                    let mut chunk = String::new();
                    let mut chunk_w = 0.0f32;
                    for ch in seg.text.chars() {
                        let cw = ctx.fonts.char_advance(seg.font_id, ch, seg.font_size);
                        if !chunk.is_empty() && (cur_x - content_x) + chunk_w + cw > content_w {
                            emit_pre_run(ctx, &seg, cur_x, cur_y, chunk_w, line_h, std::mem::take(&mut chunk));
                            max_line_w = max_line_w.max((cur_x - content_x) + chunk_w);
                            cur_x = content_x;
                            cur_y += line_h;
                            chunk_w = 0.0;
                        }
                        chunk.push(ch);
                        chunk_w += cw;
                    }
                    if !chunk.is_empty() {
                        emit_pre_run(ctx, &seg, cur_x, cur_y, chunk_w, line_h, chunk);
                        cur_x += chunk_w;
                        max_line_w = max_line_w.max(cur_x - content_x);
                    }
                } else {
                    let text = std::mem::take(&mut seg.text);
                    let w = ctx.fonts.measure_text(seg.font_id, &text, seg.font_size);
                    emit_pre_run(ctx, &seg, cur_x, cur_y, w, line_h, text);
                    cur_x += w;
                    max_line_w = max_line_w.max(cur_x - content_x);
                }
            }
            cur_y += line_h;
        }

        let auto_content_h = (cur_y - content_y).max(0.0);
        let final_content_h =
            resolve_final_content_height(auto_content_h, &style, &edges, constraints.available_height);
        let border_h = final_content_h + edges.vertical_pb();
        let border_box = [border_x, border_y, border_w, border_h];

        // Patch reserved background/border/clip heights.
        if let Some(idx) = bg_idx
            && let DrawCmd::FillRect { rect, .. } = &mut ctx.arena.display_list[idx]
        {
            rect[3] = border_h;
        }
        if let Some(idx) = border_idx
            && let DrawCmd::BorderRect { rect, .. } = &mut ctx.arena.display_list[idx]
        {
            rect[3] = border_h;
        }
        if let Some(idx) = clip_idx {
            if let DrawCmd::PushClip { rect } = &mut ctx.arena.display_list[idx] {
                rect[3] = border_h;
            }
            ctx.arena.display_list.push(DrawCmd::PopClip);
        }

        ctx.arena.rects[pre_box_idx] = border_box;
        ctx.arena.record_node_rect(node, border_box);
        ctx.arena.content_width = ctx.arena.content_width.max(border_x + border_w);

        LayoutOutput {
            border_box,
            margin_top: edges.margin_top,
            margin_bottom: edges.margin_bottom,
        }
    }

    fn measure_intrinsic(&self, ctx: &LayoutContext<'_>, node: NodeId) -> IntrinsicSizes {
        if ctx.is_visually_hidden_sr_only(node) {
            return IntrinsicSizes::default();
        }
        let style = ctx.styles.box_style(node);
        let edges = BoxEdges::resolve(style, 0.0);
        let mut raw_segments = Vec::new();
        collect_pre_segments(ctx, node, &mut raw_segments, 0);
        let lines = build_pre_lines(&raw_segments);

        let mut max_w = 0.0f32;
        for line in lines {
            let lw: f32 = line
                .iter()
                .map(|s| ctx.fonts.measure_text(s.font_id, &s.text, s.font_size))
                .sum();
            max_w = max_w.max(lw);
        }

        let outer = max_w + edges.horizontal_pb() + edges.margin_left + edges.margin_right;
        let min_c = if matches!(ctx.styles.inherited(node).white_space, WhiteSpace::PreWrap) {
            edges.horizontal_pb() + edges.margin_left + edges.margin_right
        } else {
            outer
        };
        IntrinsicSizes {
            min_content: min_c,
            max_content: outer,
        }
    }
}

fn collect_pre_segments(
    ctx: &LayoutContext<'_>,
    node: NodeId,
    out: &mut Vec<PreSegment>,
    depth: u32,
) {
    if depth >= MAX_LAYOUT_DEPTH {
        return;
    }
    for child in ctx.dom.children(node) {
        if ctx.is_not_rendered(child) {
            continue;
        }
        match ctx.dom.kind(child) {
            NodeKind::Text => {
                let raw = ctx.dom.text(child);
                if raw.is_empty() {
                    continue;
                }
                let inh = ctx.styles.inherited(child);
                out.push(PreSegment {
                    node_id: child,
                    text: raw.to_string(),
                    font_id: FontId::from_inherited(inh),
                    font_size: inh.font_size.max(1.0),
                    line_height: inh.line_height.max(inh.font_size * 1.2),
                    color: inh.color,
                    decoration: inh.text_decoration,
                    visible: inh.visibility == Visibility::Visible,
                });
            }
            NodeKind::Element => {
                collect_pre_segments(ctx, child, out, depth + 1);
            }
            NodeKind::Document | NodeKind::Comment => {}
        }
    }
}

/// Splits collected `<pre>` segments on `\n` (and `\r\n`) and expands `\t` to 8-space tab stops.
fn build_pre_lines(segments: &[PreSegment]) -> Vec<Vec<PreSegment>> {
    let mut lines: Vec<Vec<PreSegment>> = vec![Vec::new()];
    let mut col: usize = 0;

    for seg in segments {
        let mut buf = String::new();
        let mut chars = seg.text.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    if !buf.is_empty() {
                        lines.last_mut().unwrap().push(PreSegment {
                            text: std::mem::take(&mut buf),
                            ..seg.clone()
                        });
                    }
                    lines.push(Vec::new());
                    col = 0;
                }
                '\n' => {
                    if !buf.is_empty() {
                        lines.last_mut().unwrap().push(PreSegment {
                            text: std::mem::take(&mut buf),
                            ..seg.clone()
                        });
                    }
                    lines.push(Vec::new());
                    col = 0;
                }
                '\t' => {
                    let spaces = TAB_STOP - (col % TAB_STOP);
                    for _ in 0..spaces {
                        buf.push(' ');
                    }
                    col += spaces;
                }
                _ => {
                    buf.push(ch);
                    col += 1;
                }
            }
        }
        if !buf.is_empty() {
            lines.last_mut().unwrap().push(PreSegment {
                text: buf,
                ..seg.clone()
            });
        }
    }

    lines
}

fn emit_pre_run(
    ctx: &mut LayoutContext<'_>,
    seg: &PreSegment,
    x: f32,
    y: f32,
    width: f32,
    line_h: f32,
    text: String,
) {
    let rect = [x, y, width, line_h];
    ctx.arena.push_box(seg.node_id, rect);
    if !seg.visible || text.is_empty() {
        return;
    }
    let baseline = y + ctx.fonts.baseline_offset(seg.font_id, seg.font_size, line_h);
    ctx.arena.display_list.push(DrawCmd::DrawText {
        x,
        y,
        baseline,
        text,
        font_id: seg.font_id,
        font_size: seg.font_size,
        color: seg.color,
    });
    if seg.decoration == TextDecoration::Underline {
        let uy = baseline + (seg.font_size * 0.12).max(1.5);
        ctx.arena.display_list.push(DrawCmd::DrawLine {
            x1: x,
            y1: uy,
            x2: x + width,
            y2: uy,
            thickness: 1.0,
            color: seg.color,
        });
    }
}
