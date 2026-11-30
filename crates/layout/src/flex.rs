//! 1D Flexbox Formatting Context (`FlexFC`): `display: flex` and `display: inline-flex`,
//! `flex-direction`, `flex-wrap`, `justify-content`, `align-items`, `flex-grow`,
//! `flex-shrink`, `flex-basis`, `row-gap` / `column-gap`, and out-of-flow positioned children.

use core_arena::{NodeId, NodeKind};
use css::style::{AlignItems, FlexDirection, FlexStyle, FlexWrap, JustifyContent};
use css::{BoxSizing, BoxStyle, Display, Overflow, Position, Visibility};

use crate::display_list::DrawCmd;
use crate::fc::{
    BoxEdges, FormattingContext, IntrinsicSizes, LayoutConstraints, LayoutContext, LayoutOutput,
    apply_opacity, apply_subtree_opacity, clamp_width, dispatch_layout,
    dispatch_measure_intrinsic, layout_abspos_child, resolve_block_horizontal,
    resolve_content_width, resolve_definite_content_height, resolve_final_content_height,
    resolve_height_length, sort_display_list_by_stacking, stacking_key, translate_layout_range,
};
use crate::inline::InlineFC;

/// 1D Flexbox formatting context implementation.
#[derive(Copy, Clone, Debug, Default)]
pub struct FlexFC;

#[derive(Clone, Debug)]
struct FlexItem {
    node: NodeId,
    is_text: bool,
    style: BoxStyle,
    edges: BoxEdges,
    flex: FlexStyle,
    /// Hypothetical border-box main size before flexing.
    base_main: f32,
    /// Resolved border-box main size after flex-grow / flex-shrink.
    final_main: f32,
    /// Minimum border-box main size.
    min_main: f32,
    /// Maximum border-box main size.
    max_main: f32,
    /// Main-axis start/end margins.
    m_main_start: f32,
    m_main_end: f32,
    /// Cross-axis start/end margins.
    m_cross_start: f32,
    m_cross_end: f32,
    /// Whether main-axis start/end margins are `auto` (row mode).
    m_main_start_auto: bool,
    m_main_end_auto: bool,
}

impl FlexItem {
    #[inline]
    fn outer_base_main(&self) -> f32 {
        self.base_main + self.m_main_start + self.m_main_end
    }

    #[inline]
    fn outer_final_main(&self) -> f32 {
        self.final_main + self.m_main_start + self.m_main_end
    }
}

impl FormattingContext for FlexFC {
    fn layout(
        &self,
        ctx: &mut LayoutContext<'_>,
        node: NodeId,
        constraints: LayoutConstraints,
    ) -> LayoutOutput {
        let forced_w = ctx.forced_border_width.take();
        let forced_h = ctx.forced_border_height.take();

        let style = *ctx.styles.box_style(node);
        let inh = *ctx.styles.inherited(node);
        let container_flex = ctx.styles.flex_style(node);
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

        let (border_x, content_w) = if let Some(fw) = forced_w {
            let cw = (fw - edges.horizontal_pb()).max(0.0);
            (constraints.x + edges.margin_left, cw)
        } else if matches!(style.display, Display::InlineFlex | Display::InlineBlock)
            && style.width.is_auto()
        {
            let intr = self.measure_intrinsic(ctx, node);
            let avail_border =
                (constraints.available_width - edges.margin_left - edges.margin_right).max(0.0);
            let border_w = intr.max_content.min(avail_border);
            let cw = clamp_width(
                (border_w - edges.horizontal_pb()).max(0.0),
                &style,
                &edges,
                constraints.available_width,
            );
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

        // Reserve display list slots for background, border, and clip.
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

        // Establish containing block if positioned.
        let prev_cb = ctx.containing_block;
        let establishes_cb = style.establishes_containing_block();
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

        // Flex container establishes an independent BFC: isolate floats.
        let saved_floats = std::mem::take(&mut ctx.active_floats);

        // Collect in-flow flex items and deferred out-of-flow positioned children.
        let is_row = container_flex.direction.is_row();
        let row_gap = container_flex.row_gap.resolve_or_zero(definite_content_h.unwrap_or(0.0)).max(0.0);
        let col_gap = container_flex.column_gap.resolve_or_zero(content_w).max(0.0);
        let (main_gap, cross_gap) = if is_row {
            (col_gap, row_gap)
        } else {
            (row_gap, col_gap)
        };

        let children: Vec<NodeId> = ctx.dom.children(node).collect();
        let mut items: Vec<FlexItem> = Vec::with_capacity(children.len());
        let mut abs_children: Vec<(NodeId, usize)> = Vec::new();
        let mut item_orders: Vec<usize> = Vec::with_capacity(children.len());

        for (order, child) in children.into_iter().enumerate() {
            if ctx.is_not_rendered(child) {
                continue;
            }
            match ctx.dom.kind(child) {
                NodeKind::Text => {
                    if ctx.dom.text(child).chars().all(|c| c.is_ascii_whitespace()) {
                        continue;
                    }
                    let intr = InlineFC::measure_run_intrinsic(ctx, &[child]);
                    let item_style = BoxStyle::default();
                    let item_edges = BoxEdges::default();
                    let base_main = if is_row {
                        intr.max_content.min(content_w)
                    } else {
                        ctx.styles.inherited(child).line_height.max(16.0)
                    };
                    items.push(FlexItem {
                        node: child,
                        is_text: true,
                        style: item_style,
                        edges: item_edges,
                        flex: FlexStyle::default(),
                        base_main,
                        final_main: base_main,
                        min_main: if is_row { intr.min_content } else { 0.0 },
                        max_main: f32::INFINITY,
                        m_main_start: 0.0,
                        m_main_end: 0.0,
                        m_cross_start: 0.0,
                        m_cross_end: 0.0,
                        m_main_start_auto: false,
                        m_main_end_auto: false,
                    });
                    item_orders.push(order);
                }
                NodeKind::Element => {
                    let c_style = *ctx.styles.box_style(child);
                    if c_style.is_out_of_flow_positioned() {
                        abs_children.push((child, order));
                        continue;
                    }
                    let c_edges = BoxEdges::resolve(&c_style, content_w);
                    let c_flex = ctx.styles.flex_style(child);
                    let item = build_flex_item(
                        ctx,
                        child,
                        c_style,
                        c_edges,
                        c_flex,
                        is_row,
                        content_w,
                        definite_content_h,
                    );
                    items.push(item);
                    item_orders.push(order);
                }
                NodeKind::Document | NodeKind::Comment => {}
            }
        }

        let children_cmd_start = ctx.arena.display_list.len();
        let mut paint_slices: Vec<(usize, usize, i8, i32, usize)> = Vec::new();
        let auto_content_h = if is_row {
            layout_row_flex(
                ctx,
                &mut items,
                &item_orders,
                container_flex,
                content_x,
                content_y,
                content_w,
                definite_content_h,
                main_gap,
                cross_gap,
                &mut paint_slices,
            )
        } else {
            layout_column_flex(
                ctx,
                &mut items,
                &item_orders,
                container_flex,
                content_x,
                content_y,
                content_w,
                definite_content_h,
                main_gap,
                cross_gap,
                &mut paint_slices,
            )
        };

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
            for (abs_child, order) in abs_children {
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
                layout_abspos_child(ctx, abs_child, cb, (content_x, content_y));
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
        ctx.active_floats = saved_floats;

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

        LayoutOutput {
            border_box: final_border_box,
            margin_top: edges.margin_top,
            margin_bottom: edges.margin_bottom,
        }
    }

    fn measure_intrinsic(&self, ctx: &LayoutContext<'_>, node: NodeId) -> IntrinsicSizes {
        let style = ctx.styles.box_style(node);
        let edges = BoxEdges::resolve(style, 0.0);
        if ctx.is_visually_hidden_sr_only(node) {
            return IntrinsicSizes::default();
        }
        if let Some(px_w) = style.width.to_px_raw() {
            let outer = match style.box_sizing {
                BoxSizing::ContentBox => px_w + edges.horizontal_pb(),
                BoxSizing::BorderBox => px_w,
            } + edges.margin_left
                + edges.margin_right;
            return IntrinsicSizes {
                min_content: outer.max(0.0),
                max_content: outer.max(0.0),
            };
        }

        let flex = ctx.styles.flex_style(node);
        let is_row = flex.direction.is_row();
        let col_gap = flex.column_gap.to_px_raw().unwrap_or(0.0).max(0.0);

        let mut min_w = 0.0f32;
        let mut max_w = 0.0f32;
        let mut count = 0usize;

        for child in ctx.dom.children(node) {
            if ctx.is_not_rendered(child) {
                continue;
            }
            let intr = match ctx.dom.kind(child) {
                NodeKind::Text => {
                    if ctx.dom.text(child).chars().all(|c| c.is_ascii_whitespace()) {
                        continue;
                    }
                    InlineFC::measure_run_intrinsic(ctx, &[child])
                }
                NodeKind::Element => {
                    if ctx.styles.box_style(child).is_out_of_flow_positioned() {
                        continue;
                    }
                    dispatch_measure_intrinsic(ctx, child)
                }
                _ => continue,
            };
            if is_row {
                max_w += intr.max_content;
                if flex.wrap == FlexWrap::NoWrap {
                    min_w += intr.min_content;
                } else {
                    min_w = min_w.max(intr.min_content);
                }
            } else {
                min_w = min_w.max(intr.min_content);
                max_w = max_w.max(intr.max_content);
            }
            count += 1;
        }

        if is_row && count > 1 {
            let total_gap = col_gap * (count - 1) as f32;
            max_w += total_gap;
            if flex.wrap == FlexWrap::NoWrap {
                min_w += total_gap;
            }
        }

        let extra = edges.horizontal_pb() + edges.margin_left + edges.margin_right;
        IntrinsicSizes {
            min_content: (min_w + extra).max(0.0),
            max_content: (max_w + extra).max(0.0),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_flex_item(
    ctx: &LayoutContext<'_>,
    child: NodeId,
    style: BoxStyle,
    edges: BoxEdges,
    flex: FlexStyle,
    is_row: bool,
    content_w: f32,
    definite_h: Option<f32>,
) -> FlexItem {
    if is_row {
        let m_main_start = edges.margin_left;
        let m_main_end = edges.margin_right;
        let m_cross_start = edges.margin_top;
        let m_cross_end = edges.margin_bottom;

        let max_main_raw = style
            .max_width
            .resolve(content_w)
            .map(|v| match style.box_sizing {
                BoxSizing::ContentBox => v + edges.horizontal_pb(),
                BoxSizing::BorderBox => v,
            })
            .unwrap_or(f32::INFINITY)
            .max(0.0);

        let min_main = if style.min_width.is_zero() {
            if style.overflow == Overflow::Visible
                && !flex.flex_basis.is_auto()
                && !style.width.is_auto()
            {
                // CSS Flexbox §4.5: automatic minimum size is min(specified_size, content_size),
                // clamped by max_width. Measure children directly so item's own `width` doesn't
                // short-circuit `content_size`.
                let mut child_min_w = 0.0f32;
                let mut inline_buf: Vec<NodeId> = Vec::new();
                for gc in ctx.dom.children(child) {
                    if ctx.is_not_rendered(gc) {
                        continue;
                    }
                    if ctx.dom.kind(gc) == NodeKind::Element
                        && ctx.styles.box_style(gc).is_out_of_flow_positioned()
                    {
                        continue;
                    }
                    if ctx.is_block_level(gc) {
                        if !inline_buf.is_empty() {
                            child_min_w =
                                child_min_w.max(InlineFC::measure_run_intrinsic(ctx, &inline_buf).min_content);
                            inline_buf.clear();
                        }
                        child_min_w = child_min_w.max(dispatch_measure_intrinsic(ctx, gc).min_content);
                    } else {
                        inline_buf.push(gc);
                    }
                }
                if !inline_buf.is_empty() {
                    child_min_w =
                        child_min_w.max(InlineFC::measure_run_intrinsic(ctx, &inline_buf).min_content);
                }
                let content_size = (child_min_w + edges.horizontal_pb()).max(0.0);
                let specified_size = resolve_content_width(&style, &edges, content_w)
                    .map(|cw| cw + edges.horizontal_pb());
                let auto_min = match specified_size {
                    Some(s) => s.min(content_size),
                    None => content_size,
                };
                auto_min.min(max_main_raw).max(0.0)
            } else {
                0.0
            }
        } else if let Some(mw) = style.min_width.resolve(content_w) {
            match style.box_sizing {
                BoxSizing::ContentBox => mw + edges.horizontal_pb(),
                BoxSizing::BorderBox => mw,
            }
            .max(0.0)
        } else {
            0.0
        };

        let max_main = max_main_raw.max(min_main);

        let raw_base = if let Some(fb) = flex.flex_basis.resolve(content_w) {
            match style.box_sizing {
                BoxSizing::ContentBox => fb + edges.horizontal_pb(),
                BoxSizing::BorderBox => fb,
            }
        } else if let Some(cw) = resolve_content_width(&style, &edges, content_w) {
            cw + edges.horizontal_pb()
        } else {
            let intr = dispatch_measure_intrinsic(ctx, child);
            (intr.max_content - m_main_start - m_main_end).max(0.0)
        };
        let base_main = raw_base.clamp(min_main, max_main);

        FlexItem {
            node: child,
            is_text: false,
            style,
            edges,
            flex,
            base_main,
            final_main: base_main,
            min_main,
            max_main,
            m_main_start,
            m_main_end,
            m_cross_start,
            m_cross_end,
            m_main_start_auto: edges.margin_left_auto,
            m_main_end_auto: edges.margin_right_auto,
        }
    } else {
        let m_main_start = edges.margin_top;
        let m_main_end = edges.margin_bottom;
        let m_cross_start = edges.margin_left;
        let m_cross_end = edges.margin_right;

        let min_main = if let Some(mh) = resolve_height_length(style.min_height, definite_h) {
            match style.box_sizing {
                BoxSizing::ContentBox => mh + edges.vertical_pb(),
                BoxSizing::BorderBox => mh,
            }
            .max(0.0)
        } else if style.overflow == Overflow::Visible && !flex.flex_basis.is_auto() {
            resolve_height_length(style.height, definite_h)
                .map(|h| match style.box_sizing {
                    BoxSizing::ContentBox => h + edges.vertical_pb(),
                    BoxSizing::BorderBox => h,
                })
                .unwrap_or(0.0)
                .max(0.0)
        } else {
            0.0
        };

        let max_main = resolve_height_length(style.max_height, definite_h)
            .map(|v| match style.box_sizing {
                BoxSizing::ContentBox => v + edges.vertical_pb(),
                BoxSizing::BorderBox => v,
            })
            .unwrap_or(f32::INFINITY)
            .max(min_main);

        let raw_base = if let Some(fb) = resolve_height_length(flex.flex_basis, definite_h) {
            match style.box_sizing {
                BoxSizing::ContentBox => fb + edges.vertical_pb(),
                BoxSizing::BorderBox => fb,
            }
        } else if let Some(h) = resolve_height_length(style.height, definite_h) {
            match style.box_sizing {
                BoxSizing::ContentBox => h + edges.vertical_pb(),
                BoxSizing::BorderBox => h,
            }
        } else {
            // Auto height in column flex: 0.0 sentinel resolved during layout.
            0.0
        };
        let base_main = raw_base.clamp(min_main, max_main);

        FlexItem {
            node: child,
            is_text: false,
            style,
            edges,
            flex,
            base_main,
            final_main: base_main,
            min_main,
            max_main,
            m_main_start,
            m_main_end,
            m_cross_start,
            m_cross_end,
            m_main_start_auto: false,
            m_main_end_auto: false,
        }
    }
}

/// Breaks flex items into lines according to `flex-wrap`.
fn build_flex_lines(
    items: &[FlexItem],
    wrap: FlexWrap,
    main_limit: f32,
    main_gap: f32,
) -> Vec<std::ops::Range<usize>> {
    if items.is_empty() {
        return Vec::new();
    }
    if wrap == FlexWrap::NoWrap || !main_limit.is_finite() {
        return std::iter::once(0..items.len()).collect();
    }

    let mut lines = Vec::new();
    let mut start = 0usize;
    let mut line_used = 0.0f32;

    for (i, item) in items.iter().enumerate() {
        let outer = item.outer_base_main();
        if i > start && line_used + main_gap + outer > main_limit + 0.01 {
            lines.push(start..i);
            start = i;
            line_used = outer;
        } else {
            if i > start {
                line_used += main_gap;
            }
            line_used += outer;
        }
    }
    lines.push(start..items.len());

    if wrap == FlexWrap::WrapReverse {
        lines.reverse();
    }
    lines
}

/// Resolves `flex-grow` and `flex-shrink` for a single flex line.
fn resolve_flexible_lengths(line: &mut [FlexItem], main_limit: f32, main_gap: f32) {
    if line.is_empty() || !main_limit.is_finite() {
        return;
    }
    let total_gaps = main_gap * line.len().saturating_sub(1) as f32;
    let used: f32 = line.iter().map(FlexItem::outer_base_main).sum::<f32>() + total_gaps;
    let free = main_limit - used;

    if free > 0.01 {
        let total_grow: f32 = line.iter().map(|it| it.flex.flex_grow.max(0.0)).sum();
        if total_grow > 0.0 {
            for it in line.iter_mut() {
                let g = it.flex.flex_grow.max(0.0);
                if g > 0.0 {
                    let delta = free * (g / total_grow);
                    it.final_main = (it.base_main + delta).clamp(it.min_main, it.max_main);
                }
            }
        }
    } else if free < -0.01 {
        let overflow = -free;
        let total_scaled: f32 = line
            .iter()
            .map(|it| it.flex.flex_shrink.max(0.0) * it.base_main.max(1.0))
            .sum();
        if total_scaled > 0.0 {
            for it in line.iter_mut() {
                let weight = it.flex.flex_shrink.max(0.0) * it.base_main.max(1.0);
                if weight > 0.0 {
                    let delta = overflow * (weight / total_scaled);
                    it.final_main = (it.base_main - delta).clamp(it.min_main, it.max_main);
                }
            }
        }
    }
}

/// Computes `(initial_offset, extra_between_items)` for `justify-content`.
#[inline]
fn justify_offsets(justify: JustifyContent, remaining: f32, count: usize) -> (f32, f32) {
    if remaining <= 0.0 || count == 0 {
        return (0.0, 0.0);
    }
    match justify {
        JustifyContent::FlexStart => (0.0, 0.0),
        JustifyContent::FlexEnd => (remaining, 0.0),
        JustifyContent::Center => (remaining * 0.5, 0.0),
        JustifyContent::SpaceBetween => {
            if count > 1 {
                (0.0, remaining / (count - 1) as f32)
            } else {
                (0.0, 0.0)
            }
        }
        JustifyContent::SpaceAround => {
            let slot = remaining / count as f32;
            (slot * 0.5, slot)
        }
        JustifyContent::SpaceEvenly => {
            let slot = remaining / (count + 1) as f32;
            (slot, slot)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn layout_row_flex(
    ctx: &mut LayoutContext<'_>,
    items: &mut [FlexItem],
    item_orders: &[usize],
    container_flex: FlexStyle,
    content_x: f32,
    content_y: f32,
    content_w: f32,
    definite_h: Option<f32>,
    main_gap: f32,
    cross_gap: f32,
    paint_slices: &mut Vec<(usize, usize, i8, i32, usize)>,
) -> f32 {
    let lines = build_flex_lines(items, container_flex.wrap, content_w, main_gap);
    let single_line = lines.len() == 1;
    let is_reverse = container_flex.direction == FlexDirection::RowReverse;
    let mut cur_y = content_y;

    for (line_idx, range) in lines.into_iter().enumerate() {
        if line_idx > 0 {
            cur_y += cross_gap;
        }
        let range_start = range.start;
        let line_slice = &mut items[range];
        resolve_flexible_lengths(line_slice, content_w, main_gap);

        let count = line_slice.len();
        let total_gaps = main_gap * count.saturating_sub(1) as f32;
        let total_items: f32 = line_slice.iter().map(FlexItem::outer_final_main).sum();
        let mut remaining = (content_w - total_items - total_gaps).max(0.0);

        // Distribute remaining free space to `margin: auto` on the main axis first.
        let auto_margins: usize = line_slice
            .iter()
            .map(|it| usize::from(it.m_main_start_auto) + usize::from(it.m_main_end_auto))
            .sum();
        if auto_margins > 0 && remaining > 0.0 {
            let per_auto = remaining / auto_margins as f32;
            for it in line_slice.iter_mut() {
                if it.m_main_start_auto {
                    it.m_main_start = per_auto;
                }
                if it.m_main_end_auto {
                    it.m_main_end = per_auto;
                }
            }
            remaining = 0.0;
        }

        let (initial_off, extra_between) =
            justify_offsets(container_flex.justify_content, remaining, count);

        let mut order: Vec<usize> = (0..count).collect();
        if is_reverse {
            order.reverse();
        }

        // First pass on this line: lay out items at `(item_x, cur_y)` and record spans for cross alignment.
        struct PlacedItem {
            rect_start: usize,
            rect_end: usize,
            cmd_start: usize,
            cmd_end: usize,
            box_slot: Option<usize>,
            border_h: f32,
            m_top: f32,
            m_bottom: f32,
            auto_height: bool,
        }
        let mut placed: Vec<PlacedItem> = Vec::with_capacity(count);
        let mut cur_x = content_x + initial_off;
        let mut line_cross_h = 0.0f32;

        for (pos, &idx) in order.iter().enumerate() {
            if pos > 0 {
                cur_x += main_gap + extra_between;
            }
            let item = &line_slice[idx];
            let item_y = cur_y + item.m_cross_start;
            let rect_start = ctx.arena.rects.len();
            let cmd_start = ctx.arena.display_list.len();

            if item.is_text {
                let item_x = cur_x + item.m_main_start;
                let h = InlineFC::layout_run(
                    ctx,
                    &[item.node],
                    item_x,
                    item_y,
                    item.final_main.max(1.0),
                    ctx.styles.inherited(item.node).text_align,
                );
                let outer_h = item.m_cross_start + h + item.m_cross_end;
                line_cross_h = line_cross_h.max(outer_h);
                placed.push(PlacedItem {
                    rect_start,
                    rect_end: ctx.arena.rects.len(),
                    cmd_start,
                    cmd_end: ctx.arena.display_list.len(),
                    box_slot: None,
                    border_h: h,
                    m_top: item.m_cross_start,
                    m_bottom: item.m_cross_end,
                    auto_height: true,
                });
                let cmd_end = ctx.arena.display_list.len();
                if cmd_end > cmd_start {
                    paint_slices.push((cmd_start, cmd_end, 0, 0, item_orders[range_start + idx]));
                }
            } else {
                // `BlockFC` / `FlexFC` add `edges.margin_left`, which is `0.0` when `margin-left: auto`,
                // so offset `x` explicitly by the resolved auto margin on the main axis.
                let auto_start_off = if item.m_main_start_auto {
                    item.m_main_start
                } else {
                    0.0
                };
                let non_auto_start = if item.m_main_start_auto {
                    0.0
                } else {
                    item.m_main_start
                };
                let non_auto_end = if item.m_main_end_auto {
                    0.0
                } else {
                    item.m_main_end
                };
                let item_x = cur_x + auto_start_off;

                let box_slot = ctx.arena.rects.len();
                ctx.arena.rects.push([0.0; 4]);
                ctx.arena.node_ids.push(item.node);

                ctx.forced_border_width = Some(item.final_main);
                let out = dispatch_layout(
                    ctx,
                    item.node,
                    LayoutConstraints {
                        x: item_x,
                        y: item_y,
                        available_width: item.final_main + non_auto_start + non_auto_end,
                        available_height: definite_h,
                    },
                );
                ctx.arena.rects[box_slot] = out.border_box;
                let outer_h = item.m_cross_start + out.border_box[3] + item.m_cross_end;
                line_cross_h = line_cross_h.max(outer_h);
                placed.push(PlacedItem {
                    rect_start,
                    rect_end: ctx.arena.rects.len(),
                    cmd_start,
                    cmd_end: ctx.arena.display_list.len(),
                    box_slot: Some(box_slot),
                    border_h: out.border_box[3],
                    m_top: item.m_cross_start,
                    m_bottom: item.m_cross_end,
                    auto_height: item.style.height.is_auto(),
                });
                let cmd_end = ctx.arena.display_list.len();
                if cmd_end > cmd_start {
                    let (layer, z) = stacking_key(ctx, item.node, true);
                    paint_slices.push((cmd_start, cmd_end, layer, z, item_orders[range_start + idx]));
                }
            }

            cur_x += item.outer_final_main();
        }

        let align_cross_h = if single_line
            && let Some(dh) = definite_h
        {
            dh
        } else {
            line_cross_h
        };
        if single_line
            && let Some(dh) = definite_h
        {
            line_cross_h = line_cross_h.max(dh);
        }

        // Second pass on this line: apply `align-items`.
        for p in &placed {
            let outer_h = p.m_top + p.border_h + p.m_bottom;
            let extra = align_cross_h - outer_h;
            match container_flex.align_items {
                AlignItems::FlexStart | AlignItems::Baseline => {}
                AlignItems::Center => {
                    if extra.abs() > 0.01 {
                        crate::fc::translate_subrange(
                            &mut ctx.arena,
                            p.rect_start..p.rect_end,
                            p.cmd_start..p.cmd_end,
                            0.0,
                            extra * 0.5,
                        );
                    }
                }
                AlignItems::FlexEnd => {
                    if extra.abs() > 0.01 {
                        crate::fc::translate_subrange(
                            &mut ctx.arena,
                            p.rect_start..p.rect_end,
                            p.cmd_start..p.cmd_end,
                            0.0,
                            extra,
                        );
                    }
                }
                AlignItems::Stretch => {
                    if extra > 0.01
                        && p.auto_height
                        && let Some(slot) = p.box_slot
                    {
                        let stretched_h = (line_cross_h - p.m_top - p.m_bottom).max(p.border_h);
                        ctx.arena.rects[slot][3] = stretched_h;
                        let nid = ctx.arena.node_ids[slot];
                        ctx.arena.node_rects[nid.index()][3] = stretched_h;
                        // Expand the item's own background/border commands if they were emitted at cmd_start.
                        for cmd in &mut ctx.arena.display_list[p.cmd_start..p.cmd_end] {
                            match cmd {
                                DrawCmd::FillRect { rect, .. }
                                | DrawCmd::BackgroundImage { rect, .. }
                                | DrawCmd::BorderRect { rect, .. }
                                    if (rect[3] - p.border_h).abs() < 0.5 =>
                                {
                                    rect[3] = stretched_h;
                                }
                                _ => break,
                            }
                        }
                    }
                }
            }
        }

        cur_y += line_cross_h;
    }

    (cur_y - content_y).max(0.0)
}

#[allow(clippy::too_many_arguments)]
fn layout_column_flex(
    ctx: &mut LayoutContext<'_>,
    items: &mut [FlexItem],
    item_orders: &[usize],
    container_flex: FlexStyle,
    content_x: f32,
    content_y: f32,
    content_w: f32,
    definite_h: Option<f32>,
    main_gap: f32,
    _cross_gap: f32,
    paint_slices: &mut Vec<(usize, usize, i8, i32, usize)>,
) -> f32 {
    if items.is_empty() {
        return 0.0;
    }

    let is_reverse = container_flex.direction == FlexDirection::ColumnReverse;
    let count = items.len();
    let total_gaps = main_gap * count.saturating_sub(1) as f32;

    // If the column flex container has a definite height and any item has flex_grow/flex_shrink,
    // resolve flexible heights against definite_h.
    let has_flex_sizing = definite_h.is_some()
        && items
            .iter()
            .any(|it| it.flex.flex_grow > 0.0 || !it.flex.flex_basis.is_auto());
    if let Some(dh) = definite_h
        && has_flex_sizing
    {
        resolve_flexible_lengths(items, dh, main_gap);
    }

    let mut order: Vec<usize> = (0..count).collect();
    if is_reverse {
        order.reverse();
    }

    let block_rect_start = ctx.arena.rects.len();
    let block_cmd_start = ctx.arena.display_list.len();

    let mut cur_y = content_y;
    let mut item_spans: Vec<(usize, usize, f32)> = Vec::with_capacity(count);

    for (pos, &idx) in order.iter().enumerate() {
        if pos > 0 {
            cur_y += main_gap;
        }
        let item = &items[idx];
        let item_rect_start = ctx.arena.rects.len();
        let item_cmd_start = ctx.arena.display_list.len();

        let cross_avail = (content_w - item.m_cross_start - item.m_cross_end).max(0.0);
        let has_cross_auto = item.edges.margin_left_auto || item.edges.margin_right_auto;
        let min_w = item
            .style
            .min_width
            .resolve(content_w)
            .map(|w| w + item.edges.horizontal_pb())
            .unwrap_or(0.0);
        let item_border_w = if let Some(cw) = resolve_content_width(&item.style, &item.edges, content_w)
        {
            (cw + item.edges.horizontal_pb()).max(min_w)
        } else if container_flex.align_items == AlignItems::Stretch && !has_cross_auto {
            cross_avail.max(min_w)
        } else if item.is_text {
            InlineFC::measure_run_intrinsic(ctx, &[item.node])
                .max_content
                .clamp(min_w, cross_avail.max(min_w))
        } else {
            let intr = dispatch_measure_intrinsic(ctx, item.node);
            (intr.max_content - item.m_cross_start - item.m_cross_end)
                .clamp(min_w, cross_avail.max(min_w))
        };

        let cross_extra = (cross_avail - item_border_w).max(0.0);
        let cross_offset = if item.edges.margin_left_auto && item.edges.margin_right_auto {
            cross_extra * 0.5
        } else if item.edges.margin_left_auto {
            cross_extra
        } else if item.edges.margin_right_auto {
            0.0
        } else {
            match container_flex.align_items {
                AlignItems::Stretch | AlignItems::FlexStart | AlignItems::Baseline => 0.0,
                AlignItems::Center => cross_extra * 0.5,
                AlignItems::FlexEnd => cross_extra,
            }
        };

        let item_x = content_x + cross_offset;
        let item_y = cur_y + item.m_main_start;

        let forced_item_h = if has_flex_sizing && item.final_main > 0.0 {
            Some(item.final_main)
        } else if !item.flex.flex_basis.is_auto() && item.base_main > 0.0 {
            Some(item.base_main)
        } else {
            None
        };

        let used_h = if item.is_text {
            InlineFC::layout_run(
                ctx,
                &[item.node],
                item_x + item.m_cross_start,
                item_y,
                item_border_w.max(1.0),
                ctx.styles.inherited(item.node).text_align,
            )
        } else {
            let box_slot = ctx.arena.rects.len();
            ctx.arena.rects.push([0.0; 4]);
            ctx.arena.node_ids.push(item.node);

            ctx.forced_border_width = Some(item_border_w);
            ctx.forced_border_height = forced_item_h;
            let out = dispatch_layout(
                ctx,
                item.node,
                LayoutConstraints {
                    x: item_x,
                    y: item_y,
                    available_width: item_border_w + item.m_cross_start + item.m_cross_end,
                    available_height: definite_h,
                },
            );
            ctx.arena.rects[box_slot] = out.border_box;
            out.border_box[3]
        };

        let item_cmd_end = ctx.arena.display_list.len();
        if item_cmd_end > item_cmd_start {
            let (layer, z) = if item.is_text {
                (0, 0)
            } else {
                stacking_key(ctx, item.node, true)
            };
            paint_slices.push((item_cmd_start, item_cmd_end, layer, z, item_orders[idx]));
        }

        let outer_h = item.m_main_start + used_h + item.m_main_end;
        cur_y += outer_h;
        item_spans.push((item_rect_start, item_cmd_start, outer_h));
    }

    let total_used = (cur_y - content_y).max(0.0);

    // Apply `justify-content` vertically when container has a definite height.
    if let Some(dh) = definite_h {
        let remaining = (dh - total_used).max(0.0);
        if remaining > 0.01 {
            let (initial_off, extra_between) =
                justify_offsets(container_flex.justify_content, remaining, count);
            if extra_between <= 0.01 {
                if initial_off > 0.01 {
                    translate_layout_range(
                        &mut ctx.arena,
                        block_rect_start,
                        block_cmd_start,
                        0.0,
                        initial_off,
                    );
                }
            } else {
                for (i, &(r_start, c_start, _)) in item_spans.iter().enumerate() {
                    let dy = initial_off + extra_between * i as f32;
                    if dy > 0.01 {
                        let r_end = item_spans
                            .get(i + 1)
                            .map(|s| s.0)
                            .unwrap_or(ctx.arena.rects.len());
                        let c_end = item_spans
                            .get(i + 1)
                            .map(|s| s.1)
                            .unwrap_or(ctx.arena.display_list.len());
                        crate::fc::translate_subrange(&mut ctx.arena, r_start..r_end, c_start..c_end, 0.0, dy);
                    }
                }
            }
        }
    }

    let _ = total_gaps;
    total_used
}
