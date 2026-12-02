//! Preformatted Formatting Context (`PreFC`): handles `<pre>` and `white-space: pre | pre-wrap`.
//!
//! Preserves spaces, expands `\t` to 8-space tab stops, splits on `\n`/`\r\n`,
//! and maintains monospace glyph alignment without collapsing whitespace.

use core_arena::{NodeId, NodeKind, TagId};
use css::{Color, Position, TextDecoration, Visibility, WhiteSpace};

use crate::display_list::DrawCmd;
use crate::fc::{
    BoxEdges, FormattingContext, IntrinsicSizes, LayoutConstraints, LayoutContext, LayoutOutput,
    MAX_LAYOUT_DEPTH, apply_opacity, apply_sticky_offset, apply_subtree_opacity,
    begin_container_clip, clamp_intrinsic_sizes, end_container_clip, resolve_block_horizontal,
    resolve_definite_content_height, resolve_final_content_height, translate_layout_range,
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
        let forced_w = ctx.forced_border_width.take();
        let forced_h = ctx.forced_border_height.take();
        let style = ctx.effective_box_style(node);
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
        let (border_x, content_w) = if let Some(fw) = forced_w {
            let cw = (fw - edges.horizontal_pb()).max(0.0);
            (constraints.x + edges.margin_left, cw)
        } else {
            resolve_block_horizontal(&style, &edges, constraints.x, constraints.available_width)
        };
        let border_y = constraints.y;

        let content_x = border_x + edges.left_inset();
        let content_y = border_y + edges.top_inset();
        let border_w = content_w + edges.horizontal_pb();
        let definite_content_h = if let Some(fh) = forced_h {
            Some((fh - edges.vertical_pb()).max(0.0))
        } else {
            resolve_definite_content_height(&style, &edges, constraints.available_height)
        };

        let rect_start = ctx.arena.rects.len();
        let cmd_start = ctx.arena.display_list.len();

        // Push the `<pre>` container hit-test box BEFORE its child text runs so reverse-order
        // hit-testing finds descendant `<a href>` text boxes on top of the container.
        let pre_box_idx = ctx.arena.rects.len();
        ctx.arena.push_box(node, [border_x, border_y, border_w, 0.0]);
        let child_rect_start = ctx.arena.rects.len();

        // Reserve display list indices for background/border/clip so they paint before text.
        let bg_idx = if inh.visibility == Visibility::Visible
            && style.opacity > 0
            && !style.background_color.is_transparent()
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

        let bg_img_idx = if inh.visibility == Visibility::Visible
            && style.opacity > 0
            && let Some(bg) = ctx.styles.background(node)
        {
            let idx = ctx.arena.display_list.len();
            ctx.arena.display_list.push(DrawCmd::BackgroundImage {
                rect: [border_x, border_y, border_w, 0.0],
                bg: Box::new(bg.clone()),
                border_radius: style.border_radius,
            });
            Some(idx)
        } else {
            None
        };

        let border_idx = if inh.visibility == Visibility::Visible
            && style.opacity > 0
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

        let clip_state = begin_container_clip(
            ctx,
            node,
            &style,
            &edges,
            [border_x, border_y, border_w, 0.0],
            definite_content_h,
            child_rect_start,
        );
        let children_cmd_start = ctx.arena.display_list.len();

        // Collect all descendant text segments preserving exact characters, block lines, and `<br>`.
        let mut raw_segments = Vec::new();
        let mut need_nl = false;
        collect_pre_segments(ctx, node, &mut raw_segments, 0, false, &mut need_nl);

        // Split into lines with 8-space tab expansion.
        let lines = build_pre_lines(&raw_segments);
        let wrap = matches!(inh.white_space, WhiteSpace::PreWrap);
        let default_lh = inh.line_height.max(inh.font_size * 1.2);

        let mut cur_y = content_y;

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
                    let is_break_all =
                        ctx.styles.text_wrap(seg.node_id).word_break == css::WordBreak::BreakAll;
                    let mut line_buf = String::new();
                    let mut line_buf_w = 0.0f32;
                    let mut bytes = seg.text.as_str();
                    while !bytes.is_empty() {
                        let first_is_space = bytes.starts_with(' ');
                        let tok_end = bytes
                            .char_indices()
                            .find(|&(_, ch)| (ch == ' ') != first_is_space)
                            .map(|(i, _)| i)
                            .unwrap_or(bytes.len());
                        let tok = &bytes[..tok_end];
                        bytes = &bytes[tok_end..];

                        if first_is_space {
                            for ch in tok.chars() {
                                let cw = ctx.fonts.char_advance(seg.font_id, ch, seg.font_size);
                                if (!line_buf.is_empty() || cur_x > content_x)
                                    && (cur_x - content_x) + line_buf_w + cw > content_w
                                {
                                    if !line_buf.is_empty() {
                                        emit_pre_run(
                                            ctx,
                                            &seg,
                                            cur_x,
                                            cur_y,
                                            line_buf_w,
                                            line_h,
                                            std::mem::take(&mut line_buf),
                                        );
                                        line_buf_w = 0.0;
                                    }
                                    cur_x = content_x;
                                    cur_y += line_h;
                                }
                                line_buf.push(ch);
                                line_buf_w += cw;
                            }
                        } else {
                            let tok_w = ctx.fonts.measure_text(seg.font_id, tok, seg.font_size);
                            if !is_break_all
                                && (cur_x - content_x) + line_buf_w > 0.0
                                && (cur_x - content_x) + line_buf_w + tok_w > content_w
                            {
                                if !line_buf.is_empty() {
                                    emit_pre_run(
                                        ctx,
                                        &seg,
                                        cur_x,
                                        cur_y,
                                        line_buf_w,
                                        line_h,
                                        std::mem::take(&mut line_buf),
                                    );
                                    line_buf_w = 0.0;
                                }
                                cur_x = content_x;
                                cur_y += line_h;
                            }
                            if !is_break_all
                                && (cur_x - content_x) + line_buf_w + tok_w <= content_w
                            {
                                line_buf.push_str(tok);
                                line_buf_w += tok_w;
                            } else {
                                for ch in tok.chars() {
                                    let cw =
                                        ctx.fonts.char_advance(seg.font_id, ch, seg.font_size);
                                    if (!line_buf.is_empty() || cur_x > content_x)
                                        && (cur_x - content_x) + line_buf_w + cw > content_w
                                    {
                                        if !line_buf.is_empty() {
                                            emit_pre_run(
                                                ctx,
                                                &seg,
                                                cur_x,
                                                cur_y,
                                                line_buf_w,
                                                line_h,
                                                std::mem::take(&mut line_buf),
                                            );
                                            line_buf_w = 0.0;
                                        }
                                        cur_x = content_x;
                                        cur_y += line_h;
                                    }
                                    line_buf.push(ch);
                                    line_buf_w += cw;
                                }
                            }
                        }
                    }
                    if !line_buf.is_empty() {
                        emit_pre_run(ctx, &seg, cur_x, cur_y, line_buf_w, line_h, line_buf);
                        cur_x += line_buf_w;
                    }
                } else {
                    let text = std::mem::take(&mut seg.text);
                    let w = ctx.fonts.measure_text(seg.font_id, &text, seg.font_size);
                    emit_pre_run(ctx, &seg, cur_x, cur_y, w, line_h, text);
                    cur_x += w;
                }
            }
            cur_y += line_h;
        }

        let auto_content_h = (cur_y - content_y).max(0.0);
        let final_content_h = if let Some(fh) = forced_h {
            (fh - edges.vertical_pb()).max(0.0)
        } else {
            resolve_final_content_height(
                auto_content_h,
                &style,
                &edges,
                constraints.available_height,
            )
        };
        let border_h = final_content_h + edges.vertical_pb();
        let border_box = [border_x, border_y, border_w, border_h];

        if style.opacity > 0 && style.opacity < 255 {
            apply_subtree_opacity(&mut ctx.arena.display_list[children_cmd_start..], style.opacity);
        }

        // Patch reserved background/border/clip heights.
        if let Some(idx) = bg_idx
            && let DrawCmd::FillRect { rect, .. } = &mut ctx.arena.display_list[idx]
        {
            rect[3] = border_h;
        }
        if let Some(idx) = bg_img_idx
            && let DrawCmd::BackgroundImage { rect, .. } = &mut ctx.arena.display_list[idx]
        {
            rect[3] = border_h;
        }
        if let Some(idx) = border_idx
            && let DrawCmd::BorderRect { rect, .. } = &mut ctx.arena.display_list[idx]
        {
            rect[3] = border_h;
        }
        ctx.arena.rects[pre_box_idx] = border_box;
        if let Some(state) = clip_state {
            end_container_clip(ctx, state, &edges, border_box);
        } else {
            ctx.update_content_width(border_x + border_w);
        }

        let mut final_border_box = border_box;
        if style.position == Position::Relative {
            let inset = ctx.styles.inset_style(node);
            if !inset.is_all_auto() {
                let dx = inset
                    .left()
                    .resolve(constraints.available_width)
                    .or_else(|| {
                        inset
                            .right()
                            .resolve(constraints.available_width)
                            .map(|r| -r)
                    })
                    .unwrap_or(0.0);
                let dy = inset
                    .top()
                    .resolve(constraints.available_height.unwrap_or(0.0))
                    .or_else(|| {
                        inset
                            .bottom()
                            .resolve(constraints.available_height.unwrap_or(0.0))
                            .map(|b| -b)
                    })
                    .unwrap_or(0.0);
                if dx != 0.0 || dy != 0.0 {
                    translate_layout_range(&mut ctx.arena, rect_start, cmd_start, dx, dy);
                    final_border_box[0] += dx;
                    final_border_box[1] += dy;
                }
            }
        } else if style.position == Position::Sticky {
            apply_sticky_offset(ctx, node, rect_start, cmd_start, &mut final_border_box);
        }

        if style.opacity == 0 {
            ctx.arena.display_list.truncate(cmd_start);
        } else {
            ctx.emit_outline(node, final_border_box);
        }

        ctx.arena.record_node_rect(node, final_border_box);
        ctx.update_content_width(final_border_box[0] + final_border_box[2]);

        LayoutOutput {
            border_box: final_border_box,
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
        if let Some(px_w) = style.width.to_px_raw() {
            let cw = match style.box_sizing {
                css::BoxSizing::ContentBox => px_w,
                css::BoxSizing::BorderBox => (px_w - edges.horizontal_pb()).max(0.0),
            };
            let clamped = clamp_intrinsic_sizes(cw, cw, style, &edges);
            let m = edges.horizontal_pb() + edges.margin_left + edges.margin_right;
            return IntrinsicSizes {
                min_content: (clamped.min_content + m).max(0.0),
                max_content: (clamped.max_content + m).max(0.0),
            };
        }
        let mut raw_segments = Vec::new();
        let mut need_nl = false;
        collect_pre_segments(ctx, node, &mut raw_segments, 0, false, &mut need_nl);
        let lines = build_pre_lines(&raw_segments);

        let mut max_w = 0.0f32;
        for line in lines {
            let lw: f32 = line
                .iter()
                .map(|s| ctx.fonts.measure_text(s.font_id, &s.text, s.font_size))
                .sum();
            max_w = max_w.max(lw);
        }

        let min_c = if matches!(ctx.styles.inherited(node).white_space, WhiteSpace::PreWrap) {
            0.0
        } else {
            max_w
        };
        let clamped = clamp_intrinsic_sizes(min_c, max_w, style, &edges);
        let extra = edges.horizontal_pb() + edges.margin_left + edges.margin_right;
        IntrinsicSizes {
            min_content: (clamped.min_content + extra).max(0.0),
            max_content: (clamped.max_content + extra).max(0.0),
        }
    }
}

#[inline]
fn pre_segments_end_with_newline(out: &[PreSegment]) -> bool {
    out.last().is_some_and(|s| s.text.ends_with('\n'))
}

fn push_pre_newline(ctx: &LayoutContext<'_>, node: NodeId, out: &mut Vec<PreSegment>) {
    let inh = ctx.styles.inherited(node);
    out.push(PreSegment {
        node_id: node,
        text: "\n".to_string(),
        font_id: FontId::from_inherited(inh),
        font_size: inh.font_size.max(1.0),
        line_height: inh.line_height.max(inh.font_size * 1.2),
        color: inh.color,
        decoration: inh.text_decoration,
        visible: false,
    });
}

fn collect_pre_segments(
    ctx: &LayoutContext<'_>,
    node: NodeId,
    out: &mut Vec<PreSegment>,
    depth: u32,
    in_block_wrapper: bool,
    need_nl: &mut bool,
) {
    if depth >= MAX_LAYOUT_DEPTH {
        return;
    }
    let children: Vec<NodeId> = ctx
        .dom
        .children(node)
        .filter(|&c| !ctx.is_not_rendered(c))
        .collect();
    let last_idx = children.len().saturating_sub(1);

    for (idx, child) in children.into_iter().enumerate() {
        match ctx.dom.kind(child) {
            NodeKind::Text => {
                let raw = ctx.dom.text(child);
                if raw.is_empty() {
                    continue;
                }
                if *need_nl {
                    if !raw.starts_with('\n') && !raw.starts_with("\r\n") && !pre_segments_end_with_newline(out) {
                        push_pre_newline(ctx, child, out);
                    }
                    *need_nl = false;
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
                if ctx.dom.tag(child) == TagId::Br {
                    if *need_nl {
                        if !pre_segments_end_with_newline(out) {
                            push_pre_newline(ctx, child, out);
                        }
                        *need_nl = false;
                    }
                    // Suppress a trailing `<br>` inside a block line wrapper (e.g. `<div class="cm-line">...<br/></div>`)
                    // when the current line already has non-newline content; the block exit handles the line break.
                    let is_trailing_in_block = in_block_wrapper && idx == last_idx;
                    if !(is_trailing_in_block && !out.is_empty() && !pre_segments_end_with_newline(out)) {
                        push_pre_newline(ctx, child, out);
                    }
                    continue;
                }
                let is_block = !ctx.styles.box_style(child).is_contents() && ctx.is_block_level(child);
                if is_block {
                    if (*need_nl || (!out.is_empty() && !pre_segments_end_with_newline(out)))
                        && !pre_segments_end_with_newline(out)
                    {
                        push_pre_newline(ctx, child, out);
                    }
                    *need_nl = false;
                    collect_pre_segments(ctx, child, out, depth + 1, true, need_nl);
                    if !out.is_empty() && !pre_segments_end_with_newline(out) {
                        *need_nl = true;
                    }
                } else {
                    collect_pre_segments(ctx, child, out, depth + 1, false, need_nl);
                }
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
        width,
        letter_spacing: 0.0,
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
