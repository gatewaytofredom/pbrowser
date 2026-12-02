//! 1D Flexbox Formatting Context (`FlexFC`): `display: flex` and `display: inline-flex`,
//! `flex-direction`, `flex-wrap`, `justify-content`, `align-items`, `flex-grow`,
//! `flex-shrink`, `flex-basis`, `row-gap` / `column-gap`, and out-of-flow positioned children.

use core_arena::{NodeId, NodeKind, TagId};
use css::style::{
    AlignContent, AlignItems, AlignSelf, FlexDirection, FlexStyle, FlexWrap, JustifyContent,
};
use css::{BoxSizing, BoxStyle, Display, Overflow, Position, Visibility};

use crate::display_list::DrawCmd;
use crate::fc::{
    BoxEdges, DeferredFixedEntry, DeferredFixedTarget, FlattenedItem, FormattingContext,
    IntrinsicSizes, LayoutConstraints, LayoutContext, LayoutOutput, apply_opacity,
    apply_sticky_offset, apply_subtree_opacity, begin_container_clip, clamp_intrinsic_sizes,
    clamp_width, collect_flattened_items, dispatch_layout, dispatch_measure_intrinsic,
    end_container_clip, layout_abspos_child, layout_deferred_fixed_entry,
    resolve_block_horizontal, resolve_content_width, resolve_definite_content_height,
    resolve_final_content_height, resolve_height_length, sort_clipped_stacking_context,
    sort_display_list_by_stacking, stacking_key, translate_layout_range,
};
use crate::inline::InlineFC;
use crate::pseudo::{
    is_pseudo_rendered, layout_pseudo_abspos, layout_pseudo_box, measure_pseudo_intrinsic,
    pseudo_stacking_key,
};

/// 1D Flexbox formatting context implementation.
#[derive(Copy, Clone, Debug, Default)]
pub struct FlexFC;

#[derive(Copy, Clone, Debug)]
enum FlexItemKind {
    Node(NodeId),
    Text(NodeId),
    Pseudo { owner: NodeId, is_before: bool },
}

#[derive(Copy, Clone, Debug)]
enum FlexAbsEntry {
    Node { node: NodeId, order: usize },
    Pseudo { owner: NodeId, is_before: bool, order: usize },
}

#[derive(Clone, Debug)]
struct FlexItem {
    kind: FlexItemKind,
    /// Text nodes of an anonymous text item (CSS Flexbox §4: contiguous text forms one item).
    text_run: Vec<NodeId>,
    style: BoxStyle,
    edges: BoxEdges,
    flex: FlexStyle,
    align_self: AlignSelf,
    /// Unclamped flex base size (CSS Flexbox §9.2).
    raw_base_main: f32,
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
    /// Whether cross-axis start/end margins are `auto`.
    m_cross_start_auto: bool,
    m_cross_end_auto: bool,
}

impl FlexItem {
    #[inline]
    fn outer_raw_base_main(&self) -> f32 {
        self.raw_base_main + self.m_main_start + self.m_main_end
    }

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

        let style = ctx.effective_box_style(node);
        let inh = *ctx.styles.inherited(node);
        let container_flex = ctx.styles.flex_style(node);
        let container_align = ctx.styles.box_alignment(node);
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

        let child_rect_start = ctx.arena.rects.len();
        let clip_state = begin_container_clip(
            ctx,
            node,
            &style,
            &edges,
            [border_x, border_y, border_w, 0.0],
            definite_content_h,
            child_rect_start,
        );

        // Establish containing block if positioned or transformed.
        let prev_cb = ctx.containing_block;
        let prev_fixed_cb = ctx.fixed_cb;
        let establishes_cb = style.establishes_containing_block() || style.has_transform();
        if establishes_cb {
            let pad_x = border_x + edges.border[BoxStyle::LEFT];
            let pad_y = border_y + edges.border[BoxStyle::TOP];
            let pad_w = (border_w - edges.border[BoxStyle::LEFT] - edges.border[BoxStyle::RIGHT])
                .max(0.0);
            let pad_h = definite_content_h
                .map(|ch| ch + edges.padding[BoxStyle::TOP] + edges.padding[BoxStyle::BOTTOM])
                .unwrap_or(prev_cb[3]);
            ctx.containing_block = [pad_x, pad_y, pad_w, pad_h];
            if style.has_transform() {
                ctx.fixed_cb = Some(ctx.containing_block);
            }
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

        // Flex container establishes an independent BFC: isolate floats.
        let saved_floats = std::mem::take(&mut ctx.active_floats);
        let hoist_here = std::mem::take(&mut ctx.hoist_enabled);
        let creates_sc = ctx.enter_stacking_scope(node, &style);
        let df_start = ctx.deferred_fixed_len();

        // Collect in-flow flex items and deferred out-of-flow positioned children.
        let is_row = container_flex.direction.is_row();
        let row_gap = container_flex
            .row_gap
            .resolve_or_zero(definite_content_h.unwrap_or(0.0))
            .max(0.0);
        let col_gap = container_flex.column_gap.resolve_or_zero(content_w).max(0.0);
        let (main_gap, cross_gap) = if is_row {
            (col_gap, row_gap)
        } else {
            (row_gap, col_gap)
        };

        let mut flat_items = Vec::new();
        collect_flattened_items(ctx, node, &mut flat_items, 0);
        let mut all_entries: Vec<FlattenedItem> = Vec::with_capacity(flat_items.len() + 2);
        if let Some(bp) = ctx.styles.before(node)
            && is_pseudo_rendered(bp)
        {
            all_entries.push(FlattenedItem::PseudoBefore(node));
        }
        all_entries.extend(flat_items);
        if let Some(ap) = ctx.styles.after(node)
            && is_pseudo_rendered(ap)
        {
            all_entries.push(FlattenedItem::PseudoAfter(node));
        }

        let mut items: Vec<FlexItem> = Vec::with_capacity(all_entries.len());
        let mut abs_entries: Vec<FlexAbsEntry> = Vec::new();
        let mut item_orders: Vec<usize> = Vec::with_capacity(all_entries.len());

        let mut text_run_open = false;
        for entry in all_entries {
            let order = ctx.alloc_stack_order();
            match entry {
                FlattenedItem::PseudoBefore(owner) | FlattenedItem::PseudoAfter(owner) => {
                    text_run_open = false;
                    let is_before = matches!(entry, FlattenedItem::PseudoBefore(_));
                    let pseudo_opt = if is_before {
                        ctx.styles.before(owner)
                    } else {
                        ctx.styles.after(owner)
                    };
                    let Some(pseudo) = pseudo_opt else {
                        continue;
                    };
                    if !is_pseudo_rendered(pseudo) {
                        continue;
                    }
                    let c_style = pseudo.box_style;
                    if c_style.is_out_of_flow_positioned() {
                        abs_entries.push(FlexAbsEntry::Pseudo {
                            owner,
                            is_before,
                            order,
                        });
                        continue;
                    }
                    let c_edges = BoxEdges::resolve(&c_style, content_w);
                    let c_flex = pseudo.flex.unwrap_or_default();
                    let c_align = pseudo
                        .box_alignment
                        .map(|ba| ba.align_self)
                        .unwrap_or_default();
                    let item = build_pseudo_flex_item(
                        ctx,
                        owner,
                        is_before,
                        pseudo,
                        c_style,
                        c_edges,
                        c_flex,
                        c_align,
                        is_row,
                        content_w,
                        definite_content_h,
                    );
                    items.push(item);
                    item_orders.push(order);
                }
                FlattenedItem::Node(child) => {
                    if ctx.is_not_rendered(child) {
                        continue;
                    }
                    match ctx.dom.kind(child) {
                        NodeKind::Text => {
                            let is_blank = ctx.dom.text(child).chars().all(|c| c.is_ascii_whitespace());
                            if text_run_open
                                && let Some(last) = items.last_mut()
                            {
                                // Contiguous text (including blank text inside a run) extends the
                                // current anonymous text item.
                                last.text_run.push(child);
                                let run = std::mem::take(&mut last.text_run);
                                let first = run[0];
                                *last = build_text_flex_item(ctx, first, run, is_row, content_w);
                                continue;
                            }
                            if is_blank {
                                continue;
                            }
                            items.push(build_text_flex_item(ctx, child, vec![child], is_row, content_w));
                            item_orders.push(order);
                            text_run_open = true;
                        }
                        NodeKind::Element => {
                            // Out-of-flow boxes split contiguous text runs; display:none and
                            // comments do not (CSS Flexbox §4).
                            text_run_open = false;
                            let c_style = *ctx.styles.box_style(child);
                            if c_style.is_out_of_flow_positioned() {
                                abs_entries.push(FlexAbsEntry::Node { node: child, order });
                                continue;
                            }
                            let c_edges = BoxEdges::resolve(&c_style, content_w);
                            let c_flex = ctx.styles.flex_style(child);
                            let c_align = ctx.styles.box_alignment(child).align_self;
                            let item = build_flex_item(
                                ctx,
                                child,
                                c_style,
                                c_edges,
                                c_flex,
                                c_align,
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
                container_align.align_content,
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

        let container_cb = if establishes_cb {
            [
                border_x + edges.border[BoxStyle::LEFT],
                border_y + edges.border[BoxStyle::TOP],
                (border_w - edges.border[BoxStyle::LEFT] - edges.border[BoxStyle::RIGHT]).max(0.0),
                (border_h - edges.border[BoxStyle::TOP] - edges.border[BoxStyle::BOTTOM]).max(0.0),
            ]
        } else {
            prev_cb
        };

        let mut contained_abs: Vec<FlexAbsEntry> = Vec::new();
        let mut escaping_abs: Vec<FlexAbsEntry> = Vec::new();
        let mut deferred_fixed_local: Vec<DeferredFixedEntry> = Vec::new();
        for entry in abs_entries {
            let is_fixed = match entry {
                FlexAbsEntry::Node { node: n, .. } => {
                    ctx.styles.box_style(n).position == Position::Fixed
                }
                FlexAbsEntry::Pseudo {
                    owner, is_before, ..
                } => {
                    let p = if is_before {
                        ctx.styles.before(owner)
                    } else {
                        ctx.styles.after(owner)
                    };
                    p.is_some_and(|ps| ps.box_style.position == Position::Fixed)
                }
            };
            if establishes_cb && (!is_fixed || style.has_transform()) {
                contained_abs.push(entry);
            } else if is_fixed && prev_fixed_cb.is_none() {
                match entry {
                    FlexAbsEntry::Node { node: n, order } => {
                        let (layer, z_index) = stacking_key(ctx, n, false);
                        deferred_fixed_local.push(DeferredFixedEntry {
                            target: DeferredFixedTarget::Node(n),
                            static_pos: (content_x, content_y),
                            layer,
                            z_index,
                            order,
                        });
                    }
                    FlexAbsEntry::Pseudo {
                        owner,
                        is_before,
                        order,
                    } => {
                        let p = if is_before {
                            ctx.styles.before(owner).cloned()
                        } else {
                            ctx.styles.after(owner).cloned()
                        };
                        if let Some(pseudo) = p {
                            let (layer, z_index) = pseudo_stacking_key(&pseudo, false);
                            deferred_fixed_local.push(DeferredFixedEntry {
                                target: DeferredFixedTarget::Pseudo(Box::new(pseudo)),
                                static_pos: (content_x, content_y),
                                layer,
                                z_index,
                                order,
                            });
                        }
                    }
                }
            } else {
                escaping_abs.push(entry);
            }
        }

        let lay_out_abs = |ctx: &mut LayoutContext<'_>,
                           entry: FlexAbsEntry,
                           container_cb: [f32; 4],
                           fixed_cb_override: Option<[f32; 4]>,
                           static_pos: (f32, f32),
                           slices: &mut Vec<(usize, usize, i8, i32, usize)>| {
            match entry {
                FlexAbsEntry::Node {
                    node: abs_child,
                    order,
                } => {
                    let c_pos = ctx.styles.box_style(abs_child).position;
                    let cb = if c_pos == Position::Fixed {
                        fixed_cb_override.unwrap_or([
                            0.0,
                            0.0,
                            ctx.arena.viewport_width,
                            ctx.arena.viewport_height,
                        ])
                    } else {
                        container_cb
                    };
                    let (layer, z) = stacking_key(ctx, abs_child, false);
                    let abs_cmd_start = ctx.arena.display_list.len();
                    layout_abspos_child(ctx, abs_child, cb, static_pos);
                    let abs_cmd_end = ctx.arena.display_list.len();
                    if abs_cmd_end > abs_cmd_start {
                        slices.push((abs_cmd_start, abs_cmd_end, layer, z, order));
                    }
                }
                FlexAbsEntry::Pseudo {
                    owner,
                    is_before,
                    order,
                } => {
                    let pseudo_opt = if is_before {
                        ctx.styles.before(owner).cloned()
                    } else {
                        ctx.styles.after(owner).cloned()
                    };
                    if let Some(pseudo) = pseudo_opt {
                        let cb = if pseudo.box_style.position == Position::Fixed {
                            fixed_cb_override.unwrap_or([
                                0.0,
                                0.0,
                                ctx.arena.viewport_width,
                                ctx.arena.viewport_height,
                            ])
                        } else {
                            container_cb
                        };
                        let (layer, z) = pseudo_stacking_key(&pseudo, false);
                        let abs_cmd_start = ctx.arena.display_list.len();
                        layout_pseudo_abspos(ctx, &pseudo, cb, static_pos);
                        let abs_cmd_end = ctx.arena.display_list.len();
                        if abs_cmd_end > abs_cmd_start {
                            slices.push((abs_cmd_start, abs_cmd_end, layer, z, order));
                        }
                    }
                }
            }
        };

        if !contained_abs.is_empty() {
            ctx.containing_block = container_cb;
            if style.has_transform() {
                ctx.fixed_cb = Some(container_cb);
            }
            let fixed_override = ctx.fixed_cb;
            for entry in contained_abs {
                lay_out_abs(
                    ctx,
                    entry,
                    container_cb,
                    fixed_override,
                    (content_x, content_y),
                    &mut paint_slices,
                );
            }
        }

        for df in deferred_fixed_local {
            ctx.push_deferred_fixed(df);
        }

        if !creates_sc {
            if hoist_here && clip_state.is_none() {
                for &sl in &paint_slices {
                    if (sl.2, sl.3) != (0, 0) && sl.1 > sl.0 {
                        ctx.hoisted.push(sl);
                    }
                }
            } else {
                sort_display_list_by_stacking(
                    &mut ctx.arena.display_list,
                    children_cmd_start,
                    &mut paint_slices,
                );
            }
        }

        // Patch reserved background/border/clip heights in-place and close clip BEFORE escaping abspos.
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
        let clip_info = clip_state.map(|state| end_container_clip(ctx, state, &edges, border_box));

        ctx.containing_block = prev_cb;
        ctx.scrollport = prev_scrollport;
        ctx.fixed_cb = prev_fixed_cb;
        ctx.active_floats = saved_floats;

        // Apply `position: relative` / `position: sticky` visual offset if non-zero.
        let mut final_border_box = border_box;
        let mut rel_dx = 0.0f32;
        let mut rel_dy = 0.0f32;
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
                    ctx.shift_deferred_fixed_static_pos(df_start, dx, dy);
                    final_border_box[0] += dx;
                    final_border_box[1] += dy;
                    rel_dx = dx;
                    rel_dy = dy;
                }
            }
        } else if style.position == Position::Sticky {
            let (dx, dy) = apply_sticky_offset(ctx, node, rect_start, cmd_start, &mut final_border_box);
            ctx.shift_deferred_fixed_static_pos(df_start, dx, dy);
            rel_dx = dx;
            rel_dy = dy;
        }

        let esc_static_pos = (content_x + rel_dx, content_y + rel_dy);
        if creates_sc {
            let sc_deferred = ctx.pop_stacking_scope();
            if let Some((clip_cmd_idx, clip_pop_idx)) = clip_info {
                let mut esc_slices = Vec::new();
                if !escaping_abs.is_empty() || !sc_deferred.is_empty() {
                    ctx.containing_block = container_cb;
                    ctx.fixed_cb = prev_fixed_cb;
                    for entry in escaping_abs {
                        lay_out_abs(
                            ctx,
                            entry,
                            container_cb,
                            prev_fixed_cb,
                            esc_static_pos,
                            &mut esc_slices,
                        );
                    }
                    for df in sc_deferred {
                        layout_deferred_fixed_entry(ctx, df, &mut esc_slices);
                    }
                    ctx.containing_block = prev_cb;
                    ctx.fixed_cb = prev_fixed_cb;
                }
                sort_clipped_stacking_context(
                    &mut ctx.arena.display_list,
                    clip_cmd_idx,
                    children_cmd_start,
                    clip_pop_idx,
                    &paint_slices,
                    &esc_slices,
                );
                if style.opacity > 0 && style.opacity < 255 {
                    apply_subtree_opacity(&mut ctx.arena.display_list[clip_cmd_idx..], style.opacity);
                }
            } else {
                if !escaping_abs.is_empty() || !sc_deferred.is_empty() {
                    ctx.containing_block = container_cb;
                    ctx.fixed_cb = prev_fixed_cb;
                    for entry in escaping_abs {
                        lay_out_abs(
                            ctx,
                            entry,
                            container_cb,
                            prev_fixed_cb,
                            esc_static_pos,
                            &mut paint_slices,
                        );
                    }
                    for df in sc_deferred {
                        layout_deferred_fixed_entry(ctx, df, &mut paint_slices);
                    }
                    ctx.containing_block = prev_cb;
                    ctx.fixed_cb = prev_fixed_cb;
                }
                sort_display_list_by_stacking(
                    &mut ctx.arena.display_list,
                    children_cmd_start,
                    &mut paint_slices,
                );
                if style.opacity > 0 && style.opacity < 255 {
                    apply_subtree_opacity(
                        &mut ctx.arena.display_list[children_cmd_start..],
                        style.opacity,
                    );
                }
            }
        } else if !escaping_abs.is_empty() {
            ctx.containing_block = container_cb;
            ctx.fixed_cb = prev_fixed_cb;
            let esc_cmd_start = ctx.arena.display_list.len();
            let mut esc_slices = Vec::new();
            for entry in escaping_abs {
                lay_out_abs(
                    ctx,
                    entry,
                    container_cb,
                    prev_fixed_cb,
                    esc_static_pos,
                    &mut esc_slices,
                );
            }
            sort_display_list_by_stacking(&mut ctx.arena.display_list, esc_cmd_start, &mut esc_slices);
            ctx.containing_block = prev_cb;
            ctx.fixed_cb = prev_fixed_cb;
        }

        // CSS Compositing: `opacity: 0` makes the entire element subtree invisible.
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
        let style = ctx.styles.box_style(node);
        let edges = BoxEdges::resolve(style, 0.0);
        if ctx.is_visually_hidden_sr_only(node) {
            return IntrinsicSizes::default();
        }
        if let Some(px_w) = style.width.to_px_raw() {
            let cw = match style.box_sizing {
                BoxSizing::ContentBox => px_w,
                BoxSizing::BorderBox => (px_w - edges.horizontal_pb()).max(0.0),
            };
            let clamped = clamp_intrinsic_sizes(cw, cw, style, &edges);
            let m = edges.horizontal_pb() + edges.margin_left + edges.margin_right;
            return IntrinsicSizes {
                min_content: (clamped.min_content + m).max(0.0),
                max_content: (clamped.max_content + m).max(0.0),
            };
        }

        let flex = ctx.styles.flex_style(node);
        let is_row = flex.direction.is_row();
        let col_gap = flex.column_gap.to_px_raw().unwrap_or(0.0).max(0.0);

        let mut flat_items = Vec::new();
        collect_flattened_items(ctx, node, &mut flat_items, 0);
        let mut all_entries = Vec::with_capacity(flat_items.len() + 2);
        if let Some(bp) = ctx.styles.before(node)
            && is_pseudo_rendered(bp)
        {
            all_entries.push(FlattenedItem::PseudoBefore(node));
        }
        all_entries.extend(flat_items);
        if let Some(ap) = ctx.styles.after(node)
            && is_pseudo_rendered(ap)
        {
            all_entries.push(FlattenedItem::PseudoAfter(node));
        }

        let mut min_w = 0.0f32;
        let mut max_w = 0.0f32;
        let mut count = 0usize;

        // One measured unit per flex item: contiguous text nodes share one anonymous item.
        let mut units: Vec<IntrinsicSizes> = Vec::with_capacity(all_entries.len());
        let mut pending_text: Vec<NodeId> = Vec::new();
        for entry in all_entries {
            if let FlattenedItem::Node(child) = entry
                && !ctx.is_not_rendered(child)
                && ctx.dom.kind(child) == NodeKind::Text
            {
                if !ctx.dom.text(child).chars().all(|c| c.is_ascii_whitespace()) {
                    pending_text.push(child);
                }
                continue;
            }
            if !pending_text.is_empty() {
                units.push(InlineFC::measure_run_intrinsic(ctx, &pending_text));
                pending_text.clear();
            }
            let intr = match entry {
                FlattenedItem::PseudoBefore(owner) => {
                    let Some(bp) = ctx.styles.before(owner) else {
                        continue;
                    };
                    if bp.box_style.is_out_of_flow_positioned() {
                        continue;
                    }
                    measure_pseudo_intrinsic(ctx, bp)
                }
                FlattenedItem::PseudoAfter(owner) => {
                    let Some(ap) = ctx.styles.after(owner) else {
                        continue;
                    };
                    if ap.box_style.is_out_of_flow_positioned() {
                        continue;
                    }
                    measure_pseudo_intrinsic(ctx, ap)
                }
                FlattenedItem::Node(child) => {
                    if ctx.is_not_rendered(child) {
                        continue;
                    }
                    match ctx.dom.kind(child) {
                        NodeKind::Element => {
                            if ctx.styles.box_style(child).is_out_of_flow_positioned() {
                                continue;
                            }
                            dispatch_measure_intrinsic(ctx, child)
                        }
                        _ => continue,
                    }
                }
            };
            units.push(intr);
        }
        if !pending_text.is_empty() {
            units.push(InlineFC::measure_run_intrinsic(ctx, &pending_text));
        }

        for intr in units {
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

        let clamped = clamp_intrinsic_sizes(min_w, max_w, style, &edges);
        let extra = edges.horizontal_pb() + edges.margin_left + edges.margin_right;
        IntrinsicSizes {
            min_content: (clamped.min_content + extra).max(0.0),
            max_content: (clamped.max_content + extra).max(0.0),
        }
    }
}

/// CSS Overflow §3: when either axis is not `visible`, the other `visible` axis computes to
/// `auto`. The automatic minimum size (CSS Flexbox §4.5) applies only when both are `visible`.
fn flex_item_overflow_is_visible(style: &BoxStyle) -> bool {
    style.overflow_x() == Overflow::Visible && style.overflow_y() == Overflow::Visible
}

fn replaced_intrinsic_ratio(ctx: &LayoutContext<'_>, node: NodeId) -> Option<f32> {
    if ctx.dom.kind(node) != NodeKind::Element {
        return None;
    }
    let tag = ctx.dom.tag(node);
    if tag == TagId::Img || tag == TagId::Object {
        let src = if tag == TagId::Object {
            ctx.dom.attr(node, "data").unwrap_or("")
        } else {
            ctx.images
                .selected_src(node)
                .or_else(|| ctx.dom.attr_src(node))
                .unwrap_or("")
        };
        let (iw, ih) = ctx.images.get(src)?;
        if iw > 0 && ih > 0 {
            return Some(iw as f32 / ih as f32);
        }
    }
    None
}

fn compute_flex_item_content_min_w(ctx: &LayoutContext<'_>, child: NodeId) -> f32 {
    if ctx.dom.kind(child) == NodeKind::Element
        && (matches!(
            ctx.dom.tag(child),
            TagId::Img | TagId::Svg | TagId::Input | TagId::Textarea | TagId::Select
        ) || crate::controls::is_renderable_image_object(ctx, child)
            || ctx.is_preformatted_block(child)
            || matches!(
                ctx.styles.box_style(child).display,
                Display::Table | Display::TableRow
            ))
    {
        return dispatch_measure_intrinsic(ctx, child).min_content;
    }
    let mut flat = Vec::new();
    collect_flattened_items(ctx, child, &mut flat, 0);
    let mut child_min_w = 0.0f32;
    let mut inline_buf: Vec<NodeId> = Vec::new();
    for item in flat {
        match item {
            FlattenedItem::PseudoBefore(owner) => {
                if let Some(bp) = ctx.styles.before(owner)
                    && is_pseudo_rendered(bp)
                    && !bp.box_style.is_out_of_flow_positioned()
                {
                    if !inline_buf.is_empty() {
                        child_min_w = child_min_w
                            .max(InlineFC::measure_run_intrinsic(ctx, &inline_buf).min_content);
                        inline_buf.clear();
                    }
                    child_min_w = child_min_w.max(measure_pseudo_intrinsic(ctx, bp).min_content);
                }
            }
            FlattenedItem::PseudoAfter(owner) => {
                if let Some(ap) = ctx.styles.after(owner)
                    && is_pseudo_rendered(ap)
                    && !ap.box_style.is_out_of_flow_positioned()
                {
                    if !inline_buf.is_empty() {
                        child_min_w = child_min_w
                            .max(InlineFC::measure_run_intrinsic(ctx, &inline_buf).min_content);
                        inline_buf.clear();
                    }
                    child_min_w = child_min_w.max(measure_pseudo_intrinsic(ctx, ap).min_content);
                }
            }
            FlattenedItem::Node(gc) => {
                if ctx.is_not_rendered(gc) {
                    continue;
                }
                if ctx.dom.kind(gc) == NodeKind::Element
                    && ctx.styles.box_style(gc).is_out_of_flow_positioned()
                {
                    continue;
                }
                if ctx.is_block_level(gc) || ctx.is_preformatted_block(gc) {
                    if !inline_buf.is_empty() {
                        child_min_w = child_min_w
                            .max(InlineFC::measure_run_intrinsic(ctx, &inline_buf).min_content);
                        inline_buf.clear();
                    }
                    child_min_w = child_min_w.max(dispatch_measure_intrinsic(ctx, gc).min_content);
                } else {
                    inline_buf.push(gc);
                }
            }
        }
    }
    if !inline_buf.is_empty() {
        child_min_w =
            child_min_w.max(InlineFC::measure_run_intrinsic(ctx, &inline_buf).min_content);
    }
    child_min_w
}

fn compute_flex_item_content_min_h(
    ctx: &LayoutContext<'_>,
    child: NodeId,
    style: &BoxStyle,
    edges: &BoxEdges,
    content_w: f32,
    definite_h: Option<f32>,
) -> f32 {
    if ctx.depth + 1 >= crate::fc::MAX_LAYOUT_DEPTH {
        return 0.0;
    }
    let cross_avail = (content_w - edges.margin_left - edges.margin_right).max(0.0);
    let item_w = resolve_content_width(style, edges, content_w)
        .map(|cw| cw + edges.horizontal_pb())
        .unwrap_or(cross_avail);
    let mut probe = ctx.new_scratch();
    probe.forced_border_width = Some(item_w);
    probe.measure_auto_height_node = Some(child);
    let out = dispatch_layout(
        &mut probe,
        child,
        LayoutConstraints {
            x: 0.0,
            y: 0.0,
            available_width: item_w + edges.margin_left + edges.margin_right,
            available_height: definite_h,
        },
    );
    out.border_box[3].max(0.0)
}

/// Builds an anonymous flex item for a contiguous text run (CSS Flexbox §4).
fn build_text_flex_item(
    ctx: &LayoutContext<'_>,
    first: NodeId,
    run: Vec<NodeId>,
    is_row: bool,
    content_w: f32,
) -> FlexItem {
    let intr = InlineFC::measure_run_intrinsic(ctx, &run);
    let base_main = if is_row {
        intr.max_content.min(content_w)
    } else {
        ctx.styles.inherited(first).line_height.max(16.0)
    };
    FlexItem {
        kind: FlexItemKind::Text(first),
        text_run: run,
        style: BoxStyle::default(),
        edges: BoxEdges::default(),
        flex: FlexStyle::default(),
        align_self: AlignSelf::Auto,
        raw_base_main: base_main,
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
        m_cross_start_auto: false,
        m_cross_end_auto: false,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_flex_item(
    ctx: &LayoutContext<'_>,
    child: NodeId,
    style: BoxStyle,
    edges: BoxEdges,
    flex: FlexStyle,
    align_self: AlignSelf,
    is_row: bool,
    content_w: f32,
    definite_h: Option<f32>,
) -> FlexItem {
    if is_row {
        let m_main_start = edges.margin_left;
        let m_main_end = edges.margin_right;
        let m_cross_start = edges.margin_top;
        let m_cross_end = edges.margin_bottom;
        let m_cross_start_auto = style.margin_top().is_auto();
        let m_cross_end_auto = style.margin_bottom().is_auto();

        let max_main_raw = style
            .max_width
            .resolve(content_w)
            .map(|v| match style.box_sizing {
                BoxSizing::ContentBox => v + edges.horizontal_pb(),
                BoxSizing::BorderBox => v,
            })
            .unwrap_or(f32::INFINITY)
            .max(0.0);

        let is_auto_min = style.min_width.is_auto();
        let min_main = if is_auto_min {
            if flex_item_overflow_is_visible(&style) {
                let child_min_w = compute_flex_item_content_min_w(ctx, child);
                let is_replaced = ctx.dom.kind(child) == NodeKind::Element
                    && (matches!(
                        ctx.dom.tag(child),
                        TagId::Img | TagId::Svg | TagId::Input | TagId::Textarea | TagId::Select
                    ) || crate::controls::is_renderable_image_object(ctx, child));
                // Content size suggestion (§4.5): min-content size; replaced elements keep the
                // content-box model used by `measure_image`.
                let mut content_size = if is_replaced {
                    child_min_w.max(0.0)
                } else {
                    (child_min_w + edges.horizontal_pb()).max(0.0)
                };
                if let Some(ratio) = replaced_intrinsic_ratio(ctx, child) {
                    let to_ch = |l: css::CompactLength| {
                        resolve_height_length(l, definite_h).map(|v| match style.box_sizing {
                            BoxSizing::ContentBox => v.max(0.0),
                            BoxSizing::BorderBox => (v - edges.vertical_pb()).max(0.0),
                        })
                    };
                    let cross_def = to_ch(style.height);
                    let cross_max = to_ch(style.max_height);
                    let cross_min = to_ch(style.min_height).unwrap_or(0.0);
                    // Content size suggestion is clamped by the min/max cross size via the ratio.
                    content_size = content_size.max(cross_min * ratio);
                    if let Some(cmax) = cross_max {
                        content_size = content_size.min(cmax * ratio);
                    }
                    // Transferred size suggestion from a definite cross size. Replaced content
                    // sizes are measured from the cross size, so the transferred size clamps them.
                    if let Some(cdef) = cross_def {
                        let h_bound = cdef
                            .min(cross_max.unwrap_or(f32::INFINITY))
                            .max(cross_min);
                        content_size = content_size.min((h_bound * ratio).max(0.0));
                    }
                }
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
            kind: FlexItemKind::Node(child),
            text_run: Vec::new(),
            style,
            edges,
            flex,
            align_self,
            raw_base_main: raw_base,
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
            m_cross_start_auto,
            m_cross_end_auto,
        }
    } else {
        let m_main_start = edges.margin_top;
        let m_main_end = edges.margin_bottom;
        let m_cross_start = edges.margin_left;
        let m_cross_end = edges.margin_right;
        let m_main_start_auto = style.margin_top().is_auto();
        let m_main_end_auto = style.margin_bottom().is_auto();

        let max_main_raw = resolve_height_length(style.max_height, definite_h)
            .map(|v| match style.box_sizing {
                BoxSizing::ContentBox => v + edges.vertical_pb(),
                BoxSizing::BorderBox => v,
            })
            .unwrap_or(f32::INFINITY)
            .max(0.0);

        let min_main = if style.min_height.is_auto() {
            if flex_item_overflow_is_visible(&style) {
                let mut content_size = compute_flex_item_content_min_h(
                    ctx,
                    child,
                    &style,
                    &edges,
                    content_w,
                    definite_h,
                );
                if let Some(ratio) = replaced_intrinsic_ratio(ctx, child) {
                    let to_cw = |v: f32| match style.box_sizing {
                        BoxSizing::ContentBox => v.max(0.0),
                        BoxSizing::BorderBox => (v - edges.horizontal_pb()).max(0.0),
                    };
                    let cross_def = resolve_content_width(&style, &edges, content_w);
                    let cross_max = style.max_width.resolve(content_w).map(to_cw);
                    let cross_min = style.min_width.resolve(content_w).map(to_cw).unwrap_or(0.0);
                    // Content size suggestion is clamped by the min/max cross size via the ratio.
                    content_size = content_size.max(cross_min / ratio);
                    if let Some(cmax) = cross_max {
                        content_size = content_size.min(cmax / ratio);
                    }
                    // Transferred size suggestion from a definite cross size (clamps the content size).
                    if let Some(cdef) = cross_def {
                        let w_bound = cdef
                            .min(cross_max.unwrap_or(f32::INFINITY))
                            .max(cross_min);
                        content_size = content_size.min((w_bound / ratio).max(0.0));
                    }
                }
                let specified_size = resolve_height_length(style.height, definite_h).map(|h| {
                    match style.box_sizing {
                        BoxSizing::ContentBox => h + edges.vertical_pb(),
                        BoxSizing::BorderBox => h,
                    }
                });
                let auto_min = match specified_size {
                    Some(s) => s.min(content_size),
                    None => content_size,
                };
                auto_min.min(max_main_raw).max(0.0)
            } else {
                0.0
            }
        } else if !style.min_height.is_zero() {
            resolve_height_length(style.min_height, definite_h)
                .map(|mh| match style.box_sizing {
                    BoxSizing::ContentBox => mh + edges.vertical_pb(),
                    BoxSizing::BorderBox => mh,
                })
                .unwrap_or(0.0)
                .max(0.0)
        } else {
            0.0
        };

        let max_main = max_main_raw.max(min_main);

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
            0.0
        };
        let base_main = raw_base.clamp(min_main, max_main);

        FlexItem {
            kind: FlexItemKind::Node(child),
            text_run: Vec::new(),
            style,
            edges,
            flex,
            align_self,
            raw_base_main: raw_base,
            base_main,
            final_main: base_main,
            min_main,
            max_main,
            m_main_start,
            m_main_end,
            m_cross_start,
            m_cross_end,
            m_main_start_auto,
            m_main_end_auto,
            m_cross_start_auto: edges.margin_left_auto,
            m_cross_end_auto: edges.margin_right_auto,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_pseudo_flex_item(
    ctx: &LayoutContext<'_>,
    owner: NodeId,
    is_before: bool,
    pseudo: &css::PseudoElementStyle,
    style: BoxStyle,
    edges: BoxEdges,
    flex: FlexStyle,
    align_self: AlignSelf,
    is_row: bool,
    content_w: f32,
    definite_h: Option<f32>,
) -> FlexItem {
    let intr = measure_pseudo_intrinsic(ctx, pseudo);
    if is_row {
        let m_main_start = edges.margin_left;
        let m_main_end = edges.margin_right;
        let max_main_raw = style
            .max_width
            .resolve(content_w)
            .map(|v| match style.box_sizing {
                BoxSizing::ContentBox => v + edges.horizontal_pb(),
                BoxSizing::BorderBox => v,
            })
            .unwrap_or(f32::INFINITY)
            .max(0.0);
        let min_main = if let Some(mw) = style.min_width.resolve(content_w) {
            if style.min_width.is_zero() {
                0.0
            } else {
                match style.box_sizing {
                    BoxSizing::ContentBox => mw + edges.horizontal_pb(),
                    BoxSizing::BorderBox => mw,
                }
                .max(0.0)
            }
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
            (intr.max_content - m_main_start - m_main_end).max(0.0)
        };
        let base_main = raw_base.clamp(min_main, max_main);
        FlexItem {
            kind: FlexItemKind::Pseudo { owner, is_before },
            text_run: Vec::new(),
            style,
            edges,
            flex,
            align_self,
            raw_base_main: raw_base,
            base_main,
            final_main: base_main,
            min_main,
            max_main,
            m_main_start,
            m_main_end,
            m_cross_start: edges.margin_top,
            m_cross_end: edges.margin_bottom,
            m_main_start_auto: edges.margin_left_auto,
            m_main_end_auto: edges.margin_right_auto,
            m_cross_start_auto: style.margin_top().is_auto(),
            m_cross_end_auto: style.margin_bottom().is_auto(),
        }
    } else {
        let min_main = resolve_height_length(style.min_height, definite_h)
            .map(|mh| match style.box_sizing {
                BoxSizing::ContentBox => mh + edges.vertical_pb(),
                BoxSizing::BorderBox => mh,
            })
            .unwrap_or(0.0)
            .max(0.0);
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
            0.0
        };
        let base_main = raw_base.clamp(min_main, max_main);
        FlexItem {
            kind: FlexItemKind::Pseudo { owner, is_before },
            text_run: Vec::new(),
            style,
            edges,
            flex,
            align_self,
            raw_base_main: raw_base,
            base_main,
            final_main: base_main,
            min_main,
            max_main,
            m_main_start: edges.margin_top,
            m_main_end: edges.margin_bottom,
            m_cross_start: edges.margin_left,
            m_cross_end: edges.margin_right,
            m_main_start_auto: style.margin_top().is_auto(),
            m_main_end_auto: style.margin_bottom().is_auto(),
            m_cross_start_auto: edges.margin_left_auto,
            m_cross_end_auto: edges.margin_right_auto,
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

/// Resolves `flex-grow` and `flex-shrink` for a single flex line using CSS Flexbox §9.7
/// iterative freeze-and-redistribute loop.
fn resolve_flexible_lengths(line: &mut [FlexItem], main_limit: f32, main_gap: f32) {
    if line.is_empty() || !main_limit.is_finite() {
        return;
    }
    let total_gaps = main_gap * line.len().saturating_sub(1) as f32;
    let used_hypo: f32 = line.iter().map(FlexItem::outer_base_main).sum::<f32>() + total_gaps;
    let hypo_free = main_limit - used_hypo;
    if hypo_free.abs() <= 0.01 {
        return;
    }
    let grow_mode = hypo_free > 0.0;

    let mut frozen = vec![false; line.len()];
    let mut initial_used = total_gaps;
    for (i, it) in line.iter_mut().enumerate() {
        let factor = if grow_mode {
            it.flex.flex_grow.max(0.0)
        } else {
            it.flex.flex_shrink.max(0.0)
        };
        if factor <= 0.0
            || (grow_mode && it.raw_base_main > it.base_main)
            || (!grow_mode && it.raw_base_main < it.base_main)
        {
            it.final_main = it.base_main.clamp(it.min_main, it.max_main);
            frozen[i] = true;
            initial_used += it.outer_final_main();
        } else {
            initial_used += it.outer_raw_base_main();
        }
    }
    let initial_free = main_limit - initial_used;

    let mut targets = vec![0.0f32; line.len()];
    for _ in 0..=line.len() {
        let mut unfrozen_count = 0usize;
        let mut used_space = total_gaps;
        let mut total_factor = 0.0f32;
        let mut sum_flex_factors = 0.0f32;
        for (i, it) in line.iter().enumerate() {
            if frozen[i] {
                used_space += it.outer_final_main();
            } else {
                unfrozen_count += 1;
                used_space += it.outer_raw_base_main();
                let raw_factor = if grow_mode {
                    it.flex.flex_grow.max(0.0)
                } else {
                    it.flex.flex_shrink.max(0.0)
                };
                sum_flex_factors += raw_factor;
                total_factor += if grow_mode {
                    raw_factor
                } else {
                    raw_factor * it.raw_base_main.max(1.0)
                };
            }
        }
        if unfrozen_count == 0 || total_factor <= 0.0 {
            break;
        }
        let mut remaining_free = main_limit - used_space;
        if sum_flex_factors < 1.0 {
            let capped = initial_free * sum_flex_factors;
            if capped.abs() < remaining_free.abs() {
                remaining_free = capped;
            }
        }
        if (grow_mode && remaining_free <= 0.01) || (!grow_mode && remaining_free >= -0.01) {
            for (i, it) in line.iter_mut().enumerate() {
                if !frozen[i] {
                    it.final_main = it.base_main.clamp(it.min_main, it.max_main);
                }
            }
            break;
        }

        let mut total_violation = 0.0f32;
        for (i, it) in line.iter().enumerate() {
            if frozen[i] {
                continue;
            }
            let factor = if grow_mode {
                it.flex.flex_grow.max(0.0)
            } else {
                it.flex.flex_shrink.max(0.0) * it.raw_base_main.max(1.0)
            };
            let delta = remaining_free * (factor / total_factor);
            let raw = it.raw_base_main + delta;
            let clamped = raw.clamp(it.min_main, it.max_main);
            targets[i] = clamped;
            total_violation += clamped - raw;
        }

        if total_violation.abs() <= 0.01 {
            for (i, it) in line.iter_mut().enumerate() {
                if !frozen[i] {
                    it.final_main = targets[i];
                }
            }
            break;
        }

        let mut froze_any = false;
        for (i, it) in line.iter_mut().enumerate() {
            if frozen[i] {
                continue;
            }
            let factor = if grow_mode {
                it.flex.flex_grow.max(0.0)
            } else {
                it.flex.flex_shrink.max(0.0) * it.raw_base_main.max(1.0)
            };
            let delta = remaining_free * (factor / total_factor);
            let raw = it.raw_base_main + delta;
            if (total_violation > 0.0 && raw < it.min_main)
                || (total_violation < 0.0 && raw > it.max_main)
            {
                it.final_main = targets[i];
                frozen[i] = true;
                froze_any = true;
            }
        }
        if !froze_any {
            for (i, it) in line.iter_mut().enumerate() {
                if !frozen[i] {
                    it.final_main = targets[i];
                }
            }
            break;
        }
    }
}

/// Computes `(initial_offset, extra_between_items)` for `justify-content` (CSS Flexbox §9.5).
///
/// `free` is the leftover main-axis space and may be negative when the items overflow the
/// line. `flex-end` and `center` keep the negative value (unsafe overflow toward the start
/// edge). `space-between`, `space-around` and `space-evenly` fall back to `flex-start` when
/// the free space is negative. A single item under `space-between` packs to `flex-start`.
#[inline]
fn justify_offsets(justify: JustifyContent, free: f32, count: usize) -> (f32, f32) {
    if count == 0 {
        return (0.0, 0.0);
    }
    match justify {
        JustifyContent::FlexStart => (0.0, 0.0),
        JustifyContent::FlexEnd => (free, 0.0),
        JustifyContent::Center => (free * 0.5, 0.0),
        JustifyContent::SpaceBetween => {
            if free <= 0.0 || count < 2 {
                (0.0, 0.0)
            } else {
                (0.0, free / (count - 1) as f32)
            }
        }
        JustifyContent::SpaceAround => {
            if free <= 0.0 {
                (0.0, 0.0)
            } else {
                let slot = free / count as f32;
                (slot * 0.5, slot)
            }
        }
        JustifyContent::SpaceEvenly => {
            if free <= 0.0 {
                (0.0, 0.0)
            } else {
                let slot = free / (count + 1) as f32;
                (slot, slot)
            }
        }
    }
}

#[inline]
fn align_content_offsets(align: AlignContent, remaining: f32, count: usize) -> (f32, f32) {
    if remaining <= 0.0 || count == 0 {
        return (0.0, 0.0);
    }
    match align {
        AlignContent::Normal | AlignContent::Stretch | AlignContent::FlexStart => (0.0, 0.0),
        AlignContent::FlexEnd => (remaining, 0.0),
        AlignContent::Center => (remaining * 0.5, 0.0),
        AlignContent::SpaceBetween => {
            if count > 1 {
                (0.0, remaining / (count - 1) as f32)
            } else {
                (0.0, 0.0)
            }
        }
        AlignContent::SpaceAround => {
            let slot = remaining / count as f32;
            (slot * 0.5, slot)
        }
        AlignContent::SpaceEvenly => {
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
    align_content: AlignContent,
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
    let cross_reversed = container_flex.wrap == FlexWrap::WrapReverse;
    let is_reverse = container_flex.direction == FlexDirection::RowReverse;
    let mut cur_y = content_y;
    let mut line_spans: Vec<(usize, usize, usize, usize)> = Vec::with_capacity(lines.len());

    for (line_idx, range) in lines.into_iter().enumerate() {
        if line_idx > 0 {
            cur_y += cross_gap;
        }
        let line_rect_start = ctx.arena.rects.len();
        let line_cmd_start = ctx.arena.display_list.len();
        let range_start = range.start;
        let line_slice = &mut items[range];
        resolve_flexible_lengths(line_slice, content_w, main_gap);

        let count = line_slice.len();
        let total_gaps = main_gap * count.saturating_sub(1) as f32;
        let total_items: f32 = line_slice.iter().map(FlexItem::outer_final_main).sum();
        // Leftover space may be negative (overflow); `justify_offsets` decides what that means.
        let remaining = content_w - total_items - total_gaps;

        // Positive free space goes to `margin: auto` on the main axis first; justify-content
        // does not apply in that case (CSS Flexbox §9.5 step 12).
        let auto_margins: usize = line_slice
            .iter()
            .map(|it| usize::from(it.m_main_start_auto) + usize::from(it.m_main_end_auto))
            .sum();
        let justify_free = if auto_margins > 0 && remaining > 0.0 {
            let per_auto = remaining / auto_margins as f32;
            for it in line_slice.iter_mut() {
                if it.m_main_start_auto {
                    it.m_main_start = per_auto;
                }
                if it.m_main_end_auto {
                    it.m_main_end = per_auto;
                }
            }
            0.0
        } else {
            remaining
        };

        let (initial_off, extra_between) = justify_offsets(
            container_flex.justify_content,
            justify_free,
            count,
        );

        let mut order: Vec<usize> = (0..count).collect();
        if is_reverse {
            order.reverse();
        }

        struct PlacedItem {
            rect_start: usize,
            rect_end: usize,
            cmd_start: usize,
            cmd_end: usize,
            box_slot: Option<usize>,
            border_box: [f32; 4],
            border_h: f32,
            v_border: f32,
            has_clip: bool,
            has_outline: bool,
            m_top: f32,
            m_bottom: f32,
            m_cross_start_auto: bool,
            m_cross_end_auto: bool,
            auto_height: bool,
            align_self: AlignSelf,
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

            match item.kind {
                FlexItemKind::Text(text_node) => {
                    let item_x = cur_x + item.m_main_start;
                    let h = InlineFC::layout_run(
                        ctx,
                        &item.text_run,
                        item_x,
                        item_y,
                        item.final_main.max(1.0),
                        ctx.styles.inherited(text_node).text_align,
                    );
                    let outer_h = item.m_cross_start + h + item.m_cross_end;
                    line_cross_h = line_cross_h.max(outer_h);
                    placed.push(PlacedItem {
                        rect_start,
                        rect_end: ctx.arena.rects.len(),
                        cmd_start,
                        cmd_end: ctx.arena.display_list.len(),
                        box_slot: None,
                        border_box: [item_x, item_y, item.final_main, h],
                        border_h: h,
                        v_border: 0.0,
                        has_clip: false,
                        has_outline: false,
                        m_top: item.m_cross_start,
                        m_bottom: item.m_cross_end,
                        m_cross_start_auto: false,
                        m_cross_end_auto: false,
                        auto_height: true,
                        align_self: item.align_self,
                    });
                    let cmd_end = ctx.arena.display_list.len();
                    if cmd_end > cmd_start {
                        paint_slices.push((cmd_start, cmd_end, 0, 0, item_orders[range_start + idx]));
                    }
                }
                FlexItemKind::Pseudo { owner, is_before } => {
                    let pseudo_opt = if is_before {
                        ctx.styles.before(owner).cloned()
                    } else {
                        ctx.styles.after(owner).cloned()
                    };
                    if let Some(pseudo) = pseudo_opt {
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
                        ctx.forced_border_width = Some(item.final_main);
                        let out = layout_pseudo_box(
                            ctx,
                            &pseudo,
                            LayoutConstraints {
                                x: item_x,
                                y: item_y,
                                available_width: item.final_main + non_auto_start + non_auto_end,
                                available_height: definite_h,
                            },
                        );
                        let outer_h = item.m_cross_start + out.border_box[3] + item.m_cross_end;
                        line_cross_h = line_cross_h.max(outer_h);
                        let p_has_clip = item.style.is_clipped_sr_only()
                            || matches!(
                                item.style.overflow,
                                Overflow::Hidden | Overflow::Scroll | Overflow::Auto
                            )
                            || matches!(
                                item.style.overflow_x(),
                                Overflow::Hidden | Overflow::Scroll | Overflow::Auto
                            )
                            || matches!(
                                item.style.overflow_y(),
                                Overflow::Hidden | Overflow::Scroll | Overflow::Auto
                            );
                        placed.push(PlacedItem {
                            rect_start,
                            rect_end: ctx.arena.rects.len(),
                            cmd_start,
                            cmd_end: ctx.arena.display_list.len(),
                            box_slot: None,
                            border_box: out.border_box,
                            border_h: out.border_box[3],
                            v_border: item.edges.border[BoxStyle::TOP]
                                + item.edges.border[BoxStyle::BOTTOM],
                            has_clip: p_has_clip,
                            has_outline: false,
                            m_top: item.m_cross_start,
                            m_bottom: item.m_cross_end,
                            m_cross_start_auto: item.m_cross_start_auto,
                            m_cross_end_auto: item.m_cross_end_auto,
                            auto_height: item.style.height.is_auto(),
                            align_self: item.align_self,
                        });
                        let cmd_end = ctx.arena.display_list.len();
                        if cmd_end > cmd_start {
                            let (layer, z) = pseudo_stacking_key(&pseudo, true);
                            paint_slices.push((
                                cmd_start,
                                cmd_end,
                                layer,
                                z,
                                item_orders[range_start + idx],
                            ));
                        }
                    }
                }
                FlexItemKind::Node(child_node) => {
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
                    ctx.arena.node_ids.push(child_node);

                    ctx.forced_border_width = Some(item.final_main);
                    ctx.force_stacking_context = ctx.styles.z_index(child_node).is_some();
                    let out = dispatch_layout(
                        ctx,
                        child_node,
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
                        border_box: out.border_box,
                        border_h: out.border_box[3],
                        v_border: item.edges.border[BoxStyle::TOP]
                            + item.edges.border[BoxStyle::BOTTOM],
                        has_clip: ctx.should_clip(child_node),
                        has_outline: ctx.styles.outline(child_node).is_visible(),
                        m_top: item.m_cross_start,
                        m_bottom: item.m_cross_end,
                        m_cross_start_auto: item.m_cross_start_auto,
                        m_cross_end_auto: item.m_cross_end_auto,
                        auto_height: item.style.height.is_auto(),
                        align_self: item.align_self,
                    });
                    let cmd_end = ctx.arena.display_list.len();
                    if cmd_end > cmd_start {
                        let (layer, z) = stacking_key(ctx, child_node, true);
                        paint_slices.push((
                            cmd_start,
                            cmd_end,
                            layer,
                            z,
                            item_orders[range_start + idx],
                        ));
                    }
                }
            }

            cur_x += item.outer_final_main();
        }

        // Compute baseline offsets for `align-items: baseline` / `align-self: baseline` items.
        let mut baseline_offsets: Vec<Option<f32>> = vec![None; placed.len()];
        let mut max_baseline = 0.0f32;
        let mut has_baseline = false;
        for (pi, p) in placed.iter().enumerate() {
            if p.m_cross_start_auto || p.m_cross_end_auto {
                continue;
            }
            if p.align_self.resolve(container_flex.align_items) == AlignItems::Baseline {
                let margin_top_y = p.border_box[1] - p.m_top;
                let base_y = ctx.arena.display_list[p.cmd_start..p.cmd_end]
                    .iter()
                    .find_map(|cmd| match cmd {
                        DrawCmd::DrawText { baseline, .. } => Some(*baseline),
                        _ => None,
                    });
                let b = match base_y {
                    Some(by) => (by - margin_top_y).max(0.0),
                    None => p.m_top + p.border_h + p.m_bottom,
                };
                baseline_offsets[pi] = Some(b);
                max_baseline = max_baseline.max(b);
                has_baseline = true;
            }
        }
        if has_baseline {
            for (pi, p) in placed.iter().enumerate() {
                if let Some(b) = baseline_offsets[pi] {
                    let shift = (max_baseline - b).max(0.0);
                    let outer_h = p.m_top + p.border_h + p.m_bottom;
                    line_cross_h = line_cross_h.max(shift + outer_h);
                }
            }
        }

        // Height of the line's contents before a definite single-line height is applied.
        let group_h = line_cross_h;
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

        // Second pass on this line: apply cross-axis auto margins and `align-self` / `align-items`.
        // Under `wrap-reverse` the cross-start edge is the line's bottom (§5.1), so `flex-start`
        // and `flex-end` swap sides, the cross-start auto margin moves to the bottom, and a
        // baseline group sits flush with the bottom of the line.
        let group_offset = if cross_reversed {
            (align_cross_h - group_h).max(0.0)
        } else {
            0.0
        };
        for (pi, p) in placed.iter().enumerate() {
            let outer_h = p.m_top + p.border_h + p.m_bottom;
            let extra = align_cross_h - outer_h;
            if p.m_cross_start_auto && p.m_cross_end_auto {
                if extra.abs() > 0.01 {
                    crate::fc::translate_subrange(
                        &mut ctx.arena,
                        p.rect_start..p.rect_end,
                        p.cmd_start..p.cmd_end,
                        0.0,
                        extra * 0.5,
                    );
                }
                continue;
            } else if p.m_cross_start_auto || p.m_cross_end_auto {
                // The auto margin on the cross-start side absorbs the free space.
                let auto_on_cross_start_side = p.m_cross_start_auto != cross_reversed;
                let dy = if auto_on_cross_start_side { extra } else { 0.0 };
                if dy.abs() > 0.01 {
                    crate::fc::translate_subrange(
                        &mut ctx.arena,
                        p.rect_start..p.rect_end,
                        p.cmd_start..p.cmd_end,
                        0.0,
                        dy,
                    );
                }
                continue;
            }

            let eff_align = p.align_self.resolve(container_flex.align_items);
            let dy = match eff_align {
                AlignItems::FlexStart => {
                    if cross_reversed {
                        extra
                    } else {
                        0.0
                    }
                }
                AlignItems::Baseline => match baseline_offsets[pi] {
                    Some(b) => max_baseline - b + group_offset,
                    None => 0.0,
                },
                AlignItems::Center => extra * 0.5,
                AlignItems::FlexEnd => {
                    if cross_reversed {
                        0.0
                    } else {
                        extra
                    }
                }
                AlignItems::Stretch => {
                    if extra > 0.01 && p.auto_height {
                        let stretched_h = (line_cross_h - p.m_top - p.m_bottom).max(p.border_h);
                        let orig_pad_h = (p.border_h - p.v_border).max(0.0);
                        let stretched_pad_h = (stretched_h - p.v_border).max(0.0);
                        if let Some(slot) = p.box_slot {
                            ctx.arena.rects[slot][3] = stretched_h;
                            let nid = ctx.arena.node_ids[slot];
                            if nid.index() < ctx.arena.node_rects.len() {
                                ctx.arena.node_rects[nid.index()][3] = stretched_h;
                            }
                        }
                        let mut in_outer_header = true;
                        for cmd in &mut ctx.arena.display_list[p.cmd_start..p.cmd_end] {
                            match cmd {
                                DrawCmd::FillRect { rect, .. }
                                | DrawCmd::BackgroundImage { rect, .. }
                                | DrawCmd::BorderRect { rect, .. }
                                    if in_outer_header && (rect[3] - p.border_h).abs() < 0.5 =>
                                {
                                    rect[3] = stretched_h;
                                }
                                DrawCmd::PushClip { rect }
                                | DrawCmd::PushRoundedClip { rect, .. }
                                    if in_outer_header
                                        && p.has_clip
                                        && (rect[3] - orig_pad_h).abs() < 0.5 =>
                                {
                                    rect[3] = stretched_pad_h;
                                    in_outer_header = false;
                                }
                                _ => {
                                    in_outer_header = false;
                                }
                            }
                        }
                        if p.has_outline {
                            for cmd in ctx.arena.display_list[p.cmd_start..p.cmd_end]
                                .iter_mut()
                                .rev()
                            {
                                if let DrawCmd::OutlineRect { rect, .. } = cmd
                                    && (rect[0] - p.border_box[0]).abs() < 0.5
                                    && (rect[1] - p.border_box[1]).abs() < 0.5
                                    && (rect[2] - p.border_box[2]).abs() < 0.5
                                    && (rect[3] - p.border_h).abs() < 0.5
                                {
                                    rect[3] = stretched_h;
                                    break;
                                }
                            }
                        }
                    }
                    0.0
                }
            };
            if dy.abs() > 0.01 {
                crate::fc::translate_subrange(
                    &mut ctx.arena,
                    p.rect_start..p.rect_end,
                    p.cmd_start..p.cmd_end,
                    0.0,
                    dy,
                );
            }
        }

        cur_y += line_cross_h;
        line_spans.push((
            line_rect_start,
            ctx.arena.rects.len(),
            line_cmd_start,
            ctx.arena.display_list.len(),
        ));
    }

    let total_used = (cur_y - content_y).max(0.0);
    if !single_line
        && let Some(dh) = definite_h
    {
        let remaining_cross = (dh - total_used).max(0.0);
        if remaining_cross > 0.01 {
            // Under `wrap-reverse` the lines stack from the bottom, so an explicit start / end
            // packing flips. `normal` / `stretch` keep the first line at the top (no shift).
            let align_content = if cross_reversed {
                match align_content {
                    AlignContent::FlexStart => AlignContent::FlexEnd,
                    AlignContent::FlexEnd => AlignContent::FlexStart,
                    other => other,
                }
            } else {
                align_content
            };
            let (init_y, between_y) =
                align_content_offsets(align_content, remaining_cross, line_spans.len());
            for (li, &(rs, re, cs, ce)) in line_spans.iter().enumerate() {
                let dy = init_y + between_y * li as f32;
                if dy.abs() > 0.01 {
                    crate::fc::translate_subrange(&mut ctx.arena, rs..re, cs..ce, 0.0, dy);
                }
            }
        }
    }

    total_used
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

    let has_flex_sizing = definite_h.is_some()
        && items.iter().any(|it| {
            it.flex.flex_grow > 0.0 || it.flex.flex_shrink > 0.0 || !it.flex.flex_basis.is_auto()
        });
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
        let has_cross_auto = item.m_cross_start_auto || item.m_cross_end_auto;
        let eff_align = item.align_self.resolve(container_flex.align_items);
        let min_w = item
            .style
            .min_width
            .resolve(content_w)
            .map(|w| match item.style.box_sizing {
                BoxSizing::ContentBox => w + item.edges.horizontal_pb(),
                BoxSizing::BorderBox => w,
            })
            .unwrap_or(0.0);
        let item_border_w = if let Some(cw) = resolve_content_width(&item.style, &item.edges, content_w)
        {
            (cw + item.edges.horizontal_pb()).max(min_w)
        } else if eff_align == AlignItems::Stretch && !has_cross_auto {
            cross_avail.max(min_w)
        } else {
            match item.kind {
                FlexItemKind::Text(_) => InlineFC::measure_run_intrinsic(ctx, &item.text_run)
                    .max_content
                    .clamp(min_w, cross_avail.max(min_w)),
                FlexItemKind::Pseudo { owner, is_before } => {
                    let p = if is_before {
                        ctx.styles.before(owner)
                    } else {
                        ctx.styles.after(owner)
                    };
                    p.map(|ps| {
                        (measure_pseudo_intrinsic(ctx, ps).max_content
                            - item.m_cross_start
                            - item.m_cross_end)
                            .clamp(min_w, cross_avail.max(min_w))
                    })
                    .unwrap_or(min_w)
                }
                FlexItemKind::Node(child_node) => {
                    let intr = dispatch_measure_intrinsic(ctx, child_node);
                    (intr.max_content - item.m_cross_start - item.m_cross_end)
                        .clamp(min_w, cross_avail.max(min_w))
                }
            }
        };

        let cross_extra = (cross_avail - item_border_w).max(0.0);
        let cross_offset = if item.m_cross_start_auto && item.m_cross_end_auto {
            cross_extra * 0.5
        } else if item.m_cross_start_auto {
            cross_extra
        } else if item.m_cross_end_auto {
            0.0
        } else {
            match eff_align {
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

        let used_h = match item.kind {
            FlexItemKind::Text(text_node) => InlineFC::layout_run(
                ctx,
                &item.text_run,
                item_x + item.m_cross_start,
                item_y,
                item_border_w.max(1.0),
                ctx.styles.inherited(text_node).text_align,
            ),
            FlexItemKind::Pseudo { owner, is_before } => {
                let pseudo_opt = if is_before {
                    ctx.styles.before(owner).cloned()
                } else {
                    ctx.styles.after(owner).cloned()
                };
                if let Some(pseudo) = pseudo_opt {
                    ctx.forced_border_width = Some(item_border_w);
                    ctx.forced_border_height = forced_item_h;
                    let out = layout_pseudo_box(
                        ctx,
                        &pseudo,
                        LayoutConstraints {
                            x: item_x,
                            y: item_y,
                            available_width: item_border_w + item.m_cross_start + item.m_cross_end,
                            available_height: definite_h,
                        },
                    );
                    out.border_box[3]
                } else {
                    0.0
                }
            }
            FlexItemKind::Node(child_node) => {
                let box_slot = ctx.arena.rects.len();
                ctx.arena.rects.push([0.0; 4]);
                ctx.arena.node_ids.push(child_node);

                ctx.forced_border_width = Some(item_border_w);
                ctx.forced_border_height = forced_item_h;
                ctx.force_stacking_context = ctx.styles.z_index(child_node).is_some();
                let out = dispatch_layout(
                    ctx,
                    child_node,
                    LayoutConstraints {
                        x: item_x,
                        y: item_y,
                        available_width: item_border_w + item.m_cross_start + item.m_cross_end,
                        available_height: definite_h,
                    },
                );
                ctx.arena.rects[box_slot] = out.border_box;
                out.border_box[3]
            }
        };

        let item_cmd_end = ctx.arena.display_list.len();
        if item_cmd_end > item_cmd_start {
            let (layer, z) = match item.kind {
                FlexItemKind::Text(_) => (0, 0),
                FlexItemKind::Pseudo { owner, is_before } => {
                    let p = if is_before {
                        ctx.styles.before(owner)
                    } else {
                        ctx.styles.after(owner)
                    };
                    p.map(|ps| pseudo_stacking_key(ps, true)).unwrap_or((0, 0))
                }
                FlexItemKind::Node(child_node) => stacking_key(ctx, child_node, true),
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
        let free = dh - total_used;
        if free.abs() > 0.01 {
            let (initial_off, extra_between) = justify_offsets(
                container_flex.justify_content,
                free,
                count,
            );
            if extra_between.abs() <= 0.01 {
                if initial_off.abs() > 0.01 {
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
                    if dy.abs() > 0.01 {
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
