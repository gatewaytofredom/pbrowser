//! Block Formatting Context (`BlockFC`): vertical block stacking, `margin: 0 auto`
//! centering, vertical margin collapsing, `box-sizing`, `<hr>`, list markers (`<ul>`/`<ol>`/`<li>`),
//! basic left/right float placement, and anonymous inline run grouping.

use core_arena::{NodeId, NodeKind, TagId};
use css::{BoxStyle, Color, Display, Float, ListStyleType, Position, Visibility};

use crate::display_list::DrawCmd;
use crate::fc::{
    ActiveFloat, BoxEdges, FormattingContext, IntrinsicSizes, LayoutConstraints, LayoutContext,
    LayoutOutput, apply_opacity, apply_subtree_opacity, clamp_width, collapse_margins,
    dispatch_layout, dispatch_measure_intrinsic, layout_abspos_child, resolve_block_horizontal,
    resolve_content_width, resolve_definite_content_height, resolve_final_content_height,
    sort_display_list_by_stacking, stacking_key, translate_layout_range,
};
use crate::fonts::FontId;
use crate::inline::InlineFC;

/// Block formatting context implementation.
#[derive(Copy, Clone, Debug, Default)]
pub struct BlockFC;

impl FormattingContext for BlockFC {
    fn layout(
        &self,
        ctx: &mut LayoutContext<'_>,
        node: NodeId,
        constraints: LayoutConstraints,
    ) -> LayoutOutput {
        let forced_w = ctx.forced_border_width.take();
        let forced_h = ctx.forced_border_height.take();

        let tag = ctx.dom.tag(node);
        let style = *ctx.styles.box_style(node);
        let inh = *ctx.styles.inherited(node);
        let edges = BoxEdges::resolve(&style, constraints.available_width);

        // Visually-hidden / sr-only collapsed boxes emit no paint or child hit-tests.
        if ctx.is_visually_hidden_sr_only(node) {
            let (bx, cw) = resolve_block_horizontal(
                &style,
                &edges,
                constraints.x,
                constraints.available_width,
            );
            let rect = if style.is_clipped_sr_only() {
                [bx, constraints.y, 0.0, 0.0]
            } else {
                [
                    bx,
                    constraints.y,
                    (cw + edges.horizontal_pb()).min(1.0),
                    style.height.to_px_raw().unwrap_or(0.0).min(1.0),
                ]
            };
            ctx.arena.record_node_rect(node, rect);
            return LayoutOutput {
                border_box: rect,
                margin_top: edges.margin_top,
                margin_bottom: edges.margin_bottom,
            };
        }

        // Special handling for `<hr>` horizontal rule.
        if tag == TagId::Hr {
            let (bx, cw) = resolve_block_horizontal(
                &style,
                &edges,
                constraints.x,
                constraints.available_width,
            );
            let h = style.height.to_px_raw().unwrap_or(2.0).max(1.0);
            let rect = [bx, constraints.y, cw + edges.horizontal_pb(), h];
            ctx.arena.push_box(node, rect);
            if inh.visibility == Visibility::Visible {
                let color = if !style.border_color.is_transparent() && style.has_visible_border() {
                    style.border_color
                } else {
                    Color::GRAY
                };
                ctx.arena.display_list.push(DrawCmd::DrawLine {
                    x1: rect[0],
                    y1: rect[1] + h * 0.5,
                    x2: rect[0] + rect[2],
                    y2: rect[1] + h * 0.5,
                    thickness: 1.0,
                    color,
                });
            }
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

        let rect_start = ctx.arena.rects.len();
        let cmd_start = ctx.arena.display_list.len();

        // Reserve display list slots for background, border, and clip so they paint behind children.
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

        let clip_idx = if ctx.should_clip(node) {
            let idx = ctx.arena.display_list.len();
            ctx.arena.display_list.push(DrawCmd::PushClip {
                rect: [border_x, border_y, border_w, 0.0],
            });
            Some(idx)
        } else {
            None
        };

        // Emit list marker for `display: list-item` (`<li>`).
        if style.display == Display::ListItem && inh.visibility == Visibility::Visible {
            emit_list_marker(ctx, node, content_x, content_y);
        }

        // Establish containing block if positioned.
        let prev_cb = ctx.containing_block;
        let establishes_cb = style.establishes_containing_block();
        let definite_content_h = if let Some(fh) = forced_h {
            Some((fh - edges.vertical_pb()).max(0.0))
        } else {
            resolve_definite_content_height(&style, &edges, constraints.available_height)
        };
        if establishes_cb {
            let pad_x = border_x + edges.border[BoxStyle::LEFT];
            let pad_y = border_y + edges.border[BoxStyle::TOP];
            let pad_w = (border_w - edges.border[BoxStyle::LEFT] - edges.border[BoxStyle::RIGHT])
                .max(0.0);
            let pad_h = definite_content_h
                .map(|ch| ch + edges.padding[BoxStyle::TOP] + edges.padding[BoxStyle::BOTTOM])
                .unwrap_or(prev_cb[3]);
            ctx.containing_block = [pad_x, pad_y, pad_w, pad_h];
        }

        let prev_scrollport = ctx.scrollport;
        if style.overflow != css::Overflow::Visible {
            let pad_x = border_x + edges.border[BoxStyle::LEFT];
            let pad_y = border_y + edges.border[BoxStyle::TOP];
            let pad_w = (border_w - edges.border[BoxStyle::LEFT] - edges.border[BoxStyle::RIGHT])
                .max(0.0);
            let pad_h = definite_content_h
                .map(|ch| ch + edges.padding[BoxStyle::TOP] + edges.padding[BoxStyle::BOTTOM])
                .unwrap_or(prev_cb[3]);
            ctx.scrollport = Some([pad_x, pad_y, pad_w, pad_h]);
        }

        // Establish an independent float scope if this box is a BFC root (CSS 2.1 §9.4.1).
        let is_bfc = ctx.establishes_bfc(node);
        let floats_before = ctx.active_floats.len();
        let saved_floats = if is_bfc {
            Some(std::mem::take(&mut ctx.active_floats))
        } else {
            None
        };

        // Lay out normal-flow children inside `[content_x, content_y, content_w]`.
        let child_avail_h = definite_content_h.or_else(|| style.height.to_px_raw());
        let children: Vec<NodeId> = ctx.dom.children(node).collect();
        let children_cmd_start = ctx.arena.display_list.len();
        let mut abs_children: Vec<(NodeId, f32, f32, usize)> = Vec::new();
        let mut paint_slices: Vec<(usize, usize, i8, i32, usize)> = Vec::new();
        let mut child_neg_margin = 0.0f32;
        let mut auto_content_h = if (ctx.styles.before(node).is_some()
            || ctx.styles.after(node).is_some())
            && !has_block_children(ctx, node)
            && !children.iter().any(|&c| {
                ctx.dom.kind(c) == NodeKind::Element
                    && (ctx.styles.box_style(c).is_out_of_flow_positioned()
                        || ctx.styles.box_style(c).float != Float::None)
            }) {
            InlineFC::layout_run_with_pseudos(
                ctx,
                Some(node),
                &children,
                content_x,
                content_y,
                content_w,
                inh.text_align,
            )
        } else {
            let raw_h = layout_block_children_stacked_raw(
                ctx,
                &children,
                content_x,
                content_y,
                content_w,
                child_avail_h,
                inh.text_align,
                &mut abs_children,
                &mut paint_slices,
            );
            if raw_h < 0.0 {
                child_neg_margin = raw_h;
                0.0
            } else {
                raw_h
            }
        };

        // BFC roots expand their auto height to contain all floats placed within them (CSS 2.1 §10.6.7).
        // Non-BFC blocks let floats protrude into subsequent sibling blocks, EXCEPT when a block has
        // zero normal-flow content of its own and wraps a full-row float group (e.g. float-based
        // horizontal navbars like `python.org` `<ul class="menu">` or 2-column float wrappers like
        // `arxiv.org` `<div id="abs-outer">`, which rely on `::after` clearfix / `clear: both`).
        if let Some(prev_floats) = saved_floats {
            let mut max_bottom = content_y + auto_content_h;
            for af in &ctx.active_floats {
                max_bottom = max_bottom.max(af.bottom);
            }
            auto_content_h = (max_bottom - content_y).max(0.0);
            ctx.active_floats = prev_floats;
        } else if auto_content_h <= 0.0 && ctx.active_floats.len() > floats_before {
            let added = &ctx.active_floats[floats_before..];
            let has_left = added.iter().any(|f| f.side == Float::Left);
            let has_right = added.iter().any(|f| f.side == Float::Right);
            let total_span: f32 = added.iter().map(|f| (f.right - f.left).max(0.0)).sum();
            let is_nav_or_list = matches!(
                tag,
                TagId::Ul | TagId::Ol | TagId::Nav | TagId::Header | TagId::Footer
            );
            let should_contain = (added.len() >= 2
                && ((has_left && has_right) || total_span >= content_w * 0.75 || is_nav_or_list))
                || (is_nav_or_list && !added.is_empty());
            let next_sib_is_float = ctx.dom.parent(node).is_some_and(|parent| {
                let mut seen_self = false;
                for sib in ctx.dom.children(parent) {
                    if sib == node {
                        seen_self = true;
                        continue;
                    }
                    if seen_self
                        && ctx.dom.kind(sib) == NodeKind::Element
                        && !ctx.is_not_rendered(sib)
                    {
                        return ctx.styles.box_style(sib).float != Float::None;
                    }
                }
                false
            });
            if should_contain && !next_sib_is_float {
                let mut max_bottom = content_y;
                for af in added {
                    max_bottom = max_bottom.max(af.bottom);
                }
                auto_content_h = (max_bottom - content_y).max(0.0);
                ctx.active_floats.truncate(floats_before);
            }
        }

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

        // Lay out deferred out-of-flow positioned children against the final containing block.
        if !abs_children.is_empty() {
            let container_cb = if establishes_cb {
                [
                    border_x + edges.border[BoxStyle::LEFT],
                    border_y + edges.border[BoxStyle::TOP],
                    (border_w - edges.border[BoxStyle::LEFT] - edges.border[BoxStyle::RIGHT])
                        .max(0.0),
                    (border_h - edges.border[BoxStyle::TOP] - edges.border[BoxStyle::BOTTOM])
                        .max(0.0),
                ]
            } else {
                prev_cb
            };
            ctx.containing_block = container_cb;
            for (abs_child, sx, sy, order) in abs_children {
                let c_pos = ctx.styles.box_style(abs_child).position;
                let cb = if c_pos == Position::Fixed {
                    [
                        0.0,
                        0.0,
                        ctx.arena.viewport_width,
                        ctx.arena.viewport_height,
                    ]
                } else {
                    container_cb
                };
                let (layer, z) = stacking_key(ctx, abs_child, false);
                let abs_cmd_start = ctx.arena.display_list.len();
                layout_abspos_child(ctx, abs_child, cb, (sx, sy));
                let abs_cmd_end = ctx.arena.display_list.len();
                if abs_cmd_end > abs_cmd_start {
                    paint_slices.push((abs_cmd_start, abs_cmd_end, layer, z, order));
                }
            }
        }

        sort_display_list_by_stacking(&mut ctx.arena.display_list, children_cmd_start, &mut paint_slices);
        if style.opacity > 0 && style.opacity < 255 {
            apply_subtree_opacity(&mut ctx.arena.display_list[children_cmd_start..], style.opacity);
        }

        ctx.containing_block = prev_cb;
        ctx.scrollport = prev_scrollport;

        // Patch reserved background/border/clip heights in-place.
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
        if let Some(idx) = clip_idx {
            if let DrawCmd::PushClip { rect } = &mut ctx.arena.display_list[idx] {
                rect[3] = border_h;
            }
            ctx.arena.display_list.push(DrawCmd::PopClip);
        }

        // Apply `position: relative` visual offset if non-zero.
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
            let inset = ctx.styles.inset_style(node);
            if !inset.is_all_auto() {
                let sp = ctx.scrollport.unwrap_or(ctx.containing_block);
                let cb = ctx.containing_block;
                let mut dx = 0.0f32;
                let mut dy = 0.0f32;
                if let Some(t) = inset.top().resolve(sp[3]) {
                    let min_y = sp[1] + t;
                    if final_border_box[1] < min_y {
                        let max_y = (cb[1] + cb[3] - final_border_box[3]).max(final_border_box[1]);
                        dy = min_y.min(max_y) - final_border_box[1];
                    }
                } else if let Some(b) = inset.bottom().resolve(sp[3]) {
                    let max_y = sp[1] + sp[3] - b - final_border_box[3];
                    if final_border_box[1] > max_y {
                        let min_y = cb[1].min(final_border_box[1]);
                        dy = max_y.max(min_y) - final_border_box[1];
                    }
                }
                if let Some(l) = inset.left().resolve(sp[2]) {
                    let min_x = sp[0] + l;
                    if final_border_box[0] < min_x {
                        let max_x = (cb[0] + cb[2] - final_border_box[2]).max(final_border_box[0]);
                        dx = min_x.min(max_x) - final_border_box[0];
                    }
                } else if let Some(r) = inset.right().resolve(sp[2]) {
                    let max_x = sp[0] + sp[2] - r - final_border_box[2];
                    if final_border_box[0] > max_x {
                        let min_x = cb[0].min(final_border_box[0]);
                        dx = max_x.max(min_x) - final_border_box[0];
                    }
                }
                if dx != 0.0 || dy != 0.0 {
                    translate_layout_range(&mut ctx.arena, rect_start, cmd_start, dx, dy);
                    final_border_box[0] += dx;
                    final_border_box[1] += dy;
                }
            }
        }

        // CSS Compositing: `opacity: 0` makes the entire element subtree invisible.
        if style.opacity == 0 {
            ctx.arena.display_list.truncate(cmd_start);
        }

        ctx.arena.record_node_rect(node, final_border_box);
        ctx.arena.content_width = ctx
            .arena
            .content_width
            .max(final_border_box[0] + final_border_box[2]);

        let (out_mt, out_mb) = if !is_bfc
            && definite_content_h.is_none()
            && edges.vertical_pb() == 0.0
            && border_h == 0.0
        {
            // CSS 2.1 §8.3.1: self-collapsing empty block collapses its top and bottom margins
            // (and any negative margin propagated from empty children).
            let self_mb = collapse_margins(edges.margin_top, edges.margin_bottom);
            (0.0, collapse_margins(self_mb, child_neg_margin))
        } else {
            (edges.margin_top, edges.margin_bottom)
        };

        LayoutOutput {
            border_box: final_border_box,
            margin_top: out_mt,
            margin_bottom: out_mb,
        }
    }

    fn measure_intrinsic(&self, ctx: &LayoutContext<'_>, node: NodeId) -> IntrinsicSizes {
        if ctx.is_visually_hidden_sr_only(node) {
            return IntrinsicSizes::default();
        }
        let style = ctx.styles.box_style(node);
        let edges = BoxEdges::resolve(style, 0.0);

        if let Some(px_w) = style.width.to_px_raw() {
            let outer = match style.box_sizing {
                css::BoxSizing::ContentBox => px_w + edges.horizontal_pb(),
                css::BoxSizing::BorderBox => px_w,
            } + edges.margin_left
                + edges.margin_right;
            return IntrinsicSizes {
                min_content: outer.max(0.0),
                max_content: outer.max(0.0),
            };
        }

        let children: Vec<NodeId> = ctx.dom.children(node).collect();
        let mut min_w = 0.0f32;
        let mut max_w = 0.0f32;
        let mut inline_buf: Vec<NodeId> = Vec::new();

        for child in children {
            if ctx.is_not_rendered(child) {
                continue;
            }
            if ctx.dom.kind(child) == NodeKind::Element
                && ctx.styles.box_style(child).is_out_of_flow_positioned()
            {
                continue;
            }
            if ctx.is_block_level(child) {
                if !inline_buf.is_empty() {
                    let intr = InlineFC::measure_run_intrinsic(ctx, &inline_buf);
                    min_w = min_w.max(intr.min_content);
                    max_w = max_w.max(intr.max_content);
                    inline_buf.clear();
                }
                let intr = dispatch_measure_intrinsic(ctx, child);
                min_w = min_w.max(intr.min_content);
                max_w = max_w.max(intr.max_content);
            } else {
                inline_buf.push(child);
            }
        }
        if !inline_buf.is_empty()
            || ctx.styles.before(node).is_some()
            || ctx.styles.after(node).is_some()
        {
            let intr = InlineFC::measure_run_intrinsic_with_pseudos(ctx, Some(node), &inline_buf);
            min_w = min_w.max(intr.min_content);
            max_w = max_w.max(intr.max_content);
        }

        let extra = edges.horizontal_pb() + edges.margin_left + edges.margin_right;
        IntrinsicSizes {
            min_content: (min_w + extra).max(0.0),
            max_content: (max_w + extra).max(0.0),
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn layout_block_children_with_abs(
    ctx: &mut LayoutContext<'_>,
    children: &[NodeId],
    content_x: f32,
    content_y: f32,
    content_w: f32,
    avail_h: Option<f32>,
    text_align: css::TextAlign,
    abs_children: &mut Vec<(NodeId, f32, f32)>,
) -> f32 {
    let mut abs_with_order = Vec::new();
    let mut paint_slices = Vec::new();
    let h = layout_block_children_stacked_raw(
        ctx,
        children,
        content_x,
        content_y,
        content_w,
        avail_h,
        text_align,
        &mut abs_with_order,
        &mut paint_slices,
    )
    .max(0.0);
    for (node, sx, sy, _) in abs_with_order {
        abs_children.push((node, sx, sy));
    }
    h
}

#[allow(clippy::too_many_arguments)]
fn layout_block_children_stacked_raw(
    ctx: &mut LayoutContext<'_>,
    children: &[NodeId],
    content_x: f32,
    content_y: f32,
    content_w: f32,
    avail_h: Option<f32>,
    text_align: css::TextAlign,
    abs_children: &mut Vec<(NodeId, f32, f32, usize)>,
    paint_slices: &mut Vec<(usize, usize, i8, i32, usize)>,
) -> f32 {
    let mut cur_y = content_y;
    let mut prev_margin_bottom: Option<f32> = None;
    let mut inline_run: Vec<NodeId> = Vec::new();
    let mut inline_first_order: usize = 0;

    let flush_inline = |ctx: &mut LayoutContext<'_>,
                        inline_run: &mut Vec<NodeId>,
                        cur_y: &mut f32,
                        prev_margin_bottom: &mut Option<f32>,
                        paint_slices: &mut Vec<(usize, usize, i8, i32, usize)>,
                        abs_children: &mut Vec<(NodeId, f32, f32, usize)>,
                        first_order: usize| {
        if inline_run.is_empty() {
            return;
        }
        // Skip purely whitespace-only inline runs between blocks.
        let all_ws = inline_run.iter().all(|&id| {
            ctx.dom.kind(id) == NodeKind::Text
                && ctx.dom.text(id).chars().all(|c| c.is_ascii_whitespace())
        });
        if all_ws {
            inline_run.clear();
            return;
        }
        if let Some(mb) = prev_margin_bottom.take() {
            *cur_y += mb;
        }
        let mut max_sk = (0i8, 0i32);
        for &id in inline_run.iter() {
            if ctx.dom.kind(id) == NodeKind::Element
                && ctx.styles.box_style(id).is_out_of_flow_positioned()
            {
                continue;
            }
            let sk = stacking_key(ctx, id, false);
            if sk > max_sk {
                max_sk = sk;
            }
        }
        let run_cmd_start = ctx.arena.display_list.len();
        let mut abs_anchors = Vec::new();
        let h = InlineFC::layout_run_with_abs(
            ctx,
            None,
            inline_run,
            content_x,
            *cur_y,
            content_w,
            text_align,
            &mut abs_anchors,
        );
        let run_cmd_end = ctx.arena.display_list.len();
        if run_cmd_end > run_cmd_start {
            paint_slices.push((run_cmd_start, run_cmd_end, max_sk.0, max_sk.1, first_order));
        }
        for (abs_node, sx, sy) in abs_anchors {
            abs_children.push((abs_node, sx, sy, first_order));
        }
        *cur_y += h;
        inline_run.clear();
    };

    for (order, &child) in children.iter().enumerate() {
        if ctx.is_not_rendered(child) {
            continue;
        }

        let is_elem = ctx.dom.kind(child) == NodeKind::Element;
        if is_elem && ctx.styles.box_style(child).is_out_of_flow_positioned() {
            if !inline_run.is_empty()
                && matches!(
                    ctx.styles.box_style(child).display,
                    Display::Inline | Display::InlineBlock | Display::InlineFlex | Display::InlineGrid
                )
            {
                inline_run.push(child);
                continue;
            }
            let static_y = cur_y + prev_margin_bottom.unwrap_or(0.0);
            abs_children.push((child, content_x, static_y, order));
            continue;
        }
        let child_float = if is_elem {
            ctx.styles.box_style(child).float
        } else {
            Float::None
        };

        // Handle floated elements (CSS 2.1 §9.5.1 horizontal placement & §10.3.5 shrink-to-fit).
        if is_elem && child_float != Float::None && content_w > 0.0 {
            flush_inline(
                ctx,
                &mut inline_run,
                &mut cur_y,
                &mut prev_margin_bottom,
                paint_slices,
                abs_children,
                inline_first_order,
            );
            if let Some(mb) = prev_margin_bottom.take() {
                cur_y += mb;
            }

            let c_style = *ctx.styles.box_style(child);
            let c_edges = BoxEdges::resolve(&c_style, content_w);
            let max_avail_border =
                (content_w - c_edges.margin_left - c_edges.margin_right).max(0.0);
            let border_w = if let Some(cw) = resolve_content_width(&c_style, &c_edges, content_w) {
                cw + c_edges.horizontal_pb()
            } else {
                // CSS 2.1 §10.3.5 shrink-to-fit: min(max(preferred_min, available), preferred_max)
                let intr = dispatch_measure_intrinsic(ctx, child);
                let pref_max =
                    (intr.max_content - c_edges.margin_left - c_edges.margin_right).max(0.0);
                let pref_min =
                    (intr.min_content - c_edges.margin_left - c_edges.margin_right).max(0.0);
                let raw_border = pref_max
                    .min(max_avail_border)
                    .max(pref_min.min(max_avail_border));
                let content_only = (raw_border - c_edges.horizontal_pb()).max(0.0);
                clamp_width(content_only, &c_style, &c_edges, content_w) + c_edges.horizontal_pb()
            };
            let outer_w = border_w + c_edges.margin_left + c_edges.margin_right;

            // CSS 2.1 §9.5.1 rule 5: top of a float may not be higher than any earlier float's top.
            // CSS 2.1 §9.5.2: if the float also specifies `clear`, place it below cleared floats.
            let mut place_y =
                compute_clearance_y(&ctx.active_floats, c_style.clear(), cur_y, cur_y);
            for af in &ctx.active_floats {
                if af.top > place_y {
                    place_y = af.top;
                }
            }

            // Small rounding slack absorbs CompactLength 0.1% / 0.5px quantization
            // (e.g. 6 * 16.7% = 100.2% on python.org, or calc(100% - 18em) + 18em on arxiv.org).
            let slack = (content_w * 0.005).clamp(1.0, 6.0);
            let (fx, final_border_w) = loop {
                let mut left_edge = content_x;
                let mut right_edge = content_x + content_w;
                let mut next_y = f32::INFINITY;
                let mut has_overlap = false;

                for af in &ctx.active_floats {
                    if place_y >= af.top - 0.5 && place_y < af.bottom - 0.5 {
                        has_overlap = true;
                        if af.bottom > place_y + 0.5 {
                            next_y = next_y.min(af.bottom);
                        }
                        match af.side {
                            Float::Left => left_edge = left_edge.max(af.right),
                            Float::Right => right_edge = right_edge.min(af.left),
                            Float::None => {}
                        }
                    }
                }

                let avail = (right_edge - left_edge).max(0.0);
                if !has_overlap || outer_w <= avail {
                    let x = match child_float {
                        Float::Left | Float::None => left_edge,
                        Float::Right => (right_edge - outer_w).max(content_x),
                    };
                    break (x, border_w);
                } else if outer_w <= avail + slack && avail > 0.0 {
                    let clamped_bw =
                        (avail - c_edges.margin_left - c_edges.margin_right).max(0.0);
                    let clamped_outer = clamped_bw + c_edges.margin_left + c_edges.margin_right;
                    let x = match child_float {
                        Float::Left | Float::None => left_edge,
                        Float::Right => (right_edge - clamped_outer).max(left_edge),
                    };
                    break (x, clamped_bw);
                }

                if next_y.is_finite() && next_y > place_y {
                    place_y = next_y;
                } else {
                    let x = match child_float {
                        Float::Left | Float::None => content_x,
                        Float::Right => (content_x + content_w - outer_w).max(content_x),
                    };
                    break (x, border_w);
                }
            };

            let fy = place_y + c_edges.margin_top;
            let box_slot = ctx.arena.rects.len();
            ctx.arena.rects.push([0.0; 4]);
            ctx.arena.node_ids.push(child);

            let saved = std::mem::take(&mut ctx.active_floats);
            // Lock the resolved border-box width so percentage widths (e.g. `width: 16.6667%`)
            // are not resolved a second time against the float's own narrowed `available_width`.
            ctx.forced_border_width = Some(final_border_w);
            let (layer, z) = stacking_key(ctx, child, false);
            let c_cmd_start = ctx.arena.display_list.len();
            let out = dispatch_layout(
                ctx,
                child,
                LayoutConstraints {
                    x: fx,
                    y: fy,
                    available_width: final_border_w + c_edges.margin_left + c_edges.margin_right,
                    available_height: avail_h,
                },
            );
            let c_cmd_end = ctx.arena.display_list.len();
            if c_cmd_end > c_cmd_start {
                paint_slices.push((c_cmd_start, c_cmd_end, layer, z, order));
            }
            ctx.active_floats = saved;
            ctx.arena.rects[box_slot] = out.border_box;
            ctx.active_floats.push(ActiveFloat {
                side: child_float,
                left: out.border_box[0] - c_edges.margin_left,
                right: out.border_box[0] + out.border_box[2] + c_edges.margin_right,
                top: out.border_box[1] - c_edges.margin_top,
                bottom: out.border_box[1] + out.border_box[3] + out.margin_bottom,
            });
            continue;
        }

        if ctx.is_block_level(child) {
            flush_inline(
                ctx,
                &mut inline_run,
                &mut cur_y,
                &mut prev_margin_bottom,
                paint_slices,
                abs_children,
                inline_first_order,
            );

            let child_style = *ctx.styles.box_style(child);
            let child_edges = BoxEdges::resolve(&child_style, content_w);
            let mt = child_edges.margin_top;
            let clear = child_style.clear();

            let cur_y_before_margin = cur_y;
            if let Some(mb) = prev_margin_bottom.take() {
                cur_y += collapse_margins(mb, mt);
            } else {
                cur_y += mt;
            }

            // CSS 2.1 §9.5.2: `clear: left | right | both` pushes the block's border-top
            // below all matching active floats (including empty clearfix `<div class="clear">`).
            if clear != css::Clear::None {
                cur_y = compute_clearance_y(&ctx.active_floats, clear, cur_y_before_margin, cur_y);
            }

            // Shrink BFC children and leaf inline-only blocks (like `<h2>` with `border-bottom`)
            // at `cur_y` when already beside a float; if `cur_y` starts above a float, `InlineFC`
            // also performs per-line float intrusion so later lines never collide with floats!
            let (child_x, child_avail_w) = if ctx.establishes_bfc(child)
                || !has_block_children(ctx, child)
            {
                let gutter = if ctx.establishes_bfc(child) { 0.0 } else { 10.0 };
                let (cy, cx, cw) = find_clear_span_for_content(
                    &ctx.active_floats,
                    content_x,
                    content_w,
                    cur_y,
                    gutter,
                );
                cur_y = cy;
                (cx, cw)
            } else {
                (content_x, content_w)
            };

            // Reserve hit-test slot BEFORE child subtree so deeper children win hit_test.
            let box_slot = ctx.arena.rects.len();
            ctx.arena.rects.push([0.0; 4]);
            ctx.arena.node_ids.push(child);

            let (layer, z) = stacking_key(ctx, child, false);
            let c_cmd_start = ctx.arena.display_list.len();
            let out = dispatch_layout(
                ctx,
                child,
                LayoutConstraints {
                    x: child_x,
                    y: cur_y,
                    available_width: child_avail_w,
                    available_height: avail_h,
                },
            );
            let c_cmd_end = ctx.arena.display_list.len();
            if c_cmd_end > c_cmd_start {
                paint_slices.push((c_cmd_start, c_cmd_end, layer, z, order));
            }

            ctx.arena.rects[box_slot] = out.border_box;
            cur_y = out.border_box[1] + out.border_box[3];
            prev_margin_bottom = Some(out.margin_bottom);
        } else {
            if inline_run.is_empty() {
                inline_first_order = order;
            }
            inline_run.push(child);
        }
    }

    flush_inline(
        ctx,
        &mut inline_run,
        &mut cur_y,
        &mut prev_margin_bottom,
        paint_slices,
        abs_children,
        inline_first_order,
    );

    if let Some(mb) = prev_margin_bottom {
        cur_y += mb;
    }

    cur_y - content_y
}

fn has_block_children(ctx: &LayoutContext<'_>, node: NodeId) -> bool {
    ctx.dom
        .children(node)
        .any(|c| !ctx.is_not_rendered(c) && ctx.is_block_level(c))
}

fn compute_clearance_y(
    floats: &[ActiveFloat],
    clear: css::Clear,
    before_margin_y: f32,
    hypothetical_y: f32,
) -> f32 {
    if clear == css::Clear::None || floats.is_empty() {
        return hypothetical_y;
    }
    let mut max_float_bottom: Option<f32> = None;
    for af in floats {
        let matches_side = match clear {
            css::Clear::None => false,
            css::Clear::Left => af.side == Float::Left,
            css::Clear::Right => af.side == Float::Right,
            css::Clear::Both => af.side != Float::None,
        };
        if matches_side {
            max_float_bottom = Some(max_float_bottom.unwrap_or(f32::NEG_INFINITY).max(af.bottom));
        }
    }
    if let Some(mfb) = max_float_bottom {
        mfb.max(before_margin_y)
    } else {
        hypothetical_y
    }
}

fn find_clear_span_for_content(
    floats: &[ActiveFloat],
    content_x: f32,
    content_w: f32,
    start_y: f32,
    gutter: f32,
) -> (f32, f32, f32) {
    if floats.is_empty() {
        return (start_y, content_x, content_w);
    }
    let min_readable = 180.0f32.min(content_w);
    let mut y = start_y;
    for _ in 0..=floats.len() {
        let mut left = content_x;
        let mut right = content_x + content_w;
        let mut next_y = f32::INFINITY;
        let mut has_overlap = false;
        for af in floats {
            if y >= af.top - 0.5 && y < af.bottom - 0.5 {
                has_overlap = true;
                if af.bottom > y + 0.5 {
                    next_y = next_y.min(af.bottom);
                }
                match af.side {
                    Float::Left => left = left.max(af.right + gutter),
                    Float::Right => right = right.min(af.left - gutter),
                    Float::None => {}
                }
            }
        }
        if !has_overlap || right - left >= min_readable {
            return (y, left, (right - left).max(0.0));
        }
        if next_y.is_finite() && next_y > y {
            y = next_y;
        } else {
            break;
        }
    }
    (y, content_x, content_w)
}

fn emit_list_marker(ctx: &mut LayoutContext<'_>, li_node: NodeId, content_x: f32, content_y: f32) {
    let inh = *ctx.styles.inherited(li_node);
    let marker = match inh.list_style_type {
        ListStyleType::None => return,
        ListStyleType::Disc => "\u{2022}".to_string(),   // •
        ListStyleType::Circle => "\u{25E6}".to_string(), // ◦
        ListStyleType::Square => "\u{25AA}".to_string(), // ▪
        ListStyleType::Decimal => {
            let ordinal = list_item_ordinal(ctx, li_node);
            format!("{ordinal}.")
        }
    };

    let font_id = FontId::from_inherited(&inh);
    let font_size = inh.font_size.max(1.0);
    let line_height = inh.line_height.max(font_size * 1.15);
    let mw = ctx.fonts.measure_text(font_id, &marker, font_size);
    let mx = (content_x - mw - 8.0).max(2.0);
    let baseline = content_y + ctx.fonts.baseline_offset(font_id, font_size, line_height);

    ctx.arena.display_list.push(DrawCmd::DrawText {
        x: mx,
        y: content_y,
        baseline,
        text: marker,
        font_id,
        font_size,
        color: inh.color,
    });
}

fn list_item_ordinal(ctx: &LayoutContext<'_>, li_node: NodeId) -> usize {
    let Some(parent) = ctx.dom.parent(li_node) else {
        return 1;
    };
    let mut count = 0usize;
    for sib in ctx.dom.children(parent) {
        if ctx.dom.kind(sib) == NodeKind::Element
            && (ctx.dom.tag(sib) == TagId::Li
                || ctx.styles.box_style(sib).display == Display::ListItem)
        {
            count += 1;
            if sib == li_node {
                return count;
            }
        }
    }
    1
}
