//! Inline Formatting Context (`InlineFC`): word wrapping with real `FontSet` glyph
//! advance widths, `inline-block`, `<img>`, form controls, `<br>`, text alignment,
//! text decorations, and inline box backgrounds/hit-testing.

use core_arena::{NodeId, NodeKind, TagId};
use css::{
    Color, Display, TextAlign, TextDecoration, VerticalAlign, Visibility, WhiteSpace,
};

use crate::controls::{
    is_atomic_inline_element, measure_form_control, measure_image, measure_svg, paint_form_control,
    paint_image, paint_svg,
};
use crate::display_list::DrawCmd;
use crate::fc::{
    BoxEdges, FormattingContext, IntrinsicSizes, LayoutConstraints, LayoutContext, LayoutOutput,
    MAX_LAYOUT_DEPTH, apply_opacity, dispatch_layout, dispatch_measure_intrinsic,
};
use crate::fonts::FontId;

/// Inline formatting context implementation.
#[derive(Copy, Clone, Debug, Default)]
pub struct InlineFC;

impl FormattingContext for InlineFC {
    fn layout(
        &self,
        ctx: &mut LayoutContext<'_>,
        node: NodeId,
        constraints: LayoutConstraints,
    ) -> LayoutOutput {
        let align = ctx.styles.inherited(node).text_align;
        let children: Vec<NodeId> = ctx.dom.children(node).collect();
        let height = Self::layout_run(
            ctx,
            &children,
            constraints.x,
            constraints.y,
            constraints.available_width,
            align,
        );
        LayoutOutput {
            border_box: [constraints.x, constraints.y, constraints.available_width, height],
            margin_top: 0.0,
            margin_bottom: 0.0,
        }
    }

    fn measure_intrinsic(&self, ctx: &LayoutContext<'_>, node: NodeId) -> IntrinsicSizes {
        let children: Vec<NodeId> = ctx.dom.children(node).collect();
        Self::measure_run_intrinsic(ctx, &children)
    }
}

#[derive(Clone, Debug)]
enum InlineItem {
    Text {
        node_id: NodeId,
        text: String,
        is_space: bool,
        font_id: FontId,
        font_size: f32,
        line_height: f32,
        color: Color,
        decoration: TextDecoration,
        bg_color: Color,
        visible: bool,
        nowrap: bool,
        vertical_align: VerticalAlign,
        width: f32,
    },
    LineBreak {
        line_height: f32,
    },
    Image {
        node_id: NodeId,
        width: f32,
        height: f32,
        margin_left: f32,
        margin_right: f32,
    },
    Control {
        node_id: NodeId,
        width: f32,
        height: f32,
        margin_left: f32,
        margin_right: f32,
    },
    InlineBlock {
        node_id: NodeId,
        width: f32,
        margin_left: f32,
        margin_right: f32,
    },
    /// Horizontal padding/border/margin space injected at start/end of inline element.
    InlineGap { width: f32, bg_color: Color },
    /// Zero-width marker recording the inline static position of an out-of-flow element.
    AbsPosAnchor { node_id: NodeId },
}

impl InlineFC {
    /// Lays out a slice of consecutive inline-level DOM nodes starting at `(x, y)` within
    /// `max_width`, returning the total height consumed.
    pub fn layout_run(
        ctx: &mut LayoutContext<'_>,
        nodes: &[NodeId],
        x: f32,
        y: f32,
        max_width: f32,
        text_align: TextAlign,
    ) -> f32 {
        Self::layout_run_with_pseudos(ctx, None, nodes, x, y, max_width, text_align)
    }

    /// Like `layout_run`, optionally injecting `owner`'s `::before` and `::after` pseudo-elements
    /// at the start and end of the inline run.
    pub fn layout_run_with_pseudos(
        ctx: &mut LayoutContext<'_>,
        owner: Option<NodeId>,
        nodes: &[NodeId],
        x: f32,
        y: f32,
        max_width: f32,
        text_align: TextAlign,
    ) -> f32 {
        let mut anchors = Vec::new();
        Self::layout_run_with_abs(ctx, owner, nodes, x, y, max_width, text_align, &mut anchors)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn layout_run_with_abs(
        ctx: &mut LayoutContext<'_>,
        owner: Option<NodeId>,
        nodes: &[NodeId],
        x: f32,
        y: f32,
        max_width: f32,
        text_align: TextAlign,
        abs_anchors: &mut Vec<(NodeId, f32, f32)>,
    ) -> f32 {
        let max_width = max_width.max(1.0);
        let mut items = Vec::new();
        let mut prev_was_space = true; // Trim leading whitespace at start of block/line.
        if let Some(owner_id) = owner
            && let Some(before) = ctx.styles.before(owner_id)
        {
            emit_pseudo_inline_items(
                ctx,
                owner_id,
                before,
                max_width,
                Color::TRANSPARENT,
                TextDecoration::None,
                &mut prev_was_space,
                &mut items,
            );
        }
        for &n in nodes {
            collect_inline_items(
                ctx,
                n,
                max_width,
                Color::TRANSPARENT,
                TextDecoration::None,
                &mut prev_was_space,
                &mut items,
                0,
            );
        }
        if let Some(owner_id) = owner
            && let Some(after) = ctx.styles.after(owner_id)
        {
            emit_pseudo_inline_items(
                ctx,
                owner_id,
                after,
                max_width,
                Color::TRANSPARENT,
                TextDecoration::None,
                &mut prev_was_space,
                &mut items,
            );
        }

        // Trim trailing whitespace.
        while matches!(items.last(), Some(InlineItem::Text { is_space: true, .. })) {
            items.pop();
        }

        if items.is_empty() {
            return 0.0;
        }

        // Fast path when no floats are active: break all lines against `max_width` once.
        // When floats ARE active (CSS 2.1 §9.5), break and paint one line at a time so each
        // line box queries the exact horizontal span available at its own vertical band!
        if !ctx.active_floats.is_empty() {
            let mut cur_y = y;
            let mut idx = 0usize;
            let mut cur_line: Vec<InlineItem> = Vec::new();

            while idx < items.len() {
                // Skip leading spaces at the start of each line.
                while idx < items.len()
                    && matches!(items[idx], InlineItem::Text { is_space: true, .. })
                {
                    idx += 1;
                }
                if idx >= items.len() {
                    break;
                }

                let est_h = match &items[idx] {
                    InlineItem::Text { line_height, .. }
                    | InlineItem::LineBreak { line_height } => (*line_height).max(16.0),
                    InlineItem::Image { height, .. } | InlineItem::Control { height, .. } => {
                        (*height).max(16.0)
                    }
                    _ => 19.2,
                };
                let (line_y, line_x, line_w) =
                    float_span_for_line(&ctx.active_floats, x, max_width, cur_y, est_h);
                cur_y = line_y;
                let avail_w = line_w.max(1.0);

                cur_line.clear();
                let mut cur_w = 0.0f32;
                let mut can_break_before_nowrap = false;

                while idx < items.len() {
                    let is_nowrap_text = matches!(
                        items[idx],
                        InlineItem::Text {
                            is_space: false,
                            nowrap: true,
                            ..
                        }
                    );
                    if is_nowrap_text {
                        let mut end = idx;
                        let mut run_w = 0.0f32;
                        while end < items.len() {
                            match &items[end] {
                                InlineItem::Text {
                                    nowrap: true,
                                    width,
                                    ..
                                }
                                | InlineItem::InlineGap { width, .. } => {
                                    run_w += *width;
                                    end += 1;
                                }
                                _ => break,
                            }
                        }
                        if can_break_before_nowrap && !cur_line.is_empty() && cur_w + run_w > avail_w
                        {
                            break;
                        }
                        for item in items[idx..end].iter().cloned() {
                            cur_line.push(item);
                        }
                        cur_w += run_w;
                        can_break_before_nowrap = false;
                        idx = end;
                        continue;
                    }

                    match &items[idx] {
                        InlineItem::LineBreak { .. } => {
                            cur_line.push(items[idx].clone());
                            idx += 1;
                            break;
                        }
                        InlineItem::Text {
                            is_space: true,
                            width,
                            nowrap,
                            ..
                        } => {
                            if !cur_line.is_empty() {
                                cur_w += *width;
                                cur_line.push(items[idx].clone());
                                can_break_before_nowrap = !*nowrap;
                            }
                            idx += 1;
                        }
                        InlineItem::Text {
                            width, nowrap, ..
                        } => {
                            if !*nowrap && !cur_line.is_empty() && cur_w + *width > avail_w {
                                break;
                            }
                            cur_w += *width;
                            cur_line.push(items[idx].clone());
                            can_break_before_nowrap = false;
                            idx += 1;
                        }
                        InlineItem::Image {
                            width,
                            margin_left,
                            margin_right,
                            ..
                        }
                        | InlineItem::Control {
                            width,
                            margin_left,
                            margin_right,
                            ..
                        }
                        | InlineItem::InlineBlock {
                            width,
                            margin_left,
                            margin_right,
                            ..
                        } => {
                            let total_w = margin_left + width + margin_right;
                            if !cur_line.is_empty() && cur_w + total_w > avail_w {
                                break;
                            }
                            cur_w += total_w;
                            cur_line.push(items[idx].clone());
                            can_break_before_nowrap = true;
                            idx += 1;
                        }
                        InlineItem::InlineGap { width, .. } => {
                            cur_w += *width;
                            cur_line.push(items[idx].clone());
                            idx += 1;
                        }
                        InlineItem::AbsPosAnchor { .. } => {
                            cur_line.push(items[idx].clone());
                            idx += 1;
                        }
                    }
                }

                trim_line_trailing_space(&mut cur_line);
                if !cur_line.is_empty() {
                    let lh = place_and_paint_line(
                        ctx,
                        &cur_line,
                        line_x,
                        cur_y,
                        avail_w,
                        text_align,
                        abs_anchors,
                    );
                    cur_y += lh;
                }
            }
            return cur_y - y;
        }

        // Break items into lines, keeping maximal `white-space: nowrap` runs atomic while
        // still allowing breaks *before* a nowrap run when preceded by a wrappable space
        // (e.g. Wikipedia `.hlist` `li { display: inline; white-space: nowrap; }`).
        let mut lines: Vec<Vec<InlineItem>> = Vec::new();
        let mut cur_line: Vec<InlineItem> = Vec::new();
        let mut cur_w = 0.0f32;
        let mut can_break_before_nowrap = false;

        let mut idx = 0usize;
        while idx < items.len() {
            let is_nowrap_text = matches!(
                items[idx],
                InlineItem::Text {
                    is_space: false,
                    nowrap: true,
                    ..
                }
            );
            if is_nowrap_text {
                // Measure the full contiguous nowrap run so we break cleanly before it if needed.
                let mut end = idx;
                let mut run_w = 0.0f32;
                while end < items.len() {
                    match &items[end] {
                        InlineItem::Text {
                            nowrap: true,
                            width,
                            ..
                        } => {
                            run_w += *width;
                            end += 1;
                        }
                        InlineItem::InlineGap { width, .. } => {
                            run_w += *width;
                            end += 1;
                        }
                        _ => break,
                    }
                }
                if can_break_before_nowrap && !cur_line.is_empty() && cur_w + run_w > max_width {
                    trim_line_trailing_space(&mut cur_line);
                    lines.push(std::mem::take(&mut cur_line));
                    cur_w = 0.0;
                }
                for item in items[idx..end].iter().cloned() {
                    cur_line.push(item);
                }
                cur_w += run_w;
                can_break_before_nowrap = false;
                idx = end;
                continue;
            }

            let item = items[idx].clone();
            idx += 1;
            match item {
                InlineItem::LineBreak { .. } => {
                    trim_line_trailing_space(&mut cur_line);
                    lines.push(std::mem::take(&mut cur_line));
                    lines.last_mut().unwrap().push(item);
                    cur_w = 0.0;
                    can_break_before_nowrap = false;
                }
                InlineItem::Text {
                    is_space: true,
                    width,
                    nowrap,
                    ..
                } => {
                    if cur_line.is_empty() {
                        // Drop leading whitespace on a wrapped line.
                        continue;
                    }
                    cur_w += width;
                    cur_line.push(item);
                    can_break_before_nowrap = !nowrap;
                }
                InlineItem::Text {
                    ref text,
                    width,
                    nowrap,
                    font_id,
                    font_size,
                    ..
                } => {
                    if !nowrap && !cur_line.is_empty() && cur_w + width > max_width {
                        trim_line_trailing_space(&mut cur_line);
                        lines.push(std::mem::take(&mut cur_line));
                        cur_w = 0.0;
                    }
                    // If a single word is wider than max_width, split by character.
                    if !nowrap && width > max_width && text.chars().count() > 1 {
                        split_overlong_word(ctx, item, font_id, font_size, max_width, &mut lines, &mut cur_line, &mut cur_w);
                    } else {
                        cur_w += width;
                        cur_line.push(item);
                    }
                    can_break_before_nowrap = false;
                }
                InlineItem::Image {
                    width,
                    margin_left,
                    margin_right,
                    ..
                }
                | InlineItem::Control {
                    width,
                    margin_left,
                    margin_right,
                    ..
                }
                | InlineItem::InlineBlock {
                    width,
                    margin_left,
                    margin_right,
                    ..
                } => {
                    let total_w = margin_left + width + margin_right;
                    if !cur_line.is_empty() && cur_w + total_w > max_width {
                        trim_line_trailing_space(&mut cur_line);
                        lines.push(std::mem::take(&mut cur_line));
                        cur_w = 0.0;
                    }
                    cur_w += total_w;
                    cur_line.push(item);
                    can_break_before_nowrap = true;
                }
                InlineItem::InlineGap { width, .. } => {
                    cur_w += width;
                    cur_line.push(item);
                }
                InlineItem::AbsPosAnchor { .. } => {
                    cur_line.push(item);
                }
            }
        }

        if !cur_line.is_empty() {
            trim_line_trailing_space(&mut cur_line);
            if !cur_line.is_empty() {
                lines.push(cur_line);
            }
        }

        // Paint each line and advance Y.
        let mut cur_y = y;
        for line in lines {
            let line_h =
                place_and_paint_line(ctx, &line, x, cur_y, max_width, text_align, abs_anchors);
            cur_y += line_h;
        }

        cur_y - y
    }

    /// Computes intrinsic `(min_content, max_content)` widths for a run of inline nodes.
    pub fn measure_run_intrinsic(ctx: &LayoutContext<'_>, nodes: &[NodeId]) -> IntrinsicSizes {
        Self::measure_run_intrinsic_with_pseudos(ctx, None, nodes)
    }

    /// Like `measure_run_intrinsic`, including `owner`'s `::before` and `::after` pseudo-elements.
    pub fn measure_run_intrinsic_with_pseudos(
        ctx: &LayoutContext<'_>,
        owner: Option<NodeId>,
        nodes: &[NodeId],
    ) -> IntrinsicSizes {
        let mut items = Vec::new();
        let mut prev_was_space = true;
        if let Some(owner_id) = owner
            && let Some(before) = ctx.styles.before(owner_id)
        {
            emit_pseudo_inline_items(
                ctx,
                owner_id,
                before,
                0.0,
                Color::TRANSPARENT,
                TextDecoration::None,
                &mut prev_was_space,
                &mut items,
            );
        }
        for &n in nodes {
            // Pass `max_width = 0.0` (indefinite) during intrinsic measurement so percentage
            // widths on `<input>`, `<img>`, `<svg>`, and `inline-block` do not resolve against
            // a giant sentinel width and blow up table column `min-content` widths.
            collect_inline_items(
                ctx,
                n,
                0.0,
                Color::TRANSPARENT,
                TextDecoration::None,
                &mut prev_was_space,
                &mut items,
                0,
            );
        }
        if let Some(owner_id) = owner
            && let Some(after) = ctx.styles.after(owner_id)
        {
            emit_pseudo_inline_items(
                ctx,
                owner_id,
                after,
                0.0,
                Color::TRANSPARENT,
                TextDecoration::None,
                &mut prev_was_space,
                &mut items,
            );
        }
        while matches!(items.last(), Some(InlineItem::Text { is_space: true, .. })) {
            items.pop();
        }

        let mut min_w = 0.0f32;
        let mut max_w = 0.0f32;
        let mut line_w = 0.0f32;
        let mut nowrap_run_w = 0.0f32;

        for item in items {
            match item {
                InlineItem::LineBreak { .. } => {
                    max_w = max_w.max(line_w);
                    min_w = min_w.max(nowrap_run_w);
                    line_w = 0.0;
                    nowrap_run_w = 0.0;
                }
                InlineItem::Text {
                    is_space,
                    width,
                    nowrap,
                    ..
                } => {
                    line_w += width;
                    if nowrap {
                        nowrap_run_w += width;
                        min_w = min_w.max(nowrap_run_w);
                    } else {
                        nowrap_run_w = 0.0;
                        if !is_space {
                            min_w = min_w.max(width);
                        }
                    }
                }
                InlineItem::Image {
                    width,
                    margin_left,
                    margin_right,
                    ..
                }
                | InlineItem::Control {
                    width,
                    margin_left,
                    margin_right,
                    ..
                } => {
                    let tw = margin_left + width + margin_right;
                    min_w = min_w.max(tw);
                    line_w += tw;
                    nowrap_run_w = 0.0;
                }
                InlineItem::InlineBlock {
                    node_id,
                    margin_left,
                    margin_right,
                    ..
                } => {
                    let intr = dispatch_measure_intrinsic(ctx, node_id);
                    min_w = min_w.max(intr.min_content + margin_left + margin_right);
                    line_w += intr.max_content + margin_left + margin_right;
                    nowrap_run_w = 0.0;
                }
                InlineItem::InlineGap { width, .. } => {
                    line_w += width;
                }
                InlineItem::AbsPosAnchor { .. } => {}
            }
        }

        max_w = max_w.max(line_w);
        IntrinsicSizes {
            min_content: min_w,
            max_content: max_w.max(min_w),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_inline_items(
    ctx: &LayoutContext<'_>,
    node: NodeId,
    max_width: f32,
    inherited_bg: Color,
    inherited_dec: TextDecoration,
    prev_was_space: &mut bool,
    out: &mut Vec<InlineItem>,
    depth: u32,
) {
    if depth >= MAX_LAYOUT_DEPTH || ctx.is_not_rendered(node) {
        return;
    }

    match ctx.dom.kind(node) {
        NodeKind::Text => {
            let raw = ctx.dom.text(node);
            if raw.is_empty() {
                return;
            }
            let inh = ctx.styles.inherited(node);
            let font_id = FontId::from_inherited(inh);
            let font_size = inh.font_size.max(1.0);
            let line_height = inh.line_height.max(font_size * 1.15);
            let color = inh.color;
            let visible = inh.visibility == Visibility::Visible;
            let nowrap = matches!(inh.white_space, WhiteSpace::NoWrap | WhiteSpace::Pre);
            let dec = if inh.text_decoration != TextDecoration::None {
                inh.text_decoration
            } else {
                inherited_dec
            };
            let v_align = ctx
                .dom
                .parent(node)
                .map(|p| ctx.styles.box_style(p).vertical_align)
                .unwrap_or(VerticalAlign::Baseline);

            tokenize_text_into_items(
                ctx,
                node,
                raw,
                font_id,
                font_size,
                line_height,
                color,
                dec,
                inherited_bg,
                visible,
                nowrap,
                v_align,
                prev_was_space,
                out,
            );
        }
        NodeKind::Element => {
            let tag = ctx.dom.tag(node);
            let style = ctx.styles.box_style(node);
            let inh = ctx.styles.inherited(node);

            if ctx.is_visually_hidden_sr_only(node) || style.opacity == 0 {
                return;
            }
            if style.is_out_of_flow_positioned() {
                out.push(InlineItem::AbsPosAnchor { node_id: node });
                return;
            }

            if tag == TagId::Br {
                out.push(InlineItem::LineBreak {
                    line_height: inh.line_height.max(inh.font_size * 1.15),
                });
                *prev_was_space = true;
                return;
            }

            if crate::controls::is_renderable_image_object(ctx, node) {
                let edges = BoxEdges::resolve(style, max_width);
                let (w, h) = measure_image(ctx, node, max_width);
                let is_block = matches!(
                    style.display,
                    Display::Block | Display::Flex | Display::Grid | Display::Table
                );
                if is_block && !out.is_empty() && !matches!(out.last(), Some(InlineItem::LineBreak { .. })) {
                    out.push(InlineItem::LineBreak { line_height: 0.0 });
                }
                if w > 0.0 || h > 0.0 {
                    out.push(InlineItem::Image {
                        node_id: node,
                        width: w,
                        height: h,
                        margin_left: edges.margin_left,
                        margin_right: edges.margin_right,
                    });
                    *prev_was_space = false;
                }
                if is_block {
                    out.push(InlineItem::LineBreak { line_height: 0.0 });
                    *prev_was_space = true;
                }
                return;
            }

            if is_atomic_inline_element(ctx.dom, node)
                && !(tag == TagId::Button && style.display == Display::InlineFlex)
            {
                let edges = BoxEdges::resolve(style, max_width);
                if tag == TagId::Img {
                    let (w, h) = measure_image(ctx, node, max_width);
                    if w > 0.0 || h > 0.0 {
                        out.push(InlineItem::Image {
                            node_id: node,
                            width: w,
                            height: h,
                            margin_left: edges.margin_left,
                            margin_right: edges.margin_right,
                        });
                        *prev_was_space = false;
                    }
                } else if tag == TagId::Svg {
                    let (w, h) = measure_svg(ctx, node, max_width);
                    if w > 0.0 || h > 0.0 {
                        out.push(InlineItem::Image {
                            node_id: node,
                            width: w,
                            height: h,
                            margin_left: edges.margin_left,
                            margin_right: edges.margin_right,
                        });
                        *prev_was_space = false;
                    }
                } else {
                    let (w, h) = measure_form_control(ctx, node, max_width);
                    if w > 0.0 || h > 0.0 {
                        out.push(InlineItem::Control {
                            node_id: node,
                            width: w,
                            height: h,
                            margin_left: edges.margin_left,
                            margin_right: edges.margin_right,
                        });
                        *prev_was_space = false;
                    }
                }
                return;
            }

            if matches!(
                style.display,
                Display::InlineBlock | Display::InlineFlex | Display::InlineGrid
            ) {
                let edges = BoxEdges::resolve(style, max_width);
                let explicit_w = if max_width > 0.0 {
                    style.width.resolve(max_width)
                } else {
                    style.width.to_px_raw()
                };
                let w = if let Some(explicit) = explicit_w {
                    explicit + edges.horizontal_pb()
                } else {
                    let intr = dispatch_measure_intrinsic(ctx, node);
                    if max_width > 0.0 {
                        intr.max_content.min(max_width).max(intr.min_content)
                    } else {
                        intr.max_content
                    }
                };
                out.push(InlineItem::InlineBlock {
                    node_id: node,
                    width: w,
                    margin_left: edges.margin_left,
                    margin_right: edges.margin_right,
                });
                *prev_was_space = false;
                return;
            }

            // Regular inline element (span, a, b, i, code, small, font, etc.)
            let bg = if !style.background_color.is_transparent() {
                apply_opacity(style.background_color, style.opacity)
            } else {
                inherited_bg
            };
            let dec = if inh.text_decoration != TextDecoration::None {
                inh.text_decoration
            } else {
                inherited_dec
            };

            let edges = BoxEdges::resolve(style, max_width);
            let left_pb = edges.border[3] + edges.padding[3];
            let right_pb = edges.border[1] + edges.padding[1];
            if edges.margin_left > 0.0 {
                out.push(InlineItem::InlineGap {
                    width: edges.margin_left,
                    bg_color: Color::TRANSPARENT,
                });
            }
            if left_pb > 0.0 {
                out.push(InlineItem::InlineGap {
                    width: left_pb,
                    bg_color: bg,
                });
            }

            if let Some(before) = ctx.styles.before(node) {
                emit_pseudo_inline_items(
                    ctx,
                    node,
                    before,
                    max_width,
                    bg,
                    dec,
                    prev_was_space,
                    out,
                );
            }

            for child in ctx.dom.children(node) {
                collect_inline_items(
                    ctx,
                    child,
                    max_width,
                    bg,
                    dec,
                    prev_was_space,
                    out,
                    depth + 1,
                );
            }

            if let Some(after) = ctx.styles.after(node) {
                emit_pseudo_inline_items(
                    ctx,
                    node,
                    after,
                    max_width,
                    bg,
                    dec,
                    prev_was_space,
                    out,
                );
            }

            if right_pb > 0.0 {
                out.push(InlineItem::InlineGap {
                    width: right_pb,
                    bg_color: bg,
                });
            }
            if edges.margin_right > 0.0 {
                out.push(InlineItem::InlineGap {
                    width: edges.margin_right,
                    bg_color: Color::TRANSPARENT,
                });
            }
        }
        NodeKind::Document | NodeKind::Comment => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_pseudo_inline_items(
    ctx: &LayoutContext<'_>,
    node: NodeId,
    pseudo: &css::PseudoElementStyle,
    max_width: f32,
    inherited_bg: Color,
    inherited_dec: TextDecoration,
    prev_was_space: &mut bool,
    out: &mut Vec<InlineItem>,
) {
    if pseudo.content.is_empty()
        || pseudo.box_style.display == Display::None
        || pseudo.box_style.opacity == 0
    {
        return;
    }
    let inh = &pseudo.inherited;
    let style = &pseudo.box_style;
    let font_id = FontId::from_inherited(inh);
    let font_size = inh.font_size.max(1.0);
    let line_height = inh.line_height.max(font_size * 1.15);
    let color = inh.color;
    let visible = inh.visibility == Visibility::Visible;
    let nowrap = matches!(inh.white_space, WhiteSpace::NoWrap | WhiteSpace::Pre);
    let bg = if !style.background_color.is_transparent() {
        apply_opacity(style.background_color, style.opacity)
    } else {
        inherited_bg
    };
    let dec = if inh.text_decoration != TextDecoration::None {
        inh.text_decoration
    } else {
        inherited_dec
    };
    let edges = BoxEdges::resolve(style, max_width);
    let left_pb = edges.border[3] + edges.padding[3];
    let right_pb = edges.border[1] + edges.padding[1];
    if edges.margin_left > 0.0 {
        out.push(InlineItem::InlineGap {
            width: edges.margin_left,
            bg_color: Color::TRANSPARENT,
        });
    }
    if left_pb > 0.0 {
        out.push(InlineItem::InlineGap {
            width: left_pb,
            bg_color: bg,
        });
    }
    tokenize_text_into_items(
        ctx,
        node,
        &pseudo.content,
        font_id,
        font_size,
        line_height,
        color,
        dec,
        bg,
        visible,
        nowrap,
        style.vertical_align,
        prev_was_space,
        out,
    );
    if right_pb > 0.0 {
        out.push(InlineItem::InlineGap {
            width: right_pb,
            bg_color: bg,
        });
    }
    if edges.margin_right > 0.0 {
        out.push(InlineItem::InlineGap {
            width: edges.margin_right,
            bg_color: Color::TRANSPARENT,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn tokenize_text_into_items(
    ctx: &LayoutContext<'_>,
    node_id: NodeId,
    raw: &str,
    font_id: FontId,
    font_size: f32,
    line_height: f32,
    color: Color,
    decoration: TextDecoration,
    bg_color: Color,
    visible: bool,
    nowrap: bool,
    vertical_align: VerticalAlign,
    prev_was_space: &mut bool,
    out: &mut Vec<InlineItem>,
) {
    if font_size <= 0.1 {
        return;
    }
    let mut word = String::new();

    for ch in raw.chars() {
        let is_ws = ch == ' ' || ch == '\t' || ch == '\n' || ch == '\r' || ch == '\x0c';
        if is_ws {
            if !word.is_empty() {
                let w = ctx.fonts.measure_text(font_id, &word, font_size);
                out.push(InlineItem::Text {
                    node_id,
                    text: std::mem::take(&mut word),
                    is_space: false,
                    font_id,
                    font_size,
                    line_height,
                    color,
                    decoration,
                    bg_color,
                    visible,
                    nowrap,
                    vertical_align,
                    width: w,
                });
                *prev_was_space = false;
            }
            if !*prev_was_space {
                let sp_w = ctx.fonts.char_advance(font_id, ' ', font_size);
                out.push(InlineItem::Text {
                    node_id,
                    text: " ".to_string(),
                    is_space: true,
                    font_id,
                    font_size,
                    line_height,
                    color,
                    decoration,
                    bg_color,
                    visible,
                    nowrap,
                    vertical_align,
                    width: sp_w,
                });
                *prev_was_space = true;
            }
        } else {
            word.push(ch);
        }
    }

    if !word.is_empty() {
        let w = ctx.fonts.measure_text(font_id, &word, font_size);
        out.push(InlineItem::Text {
            node_id,
            text: word,
            is_space: false,
            font_id,
            font_size,
            line_height,
            color,
            decoration,
            bg_color,
            visible,
            nowrap,
            vertical_align,
            width: w,
        });
        *prev_was_space = false;
    }
}

#[allow(clippy::too_many_arguments)]
fn split_overlong_word(
    ctx: &LayoutContext<'_>,
    item: InlineItem,
    font_id: FontId,
    font_size: f32,
    max_width: f32,
    lines: &mut Vec<Vec<InlineItem>>,
    cur_line: &mut Vec<InlineItem>,
    cur_w: &mut f32,
) {
    let InlineItem::Text {
        node_id,
        text,
        line_height,
        color,
        decoration,
        bg_color,
        visible,
        vertical_align,
        ..
    } = item
    else {
        return;
    };

    let mut chunk = String::new();
    let mut chunk_w = 0.0f32;
    for ch in text.chars() {
        let cw = ctx.fonts.char_advance(font_id, ch, font_size);
        if !chunk.is_empty() && *cur_w + chunk_w + cw > max_width {
            cur_line.push(InlineItem::Text {
                node_id,
                text: std::mem::take(&mut chunk),
                is_space: false,
                font_id,
                font_size,
                line_height,
                color,
                decoration,
                bg_color,
                visible,
                nowrap: false,
                vertical_align,
                width: chunk_w,
            });
            lines.push(std::mem::take(cur_line));
            *cur_w = 0.0;
            chunk_w = 0.0;
        }
        chunk.push(ch);
        chunk_w += cw;
    }

    if !chunk.is_empty() {
        *cur_w += chunk_w;
        cur_line.push(InlineItem::Text {
            node_id,
            text: chunk,
            is_space: false,
            font_id,
            font_size,
            line_height,
            color,
            decoration,
            bg_color,
            visible,
            nowrap: false,
            vertical_align,
            width: chunk_w,
        });
    }
}

fn trim_line_trailing_space(line: &mut Vec<InlineItem>) {
    while matches!(line.last(), Some(InlineItem::Text { is_space: true, .. })) {
        line.pop();
    }
}

/// Computes the available horizontal span `(line_y, line_x, line_w)` for a single line box
/// of estimated height `est_h` starting at `start_y`, shortening around any active floats
/// intersecting `[line_y, line_y + est_h)` (CSS 2.1 §9.5).
fn float_span_for_line(
    floats: &[crate::fc::ActiveFloat],
    base_x: f32,
    base_w: f32,
    start_y: f32,
    est_h: f32,
) -> (f32, f32, f32) {
    let min_readable = 80.0f32.min(base_w);
    let mut y = start_y;
    for _ in 0..=floats.len() {
        let mut left = base_x;
        let mut right = base_x + base_w;
        let mut next_y = f32::INFINITY;
        let mut has_overlap = false;
        let band_bottom = y + est_h;
        for af in floats {
            if af.top < band_bottom - 0.5 && af.bottom > y + 0.5 {
                has_overlap = true;
                if af.bottom > y + 0.5 {
                    next_y = next_y.min(af.bottom);
                }
                match af.side {
                    css::Float::Left => left = left.max(af.right + 8.0),
                    css::Float::Right => right = right.min(af.left - 8.0),
                    css::Float::None => {}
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
    (y, base_x, base_w)
}

fn place_and_paint_line(
    ctx: &mut LayoutContext<'_>,
    line: &[InlineItem],
    x: f32,
    y: f32,
    max_width: f32,
    text_align: TextAlign,
    abs_anchors: &mut Vec<(NodeId, f32, f32)>,
) -> f32 {
    // 1. Compute total line width and height (laying out any inline-blocks first to learn height).
    let mut line_w = 0.0f32;
    let mut line_h = 0.0f32;

    for item in line {
        match item {
            InlineItem::Text {
                width, line_height, ..
            } => {
                line_w += *width;
                line_h = line_h.max(*line_height);
            }
            InlineItem::LineBreak { line_height, .. } => {
                line_h = line_h.max(*line_height);
            }
            InlineItem::Image {
                width,
                height,
                margin_left,
                margin_right,
                ..
            }
            | InlineItem::Control {
                width,
                height,
                margin_left,
                margin_right,
                ..
            } => {
                line_w += margin_left + width + margin_right;
                line_h = line_h.max(*height);
            }
            InlineItem::InlineBlock {
                width,
                margin_left,
                margin_right,
                ..
            } => {
                line_w += margin_left + width + margin_right;
                line_h = line_h.max(16.0);
            }
            InlineItem::InlineGap { width, .. } => {
                line_w += *width;
            }
            InlineItem::AbsPosAnchor { .. } => {}
        }
    }

    if line_h <= 0.0 {
        line_h = 19.2;
    }

    let offset_x = match text_align {
        TextAlign::Left | TextAlign::Justify => 0.0,
        TextAlign::Center => ((max_width - line_w) * 0.5).max(0.0),
        TextAlign::Right => (max_width - line_w).max(0.0),
    };

    // 2. Emit items in order, coalescing adjacent compatible Text runs on the same line
    //    for cleaner DisplayList and faster rasterization.
    struct PlacedInlineBlock {
        rect_start: usize,
        rect_end: usize,
        cmd_start: usize,
        cmd_end: usize,
        border_h: f32,
        vertical_align: VerticalAlign,
    }
    struct PlacedTextRun {
        rect_start: usize,
        rect_end: usize,
        cmd_start: usize,
        cmd_end: usize,
        used_line_h: f32,
    }
    let mut placed_ibs: Vec<PlacedInlineBlock> = Vec::new();
    let mut placed_texts: Vec<PlacedTextRun> = Vec::new();

    let mut cur_x = x + offset_x;
    let mut i = 0;
    while i < line.len() {
        match &line[i] {
            InlineItem::Text {
                node_id: _,
                text,
                font_id,
                font_size,
                color,
                decoration,
                bg_color,
                visible,
                vertical_align,
                width,
                ..
            } => {
                let text_rect_start = ctx.arena.rects.len();
                let text_cmd_start = ctx.arena.display_list.len();
                let used_lh = line_h;

                // Coalesce consecutive text tokens from the same DOM node with identical styling.
                let start_x = cur_x;
                let mut combined = text.clone();
                let mut total_w = *width;
                let mut j = i + 1;
                while j < line.len() {
                    if let InlineItem::Text {
                        text: t2,
                        font_id: f2,
                        font_size: s2,
                        color: c2,
                        decoration: d2,
                        bg_color: b2,
                        visible: v2,
                        vertical_align: va2,
                        width: w2,
                        ..
                    } = &line[j]
                        && *f2 == *font_id
                        && (*s2 - *font_size).abs() < 0.01
                        && *c2 == *color
                        && *d2 == *decoration
                        && *b2 == *bg_color
                        && *v2 == *visible
                        && *va2 == *vertical_align
                    {
                        combined.push_str(t2);
                        total_w += *w2;
                        j += 1;
                    } else {
                        break;
                    }
                }

                let rect = [start_x, y, total_w, line_h];
                let mut k_x = start_x;
                for item in &line[i..j] {
                    if let InlineItem::Text { node_id: nk, width: wk, .. } = item {
                        let rk = [k_x, y, *wk, line_h];
                        ctx.arena.push_box(*nk, rk);
                        record_inline_ancestors(ctx, *nk, rk);
                        k_x += *wk;
                    }
                }

                if *visible {
                    if !bg_color.is_transparent() {
                        ctx.arena.display_list.push(DrawCmd::FillRect {
                            rect,
                            color: *bg_color,
                            border_radius: 0,
                        });
                    }
                    let mut baseline = y + ctx.fonts.baseline_offset(*font_id, *font_size, line_h);
                    match vertical_align {
                        VerticalAlign::Super => baseline -= *font_size * 0.3,
                        VerticalAlign::Sub => baseline += *font_size * 0.2,
                        _ => {}
                    }
                    ctx.arena.display_list.push(DrawCmd::DrawText {
                        x: start_x,
                        y,
                        baseline,
                        text: combined,
                        font_id: *font_id,
                        font_size: *font_size,
                        color: *color,
                    });

                    match decoration {
                        TextDecoration::Underline => {
                            let uy = baseline + (*font_size * 0.12).max(1.5);
                            ctx.arena.display_list.push(DrawCmd::DrawLine {
                                x1: start_x,
                                y1: uy,
                                x2: start_x + total_w,
                                y2: uy,
                                thickness: (*font_size / 14.0).clamp(1.0, 2.0),
                                color: *color,
                            });
                        }
                        TextDecoration::LineThrough => {
                            let ly = baseline - *font_size * 0.3;
                            ctx.arena.display_list.push(DrawCmd::DrawLine {
                                x1: start_x,
                                y1: ly,
                                x2: start_x + total_w,
                                y2: ly,
                                thickness: (*font_size / 14.0).clamp(1.0, 2.0),
                                color: *color,
                            });
                        }
                        TextDecoration::Overline => {
                            let oy = y + 1.0;
                            ctx.arena.display_list.push(DrawCmd::DrawLine {
                                x1: start_x,
                                y1: oy,
                                x2: start_x + total_w,
                                y2: oy,
                                thickness: (*font_size / 14.0).clamp(1.0, 2.0),
                                color: *color,
                            });
                        }
                        TextDecoration::None => {}
                    }
                }

                placed_texts.push(PlacedTextRun {
                    rect_start: text_rect_start,
                    rect_end: ctx.arena.rects.len(),
                    cmd_start: text_cmd_start,
                    cmd_end: ctx.arena.display_list.len(),
                    used_line_h: used_lh,
                });

                cur_x += total_w;
                i = j;
            }
            InlineItem::LineBreak { .. } => {
                i += 1;
            }
            InlineItem::Image {
                node_id,
                width,
                height,
                margin_left,
                margin_right,
            } => {
                cur_x += *margin_left;
                let iy = y + (line_h - *height).max(0.0);
                let rect = [cur_x, iy, *width, *height];
                if ctx.dom.tag(*node_id) == TagId::Svg {
                    paint_svg(ctx, *node_id, rect);
                } else {
                    paint_image(ctx, *node_id, rect);
                }
                cur_x += *width + *margin_right;
                i += 1;
            }
            InlineItem::Control {
                node_id,
                width,
                height,
                margin_left,
                margin_right,
            } => {
                cur_x += *margin_left;
                let cy = y + ((line_h - *height) * 0.5).max(0.0);
                paint_form_control(ctx, *node_id, [cur_x, cy, *width, *height]);
                cur_x += *width + *margin_right;
                i += 1;
            }
            InlineItem::InlineBlock {
                node_id,
                width,
                margin_left,
                margin_right,
            } => {
                cur_x += *margin_left;
                let ib_rect_start = ctx.arena.rects.len();
                let ib_cmd_start = ctx.arena.display_list.len();
                let box_slot = ctx.arena.rects.len();
                ctx.arena.rects.push([0.0; 4]);
                ctx.arena.node_ids.push(*node_id);
                let v_align = ctx.styles.box_style(*node_id).vertical_align;
                let out = dispatch_layout(
                    ctx,
                    *node_id,
                    LayoutConstraints {
                        x: cur_x,
                        y,
                        available_width: *width,
                        available_height: None,
                    },
                );
                ctx.arena.rects[box_slot] = out.border_box;
                let ib_h = out.border_box[3];
                line_h = line_h.max(ib_h);
                placed_ibs.push(PlacedInlineBlock {
                    rect_start: ib_rect_start,
                    rect_end: ctx.arena.rects.len(),
                    cmd_start: ib_cmd_start,
                    cmd_end: ctx.arena.display_list.len(),
                    border_h: ib_h,
                    vertical_align: v_align,
                });
                cur_x += out.border_box[2].max(*width) + *margin_right;
                i += 1;
            }
            InlineItem::InlineGap { width, bg_color } => {
                if !bg_color.is_transparent() && *width > 0.0 {
                    ctx.arena.display_list.push(DrawCmd::FillRect {
                        rect: [cur_x, y, *width, line_h],
                        color: *bg_color,
                        border_radius: 0,
                    });
                }
                cur_x += *width;
                i += 1;
            }
            InlineItem::AbsPosAnchor { node_id } => {
                abs_anchors.push((*node_id, cur_x, y));
                i += 1;
            }
        }
    }

    // 3. Apply vertical alignment to inline-block items (e.g. `vertical-align: middle` tag pills)
    //    and re-center any earlier text runs if a taller inline-block expanded `line_h`.
    for ib in placed_ibs {
        let extra = (line_h - ib.border_h).max(0.0);
        if extra <= 0.01 {
            continue;
        }
        let dy = match ib.vertical_align {
            VerticalAlign::Top | VerticalAlign::Super => 0.0,
            VerticalAlign::Middle => extra * 0.5,
            VerticalAlign::Bottom | VerticalAlign::Sub => extra,
            VerticalAlign::Baseline => extra * 0.75,
        };
        if dy > 0.01 {
            crate::fc::translate_subrange(
                &mut ctx.arena,
                ib.rect_start..ib.rect_end,
                ib.cmd_start..ib.cmd_end,
                0.0,
                dy,
            );
        }
    }
    for tr in placed_texts {
        let dh = line_h - tr.used_line_h;
        if dh > 0.01 {
            crate::fc::translate_subrange(
                &mut ctx.arena,
                tr.rect_start..tr.rect_end,
                tr.cmd_start..tr.cmd_end,
                0.0,
                dh * 0.5,
            );
        }
    }

    line_h
}

fn record_inline_ancestors(ctx: &mut LayoutContext<'_>, node_id: NodeId, rect: [f32; 4]) {
    let mut cur = ctx.dom.parent(node_id);
    while let Some(p) = cur {
        if ctx.dom.kind(p) != NodeKind::Element {
            break;
        }
        if ctx.styles.box_style(p).display != Display::Inline {
            break;
        }
        ctx.arena.record_node_rect(p, rect);
        cur = ctx.dom.parent(p);
    }
}
