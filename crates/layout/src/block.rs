//! Block Formatting Context (`BlockFC`): vertical block stacking, `margin: 0 auto`
//! centering, vertical margin collapsing, `box-sizing`, `<hr>`, list markers (`<ul>`/`<ol>`/`<li>`),
//! basic left/right float placement, and anonymous inline run grouping.

use core_arena::{NodeId, NodeKind, TagId};
use css::{BoxStyle, Color, Display, Float, ListStyleType, Position, Visibility};

use crate::display_list::DrawCmd;
use crate::fc::{
    ActiveFloat, BoxEdges, DeferredFixedEntry, DeferredFixedTarget, FlattenedItem,
    FormattingContext, IntrinsicSizes, LayoutConstraints, LayoutContext, LayoutOutput,
    MAX_LAYOUT_DEPTH, apply_opacity, apply_sticky_offset, apply_subtree_opacity,
    begin_container_clip, clamp_intrinsic_sizes, clamp_width,
    collect_flattened_items, dispatch_layout,
    dispatch_measure_intrinsic, end_container_clip, layout_abspos_child,
    layout_deferred_fixed_entry, resolve_block_horizontal, resolve_content_width,
    resolve_definite_content_height, resolve_final_content_height, sort_clipped_stacking_context,
    push_child_paint_slices, sort_display_list_by_stacking, stacking_key, translate_layout_range,
};
use crate::fonts::FontId;
use crate::inline::InlineFC;
use crate::pseudo::{
    is_pseudo_block_level, is_pseudo_rendered, layout_pseudo_abspos, layout_pseudo_box,
    measure_pseudo_intrinsic, pseudo_stacking_key,
};

#[derive(Copy, Clone, Debug)]
enum AbsChildEntry {
    Node {
        node: NodeId,
        sx: f32,
        sy: f32,
        order: usize,
    },
    Pseudo {
        owner: NodeId,
        is_before: bool,
        sx: f32,
        sy: f32,
        order: usize,
    },
}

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
        let style = ctx.effective_box_style(node);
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

        let definite_content_h = if let Some(fh) = forced_h {
            Some((fh - edges.vertical_pb()).max(0.0))
        } else {
            resolve_definite_content_height(&style, &edges, constraints.available_height)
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

        // Emit list marker for `display: list-item` (`<li>`).
        if style.display == Display::ListItem && inh.visibility == Visibility::Visible {
            emit_list_marker(ctx, node, content_x, content_y);
        }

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

        // Establish an independent float scope if this box is a BFC root (CSS 2.1 §9.4.1).
        let is_bfc = ctx.establishes_bfc(node);
        let floats_before = ctx.active_floats.len();
        let saved_floats = if is_bfc {
            Some(std::mem::take(&mut ctx.active_floats))
        } else {
            None
        };

        let hoist_here = std::mem::take(&mut ctx.hoist_enabled);
        let creates_sc = ctx.enter_stacking_scope(node, &style);
        let df_start = ctx.deferred_fixed_len();

        // Flatten `display: contents` children and classify `::before` / `::after` pseudos.
        let child_avail_h = definite_content_h.or_else(|| style.height.to_px_raw());
        let mut flat_items = Vec::new();
        collect_flattened_items(ctx, node, &mut flat_items, 0);

        let before_pseudo = ctx.styles.before(node).filter(|p| is_pseudo_rendered(p));
        let after_pseudo = ctx.styles.after(node).filter(|p| is_pseudo_rendered(p));

        let mut abs_entries: Vec<AbsChildEntry> = Vec::new();
        let mut inline_before_owner: Option<NodeId> = None;
        let mut inline_after_owner: Option<NodeId> = None;
        let mut stacked_items: Vec<FlattenedItem> = Vec::with_capacity(flat_items.len() + 2);

        if let Some(bp) = before_pseudo {
            if bp.box_style.is_out_of_flow_positioned() {
                abs_entries.push(AbsChildEntry::Pseudo {
                    owner: node,
                    is_before: true,
                    sx: content_x,
                    sy: content_y,
                    order: ctx.alloc_stack_order(),
                });
            } else if bp.box_style.float != Float::None
                || is_pseudo_block_level(bp)
                || bp.box_style.clear() != css::Clear::None
            {
                stacked_items.push(FlattenedItem::PseudoBefore(node));
            } else {
                inline_before_owner = Some(node);
            }
        }
        stacked_items.extend(flat_items);
        if let Some(ap) = after_pseudo {
            if ap.box_style.is_out_of_flow_positioned() {
                // Static Y resolved after normal-flow children; placeholder pushed later.
            } else if ap.box_style.float != Float::None
                || is_pseudo_block_level(ap)
                || ap.box_style.clear() != css::Clear::None
            {
                stacked_items.push(FlattenedItem::PseudoAfter(node));
            } else {
                inline_after_owner = Some(node);
            }
        }

        let children_cmd_start = ctx.arena.display_list.len();
        let mut paint_slices: Vec<(usize, usize, i8, i32, usize)> = Vec::new();
        let has_only_simple_inline = (inline_before_owner.is_some() || inline_after_owner.is_some())
            && stacked_items.iter().all(|it| match *it {
                FlattenedItem::Node(c) => {
                    !ctx.is_block_level(c)
                        && !(ctx.dom.kind(c) == NodeKind::Element
                            && (ctx.styles.box_style(c).is_out_of_flow_positioned()
                                || ctx.styles.box_style(c).float != Float::None))
                }
                FlattenedItem::PseudoBefore(_) | FlattenedItem::PseudoAfter(_) => false,
            });
        let mut auto_content_h = if has_only_simple_inline {
            let inline_nodes: Vec<NodeId> = stacked_items
                .iter()
                .filter_map(|it| match *it {
                    FlattenedItem::Node(id) => Some(id),
                    _ => None,
                })
                .collect();
            let inline_order = ctx.alloc_stack_order();
            let inline_cmd_start = ctx.arena.display_list.len();
            let mut abs_anchors = Vec::new();
            ctx.first_line_indent = inh.text_indent.resolve_or_zero(content_w);
            let h = InlineFC::layout_run_with_pseudo_owners(
                ctx,
                inline_before_owner,
                inline_after_owner,
                &inline_nodes,
                content_x,
                content_y,
                content_w,
                inh.text_align,
                &mut abs_anchors,
            );
            let inline_cmd_end = ctx.arena.display_list.len();
            if inline_cmd_end > inline_cmd_start {
                let max_sk = inline_run_max_stacking_key(
                    ctx,
                    inline_before_owner,
                    inline_after_owner,
                    &stacked_items,
                );
                paint_slices.push((
                    inline_cmd_start,
                    inline_cmd_end,
                    max_sk.0,
                    max_sk.1,
                    inline_order,
                ));
            }
            for (abs_node, sx, sy) in abs_anchors {
                abs_entries.push(AbsChildEntry::Node {
                    node: abs_node,
                    sx,
                    sy,
                    order: ctx.alloc_stack_order(),
                });
            }
            h
        } else {
            let top = top_walk(ctx, node, constraints.available_width);
            ctx.collapsed_top_child = top.absorbed;
            let (raw_h, trailing) = layout_block_items_stacked_raw(
                ctx,
                &stacked_items,
                inline_before_owner,
                inline_after_owner,
                content_x,
                content_y,
                content_w,
                child_avail_h,
                inh.text_align,
                inh.text_indent.resolve_or_zero(content_w),
                &top.empties,
                &mut abs_entries,
                &mut paint_slices,
            );
            // CSS 2.1 §8.3.1: the trailing margins collapse through the bottom edge (and so stay
            // out of the height) only when this box's bottom margin may collapse with its content.
            if bottom_collapse_allowed(ctx, node, constraints.available_width) {
                raw_h
            } else {
                raw_h + trailing.value()
            }
        };

        if let Some(ap) = after_pseudo
            && ap.box_style.is_out_of_flow_positioned()
        {
            abs_entries.push(AbsChildEntry::Pseudo {
                owner: node,
                is_before: false,
                sx: content_x,
                sy: content_y + auto_content_h,
                order: ctx.alloc_stack_order(),
            });
        }

        // CSS 2.1 §9.5.2 / clearfix: block-level `::after` pseudo-element with `clear: left | right | both`
        // (e.g. `.clearfix::after { content: ""; display: block; clear: both }`) clears active floats
        // and expands the container's auto height to enclose them.
        if let Some(after) = ctx.styles.after(node)
            && after.box_style.clear() != css::Clear::None
            && !matches!(
                after.box_style.display,
                Display::None
                    | Display::Inline
                    | Display::InlineBlock
                    | Display::InlineFlex
                    | Display::InlineGrid
            )
        {
            let cur_y = content_y + auto_content_h;
            let cleared_y =
                compute_clearance_y(&ctx.active_floats, after.box_style.clear(), cur_y, cur_y, false);
            if cleared_y > cur_y {
                auto_content_h = (cleared_y - content_y).max(0.0);
            }
        }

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

        // Partition out-of-flow children into contained (clipped by this container) vs escaping.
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
        let mut contained_abs: Vec<AbsChildEntry> = Vec::new();
        let mut escaping_abs: Vec<AbsChildEntry> = Vec::new();
        let mut deferred_fixed_local: Vec<DeferredFixedEntry> = Vec::new();
        for entry in abs_entries {
            let is_fixed = match entry {
                AbsChildEntry::Node { node: n, .. } => {
                    ctx.styles.box_style(n).position == Position::Fixed
                }
                AbsChildEntry::Pseudo {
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
                    AbsChildEntry::Node {
                        node: n,
                        sx,
                        sy,
                        order,
                    } => {
                        let (layer, z_index) = stacking_key(ctx, n, false);
                        deferred_fixed_local.push(DeferredFixedEntry {
                            target: DeferredFixedTarget::Node(n),
                            static_pos: (sx, sy),
                            layer,
                            z_index,
                            order,
                        });
                    }
                    AbsChildEntry::Pseudo {
                        owner,
                        is_before,
                        sx,
                        sy,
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
                                static_pos: (sx, sy),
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

        let lay_out_abs_entry = |ctx: &mut LayoutContext<'_>,
                                 entry: AbsChildEntry,
                                 container_cb: [f32; 4],
                                 fixed_cb_override: Option<[f32; 4]>,
                                 slices: &mut Vec<(usize, usize, i8, i32, usize)>| {
            match entry {
                AbsChildEntry::Node {
                    node: abs_child,
                    sx,
                    sy,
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
                    layout_abspos_child(ctx, abs_child, cb, (sx, sy));
                    let abs_cmd_end = ctx.arena.display_list.len();
                    if abs_cmd_end > abs_cmd_start {
                        slices.push((abs_cmd_start, abs_cmd_end, layer, z, order));
                    }
                }
                AbsChildEntry::Pseudo {
                    owner,
                    is_before,
                    sx,
                    sy,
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
                        layout_pseudo_abspos(ctx, &pseudo, cb, (sx, sy));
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
                lay_out_abs_entry(ctx, entry, container_cb, fixed_override, &mut paint_slices);
            }
        }

        for df in deferred_fixed_local {
            ctx.push_deferred_fixed(df);
        }

        if !creates_sc {
            if hoist_here && clip_state.is_none() {
                // CSS 2.1 Appendix E: positioned / z-indexed descendants belong to the nearest
                // enclosing stacking context, not to this non-stacking-context block.
                // A positioned `z-index: auto` block paints as a pseudo stacking context
                // (step 8): its floats and inline content stay above its own background but
                // below its positioned descendants. Lift them to the block's layer at the
                // lowest order among its slices, queued ahead of the rest so ties keep that order.
                let is_inflow_key = |sl: &(usize, usize, i8, i32, usize)| sl.2 == 0 && matches!(sl.3, 1 | 2);
                let lift = style.position != Position::Static;
                let min_order = paint_slices.iter().map(|sl| sl.4).min().unwrap_or(0);
                if lift {
                    for &sl in paint_slices.iter().filter(|sl| is_inflow_key(sl) && sl.1 > sl.0) {
                        ctx.hoisted.push((sl.0, sl.1, 1, 0, min_order));
                    }
                }
                for &sl in &paint_slices {
                    let lifted = lift && is_inflow_key(&sl);
                    if (sl.2, sl.3) != (0, 0) && sl.1 > sl.0 && !lifted {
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
        let clip_state_was_none = clip_state.is_none();
        let clip_info = clip_state.map(|state| end_container_clip(ctx, state, &edges, border_box));

        ctx.containing_block = prev_cb;
        ctx.scrollport = prev_scrollport;
        ctx.fixed_cb = prev_fixed_cb;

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
        if rel_dx != 0.0 || rel_dy != 0.0 {
            for entry in &mut escaping_abs {
                match entry {
                    AbsChildEntry::Node { sx, sy, .. } | AbsChildEntry::Pseudo { sx, sy, .. } => {
                        *sx += rel_dx;
                        *sy += rel_dy;
                    }
                }
            }
        }

        if creates_sc {
            let sc_deferred = ctx.pop_stacking_scope();
            if let Some((clip_cmd_idx, clip_pop_idx)) = clip_info {
                let mut esc_slices = Vec::new();
                if !escaping_abs.is_empty() || !sc_deferred.is_empty() {
                    ctx.containing_block = container_cb;
                    ctx.fixed_cb = prev_fixed_cb;
                    for entry in escaping_abs {
                        lay_out_abs_entry(ctx, entry, container_cb, prev_fixed_cb, &mut esc_slices);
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
                        lay_out_abs_entry(ctx, entry, container_cb, prev_fixed_cb, &mut paint_slices);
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
                lay_out_abs_entry(ctx, entry, container_cb, prev_fixed_cb, &mut esc_slices);
            }
            if hoist_here && clip_state_was_none {
                for &sl in &esc_slices {
                    if sl.1 > sl.0 {
                        ctx.hoisted.push(sl);
                    }
                }
            } else {
                sort_display_list_by_stacking(
                    &mut ctx.arena.display_list,
                    esc_cmd_start,
                    &mut esc_slices,
                );
            }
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

        // CSS 2.1 §8.3.1: a self-collapsing box passes on all of its margins as one adjoining set.
        let (out_mt, out_mb) = if is_self_collapsing(ctx, node, constraints.available_width) {
            (
                0.0,
                self_collapse_set(ctx, node, constraints.available_width).value(),
            )
        } else {
            (
                edges.margin_top,
                bottom_margin_set(ctx, node, constraints.available_width).value(),
            )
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

        let mut flat_items = Vec::new();
        collect_flattened_items(ctx, node, &mut flat_items, 0);

        let before_pseudo = ctx.styles.before(node).filter(|p| is_pseudo_rendered(p));
        let after_pseudo = ctx.styles.after(node).filter(|p| is_pseudo_rendered(p));
        let inline_before = before_pseudo
            .filter(|bp| {
                !bp.box_style.is_out_of_flow_positioned()
                    && bp.box_style.float == Float::None
                    && !is_pseudo_block_level(bp)
                    && bp.box_style.clear() == css::Clear::None
            })
            .map(|_| node);
        let inline_after = after_pseudo
            .filter(|ap| {
                !ap.box_style.is_out_of_flow_positioned()
                    && ap.box_style.float == Float::None
                    && !is_pseudo_block_level(ap)
                    && ap.box_style.clear() == css::Clear::None
            })
            .map(|_| node);

        let mut min_w = 0.0f32;
        let mut max_w = 0.0f32;
        if let Some(bp) = before_pseudo
            && inline_before.is_none()
            && !bp.box_style.is_out_of_flow_positioned()
        {
            let intr = measure_pseudo_intrinsic(ctx, bp);
            min_w = min_w.max(intr.min_content);
            max_w = max_w.max(intr.max_content);
        }

        let mut inline_buf: Vec<FlattenedItem> = Vec::new();
        let mut used_inline_before = false;
        let mut skip_until = 0usize;

        for (idx, &item) in flat_items.iter().enumerate() {
            if idx < skip_until {
                continue;
            }
            match item {
                FlattenedItem::PseudoBefore(owner) => {
                    if let Some(bp) = ctx.styles.before(owner)
                        && !bp.box_style.is_out_of_flow_positioned()
                    {
                        if !is_pseudo_block_level(bp)
                            && bp.box_style.float == Float::None
                            && bp.box_style.clear() == css::Clear::None
                        {
                            inline_buf.push(item);
                            continue;
                        }
                        if !inline_buf.is_empty() {
                            let b_owner = if !used_inline_before {
                                used_inline_before = true;
                                inline_before
                            } else {
                                None
                            };
                            let intr = InlineFC::measure_flattened_run_intrinsic_with_pseudo_owners(
                                ctx,
                                b_owner,
                                None,
                                &inline_buf,
                            );
                            min_w = min_w.max(intr.min_content);
                            max_w = max_w.max(intr.max_content);
                            inline_buf.clear();
                        }
                        let intr = measure_pseudo_intrinsic(ctx, bp);
                        min_w = min_w.max(intr.min_content);
                        max_w = max_w.max(intr.max_content);
                    }
                }
                FlattenedItem::PseudoAfter(owner) => {
                    if let Some(ap) = ctx.styles.after(owner)
                        && !ap.box_style.is_out_of_flow_positioned()
                    {
                        if !is_pseudo_block_level(ap)
                            && ap.box_style.float == Float::None
                            && ap.box_style.clear() == css::Clear::None
                        {
                            inline_buf.push(item);
                            continue;
                        }
                        if !inline_buf.is_empty() {
                            let b_owner = if !used_inline_before {
                                used_inline_before = true;
                                inline_before
                            } else {
                                None
                            };
                            let intr = InlineFC::measure_flattened_run_intrinsic_with_pseudo_owners(
                                ctx,
                                b_owner,
                                None,
                                &inline_buf,
                            );
                            min_w = min_w.max(intr.min_content);
                            max_w = max_w.max(intr.max_content);
                            inline_buf.clear();
                        }
                        let intr = measure_pseudo_intrinsic(ctx, ap);
                        min_w = min_w.max(intr.min_content);
                        max_w = max_w.max(intr.max_content);
                    }
                }
                FlattenedItem::Node(child) => {
                    if ctx.is_not_rendered(child) {
                        continue;
                    }
                    if ctx.dom.kind(child) == NodeKind::Element
                        && ctx.styles.box_style(child).is_out_of_flow_positioned()
                    {
                        continue;
                    }
                    if is_table_internal_node(ctx, child) {
                        if !inline_buf.is_empty() {
                            let b_owner = if !used_inline_before {
                                used_inline_before = true;
                                inline_before
                            } else {
                                None
                            };
                            let intr = InlineFC::measure_flattened_run_intrinsic_with_pseudo_owners(
                                ctx,
                                b_owner,
                                None,
                                &inline_buf,
                            );
                            min_w = min_w.max(intr.min_content);
                            max_w = max_w.max(intr.max_content);
                            inline_buf.clear();
                        }
                        let (run, next_idx) = collect_anon_table_run(ctx, &flat_items, idx);
                        skip_until = next_idx;
                        let inh = ctx.styles.inherited(node);
                        let intr = crate::table::measure_anonymous_table_intrinsic(ctx, inh, run);
                        min_w = min_w.max(intr.min_content);
                        max_w = max_w.max(intr.max_content);
                        continue;
                    }
                    if ctx.is_block_level(child) {
                        if !inline_buf.is_empty() {
                            let b_owner = if !used_inline_before {
                                used_inline_before = true;
                                inline_before
                            } else {
                                None
                            };
                            let intr = InlineFC::measure_flattened_run_intrinsic_with_pseudo_owners(
                                ctx,
                                b_owner,
                                None,
                                &inline_buf,
                            );
                            min_w = min_w.max(intr.min_content);
                            max_w = max_w.max(intr.max_content);
                            inline_buf.clear();
                        }
                        let intr = dispatch_measure_intrinsic(ctx, child);
                        min_w = min_w.max(intr.min_content);
                        max_w = max_w.max(intr.max_content);
                    } else {
                        inline_buf.push(FlattenedItem::Node(child));
                    }
                }
            }
        }
        if !inline_buf.is_empty()
            || (!used_inline_before && inline_before.is_some())
            || inline_after.is_some()
        {
            let b_owner = if !used_inline_before {
                inline_before
            } else {
                None
            };
            let intr = InlineFC::measure_flattened_run_intrinsic_with_pseudo_owners(
                ctx,
                b_owner,
                inline_after,
                &inline_buf,
            );
            min_w = min_w.max(intr.min_content);
            max_w = max_w.max(intr.max_content);
        }
        if let Some(ap) = after_pseudo
            && inline_after.is_none()
            && !ap.box_style.is_out_of_flow_positioned()
        {
            let intr = measure_pseudo_intrinsic(ctx, ap);
            min_w = min_w.max(intr.min_content);
            max_w = max_w.max(intr.max_content);
        }

        let clamped = clamp_intrinsic_sizes(min_w, max_w, style, &edges);
        let extra = edges.horizontal_pb() + edges.margin_left + edges.margin_right;
        IntrinsicSizes {
            min_content: (clamped.min_content + extra).max(0.0),
            max_content: (clamped.max_content + extra).max(0.0),
        }
    }
}

#[inline]
fn merge_opt_stacking_key(a: Option<(i8, i32)>, b: Option<(i8, i32)>) -> Option<(i8, i32)> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (x, y) => x.or(y),
    }
}

fn inline_node_max_stacking_key(
    ctx: &LayoutContext<'_>,
    node: NodeId,
    depth: u32,
    is_flex_or_grid_item: bool,
) -> Option<(i8, i32)> {
    if depth >= MAX_LAYOUT_DEPTH || ctx.is_not_rendered(node) {
        return None;
    }
    match ctx.dom.kind(node) {
        NodeKind::Text => {
            if ctx.dom.text(node).chars().all(|c| c.is_ascii_whitespace()) {
                None
            } else {
                Some((0, 0))
            }
        }
        NodeKind::Element => {
            let style = ctx.styles.box_style(node);
            if ctx.is_visually_hidden_sr_only(node) || style.opacity == 0 {
                return None;
            }
            if style.is_out_of_flow_positioned() || style.float != Float::None {
                return None;
            }
            let sk = stacking_key(ctx, node, is_flex_or_grid_item);
            let creates_sc = style.has_transform()
                || style.has_extra_stacking_trigger()
                || style.opacity < 255
                || (style.position != Position::Static && ctx.styles.z_index(node).is_some())
                || matches!(style.position, Position::Fixed | Position::Sticky)
                || (is_flex_or_grid_item && ctx.styles.z_index(node).is_some());

            if style.is_contents() {
                let mut best = None;
                if let Some(before) = ctx.styles.before(node)
                    && is_pseudo_rendered(before)
                    && !before.box_style.is_out_of_flow_positioned()
                    && before.box_style.float == Float::None
                {
                    best = merge_opt_stacking_key(
                        best,
                        Some(pseudo_stacking_key(before, is_flex_or_grid_item)),
                    );
                }
                for child in ctx.dom.children(node) {
                    best = merge_opt_stacking_key(
                        best,
                        inline_node_max_stacking_key(ctx, child, depth + 1, is_flex_or_grid_item),
                    );
                }
                if let Some(after) = ctx.styles.after(node)
                    && is_pseudo_rendered(after)
                    && !after.box_style.is_out_of_flow_positioned()
                    && after.box_style.float == Float::None
                {
                    best = merge_opt_stacking_key(
                        best,
                        Some(pseudo_stacking_key(after, is_flex_or_grid_item)),
                    );
                }
                return best;
            }

            if creates_sc {
                return Some(sk);
            }

            let tag = ctx.dom.tag(node);
            let is_replaced_leaf = crate::controls::is_renderable_image_object(ctx, node)
                || (crate::controls::is_atomic_inline_element(ctx.dom, node)
                    && !(tag == TagId::Button && style.display == Display::InlineFlex));
            if is_replaced_leaf {
                return Some(sk);
            }

            if style.display == Display::Inline {
                let has_box_decor = !style.background_color.is_transparent()
                    || (style.has_visible_border() && !style.border_color.is_transparent());
                let mut best = if sk != (0, 0) || has_box_decor {
                    Some(sk)
                } else {
                    None
                };
                if let Some(before) = ctx.styles.before(node)
                    && is_pseudo_rendered(before)
                    && !before.box_style.is_out_of_flow_positioned()
                    && before.box_style.float == Float::None
                {
                    best = merge_opt_stacking_key(best, Some(pseudo_stacking_key(before, false)));
                }
                for child in ctx.dom.children(node) {
                    best = merge_opt_stacking_key(
                        best,
                        inline_node_max_stacking_key(ctx, child, depth + 1, false),
                    );
                }
                if let Some(after) = ctx.styles.after(node)
                    && is_pseudo_rendered(after)
                    && !after.box_style.is_out_of_flow_positioned()
                    && after.box_style.float == Float::None
                {
                    best = merge_opt_stacking_key(best, Some(pseudo_stacking_key(after, false)));
                }
                return best;
            }

            if matches!(
                style.display,
                Display::InlineBlock
                    | Display::InlineFlex
                    | Display::InlineGrid
                    | Display::Block
                    | Display::Flex
                    | Display::Grid
                    | Display::ListItem
                    | Display::Table
            ) {
                let inh = ctx.styles.inherited(node);
                let outline = ctx.styles.outline(node);
                let has_box_decor = inh.visibility == Visibility::Visible
                    && (!style.background_color.is_transparent()
                        || ctx
                            .styles
                            .background(node)
                            .is_some_and(|bg| !matches!(bg.image, css::BackgroundImage::None))
                        || (style.has_visible_border() && !style.border_color.is_transparent())
                        || (outline.is_visible() && !outline.color.is_transparent())
                        || (style.display == Display::ListItem
                            && inh.list_style_type != ListStyleType::None));
                let mut best = if sk != (0, 0) || has_box_decor {
                    Some(sk)
                } else {
                    None
                };
                let child_is_fg = matches!(
                    style.display,
                    Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid
                );
                if let Some(before) = ctx.styles.before(node)
                    && is_pseudo_rendered(before)
                    && !before.box_style.is_out_of_flow_positioned()
                    && before.box_style.float == Float::None
                {
                    best = merge_opt_stacking_key(
                        best,
                        Some(pseudo_stacking_key(before, child_is_fg)),
                    );
                }
                for child in ctx.dom.children(node) {
                    best = merge_opt_stacking_key(
                        best,
                        inline_node_max_stacking_key(ctx, child, depth + 1, child_is_fg),
                    );
                }
                if let Some(after) = ctx.styles.after(node)
                    && is_pseudo_rendered(after)
                    && !after.box_style.is_out_of_flow_positioned()
                    && after.box_style.float == Float::None
                {
                    best = merge_opt_stacking_key(
                        best,
                        Some(pseudo_stacking_key(after, child_is_fg)),
                    );
                }
                return best;
            }

            Some(sk)
        }
        NodeKind::Document | NodeKind::Comment => None,
    }
}

fn inline_run_max_stacking_key(
    ctx: &LayoutContext<'_>,
    before_owner: Option<NodeId>,
    after_owner: Option<NodeId>,
    items: &[FlattenedItem],
) -> (i8, i32) {
    let mut max_sk: Option<(i8, i32)> = None;
    if let Some(owner) = before_owner
        && let Some(p) = ctx.styles.before(owner)
        && is_pseudo_rendered(p)
        && !p.box_style.is_out_of_flow_positioned()
        && p.box_style.float == Float::None
    {
        max_sk = merge_opt_stacking_key(max_sk, Some(pseudo_stacking_key(p, false)));
    }
    for &entry in items {
        let sk_opt = match entry {
            FlattenedItem::Node(id) => inline_node_max_stacking_key(ctx, id, 0, false),
            FlattenedItem::PseudoBefore(owner) => ctx
                .styles
                .before(owner)
                .filter(|p| {
                    is_pseudo_rendered(p)
                        && !p.box_style.is_out_of_flow_positioned()
                        && p.box_style.float == Float::None
                })
                .map(|p| pseudo_stacking_key(p, false)),
            FlattenedItem::PseudoAfter(owner) => ctx
                .styles
                .after(owner)
                .filter(|p| {
                    is_pseudo_rendered(p)
                        && !p.box_style.is_out_of_flow_positioned()
                        && p.box_style.float == Float::None
                })
                .map(|p| pseudo_stacking_key(p, false)),
        };
        max_sk = merge_opt_stacking_key(max_sk, sk_opt);
    }
    if let Some(owner) = after_owner
        && let Some(p) = ctx.styles.after(owner)
        && is_pseudo_rendered(p)
        && !p.box_style.is_out_of_flow_positioned()
        && p.box_style.float == Float::None
    {
        max_sk = merge_opt_stacking_key(max_sk, Some(pseudo_stacking_key(p, false)));
    }
    max_sk.unwrap_or((0, 0))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn layout_block_children_with_abs_and_slices(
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
    let mut flat_items = Vec::with_capacity(children.len());
    for &c in children {
        if ctx.is_not_rendered(c) {
            continue;
        }
        if ctx.dom.kind(c) == NodeKind::Element && ctx.styles.box_style(c).is_contents() {
            collect_flattened_items(ctx, c, &mut flat_items, 0);
        } else {
            flat_items.push(FlattenedItem::Node(c));
        }
    }
    let mut abs_entries = Vec::new();
    // A box laid out here (a table cell's content) is a BFC root: no child margin collapses out of
    // it, so its trailing margins stay inside its height.
    let (raw_h, trailing) = layout_block_items_stacked_raw(
        ctx,
        &flat_items,
        None,
        None,
        content_x,
        content_y,
        content_w,
        avail_h,
        text_align,
        0.0,
        &[],
        &mut abs_entries,
        paint_slices,
    );
    let h = (raw_h + trailing.value()).max(0.0);
    for entry in abs_entries {
        if let AbsChildEntry::Node {
            node,
            sx,
            sy,
            order,
        } = entry
        {
            abs_children.push((node, sx, sy, order));
        }
    }
    h
}

#[inline]
fn is_table_internal_node(ctx: &LayoutContext<'_>, node: NodeId) -> bool {
    if ctx.dom.kind(node) != NodeKind::Element {
        return false;
    }
    if matches!(
        ctx.dom.tag(node),
        TagId::Img
            | TagId::Svg
            | TagId::Input
            | TagId::Button
            | TagId::Textarea
            | TagId::Select
            | TagId::Iframe
    ) {
        return false;
    }
    let s = ctx.styles.box_style(node);
    if s.is_out_of_flow_positioned() || s.float != Float::None {
        return false;
    }
    if matches!(
        s.display,
        Display::TableRowGroup | Display::TableHeaderGroup | Display::TableFooterGroup
    ) {
        return ctx
            .dom
            .children(node)
            .any(|c| ctx.dom.kind(c) == NodeKind::Element && !ctx.is_not_rendered(c));
    }
    matches!(
        s.display,
        Display::TableRow | Display::TableCell
    ) || s.is_table_caption()
}

fn collect_anon_table_run(
    ctx: &LayoutContext<'_>,
    items: &[FlattenedItem],
    start: usize,
) -> (Vec<FlattenedItem>, usize) {
    let mut run = Vec::new();
    let mut i = start;
    let mut end = start;
    while i < items.len() {
        match items[i] {
            FlattenedItem::Node(n) => {
                if ctx.is_not_rendered(n) {
                    i += 1;
                    continue;
                }
                if ctx.dom.kind(n) == NodeKind::Text && ctx.dom.text(n).trim().is_empty() {
                    i += 1;
                    continue;
                }
                if is_table_internal_node(ctx, n) {
                    run.push(FlattenedItem::Node(n));
                    i += 1;
                    end = i;
                    continue;
                }
                break;
            }
            _ => break,
        }
    }
    (run, end)
}

#[allow(clippy::too_many_arguments)]
fn layout_block_items_stacked_raw(
    ctx: &mut LayoutContext<'_>,
    items: &[FlattenedItem],
    mut pending_inline_before: Option<NodeId>,
    pending_inline_after: Option<NodeId>,
    content_x: f32,
    content_y: f32,
    content_w: f32,
    avail_h: Option<f32>,
    text_align: css::TextAlign,
    first_line_indent: f32,
    top_empties: &[NodeId],
    abs_entries: &mut Vec<AbsChildEntry>,
    paint_slices: &mut Vec<(usize, usize, i8, i32, usize)>,
) -> (f32, MarginSet) {
    // `text-indent` applies only to this container's first formatted line: the first
    // `flush_inline` (which always precedes any block-level child) consumes it.
    let pending_indent = std::cell::Cell::new(first_line_indent);
    let mut cur_y = content_y;
    // Adjoining margins not yet applied to `cur_y`, from the last in-flow box or empty box.
    let mut prev_margin_bottom = MarginSet::default();
    let mut inline_run: Vec<FlattenedItem> = Vec::new();
    let mut inline_first_order: usize = ctx.alloc_stack_order();
    let collapsed_top_child = ctx.collapsed_top_child.take();

    let flush_inline = |ctx: &mut LayoutContext<'_>,
                        inline_run: &mut Vec<FlattenedItem>,
                        before_owner: Option<NodeId>,
                        after_owner: Option<NodeId>,
                        cur_y: &mut f32,
                        prev_margin_bottom: &mut MarginSet,
                        paint_slices: &mut Vec<(usize, usize, i8, i32, usize)>,
                        abs_entries: &mut Vec<AbsChildEntry>,
                        first_order: usize| {
        let indent = pending_indent.replace(0.0);
        if inline_run.is_empty() && before_owner.is_none() && after_owner.is_none() {
            return;
        }
        // Skip purely whitespace-only inline runs between blocks when no pseudo owner is attached.
        let all_ws = before_owner.is_none()
            && after_owner.is_none()
            && inline_run.iter().all(|&entry| match entry {
                FlattenedItem::Node(id) => {
                    ctx.dom.kind(id) == NodeKind::Text
                        && ctx.dom.text(id).chars().all(|c| c.is_ascii_whitespace())
                }
                FlattenedItem::PseudoBefore(_) | FlattenedItem::PseudoAfter(_) => false,
            });
        if all_ws {
            inline_run.clear();
            return;
        }
        *cur_y += prev_margin_bottom.take_value();
        let max_sk = inline_run_max_stacking_key(ctx, before_owner, after_owner, inline_run);
        let run_cmd_start = ctx.arena.display_list.len();
        let mut abs_anchors = Vec::new();
        ctx.first_line_indent = indent;
        let h = InlineFC::layout_flattened_run_with_pseudo_owners(
            ctx,
            before_owner,
            after_owner,
            inline_run,
            content_x,
            *cur_y,
            content_w,
            text_align,
            &mut abs_anchors,
        );
        let run_cmd_end = ctx.arena.display_list.len();
        if run_cmd_end > run_cmd_start {
            // Appendix E steps 6-7: in-flow inline content paints above floats and block
            // backgrounds, so a plain run gets the `(0, 2)` key (see `float_key`).
            let (layer, z) = if max_sk == (0, 0) { (0, 2) } else { max_sk };
            paint_slices.push((run_cmd_start, run_cmd_end, layer, z, first_order));
        }
        for (abs_node, sx, sy) in abs_anchors {
            abs_entries.push(AbsChildEntry::Node {
                node: abs_node,
                sx,
                sy,
                order: ctx.alloc_stack_order(),
            });
        }
        *cur_y += h;
        inline_run.clear();
    };

    let mut skip_until = 0usize;
    for (idx, &item) in items.iter().enumerate() {
        if idx < skip_until {
            continue;
        }
        let order = ctx.alloc_stack_order();
        match item {
            FlattenedItem::PseudoBefore(owner) | FlattenedItem::PseudoAfter(owner) => {
                let is_before = matches!(item, FlattenedItem::PseudoBefore(_));
                let pseudo_opt = if is_before {
                    ctx.styles.before(owner).cloned()
                } else {
                    ctx.styles.after(owner).cloned()
                };
                let Some(pseudo) = pseudo_opt else {
                    continue;
                };
                if !is_pseudo_rendered(&pseudo) {
                    continue;
                }
                let p_style = &pseudo.box_style;
                if p_style.is_out_of_flow_positioned() {
                    let static_y = cur_y + prev_margin_bottom.value();
                    abs_entries.push(AbsChildEntry::Pseudo {
                        owner,
                        is_before,
                        sx: content_x,
                        sy: static_y,
                        order,
                    });
                    continue;
                }
                if p_style.float != Float::None && content_w > 0.0 {
                    flush_inline(
                        ctx,
                        &mut inline_run,
                        pending_inline_before.take(),
                        None,
                        &mut cur_y,
                        &mut prev_margin_bottom,
                        paint_slices,
                        abs_entries,
                        inline_first_order,
                    );
                                cur_y += prev_margin_bottom.take_value();
                    let p_edges = BoxEdges::resolve(p_style, content_w);
                    let max_avail_border =
                        (content_w - p_edges.margin_left - p_edges.margin_right).max(0.0);
                    let border_w = if let Some(cw) =
                        resolve_content_width(p_style, &p_edges, content_w)
                    {
                        cw + p_edges.horizontal_pb()
                    } else {
                        let intr = measure_pseudo_intrinsic(ctx, &pseudo);
                        let pref_max =
                            (intr.max_content - p_edges.margin_left - p_edges.margin_right).max(0.0);
                        let pref_min =
                            (intr.min_content - p_edges.margin_left - p_edges.margin_right).max(0.0);
                        let raw_border = pref_max
                            .min(max_avail_border)
                            .max(pref_min.min(max_avail_border));
                        let content_only = (raw_border - p_edges.horizontal_pb()).max(0.0);
                        clamp_width(content_only, p_style, &p_edges, content_w)
                            + p_edges.horizontal_pb()
                    };
                    let outer_w = border_w + p_edges.margin_left + p_edges.margin_right;
                    let mut place_y =
                        compute_clearance_y(&ctx.active_floats, p_style.clear(), cur_y, cur_y, false);
                    for af in &ctx.active_floats {
                        if af.top > place_y {
                            place_y = af.top;
                        }
                    }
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
                            let x = match p_style.float {
                                Float::Left | Float::None => left_edge,
                                Float::Right => (right_edge - outer_w).max(content_x),
                            };
                            break (x, border_w);
                        }
                        if next_y.is_finite() && next_y > place_y {
                            place_y = next_y;
                        } else {
                            let x = match p_style.float {
                                Float::Left | Float::None => content_x,
                                Float::Right => (content_x + content_w - outer_w).max(content_x),
                            };
                            break (x, border_w);
                        }
                    };
                    let fy = place_y + p_edges.margin_top;
                    let saved = std::mem::take(&mut ctx.active_floats);
                    ctx.forced_border_width = Some(final_border_w);
                    let (layer, z) = pseudo_stacking_key(&pseudo, false);
                    let c_cmd_start = ctx.arena.display_list.len();
                    let out = layout_pseudo_box(
                        ctx,
                        &pseudo,
                        LayoutConstraints {
                            x: fx,
                            y: fy,
                            available_width: final_border_w
                                + p_edges.margin_left
                                + p_edges.margin_right,
                            available_height: avail_h,
                        },
                    );
                    let c_cmd_end = ctx.arena.display_list.len();
                    if c_cmd_end > c_cmd_start {
                        paint_slices.push((c_cmd_start, c_cmd_end, layer, z, order));
                    }
                    ctx.active_floats = saved;
                    ctx.active_floats.push(ActiveFloat {
                        side: p_style.float,
                        left: out.border_box[0] - p_edges.margin_left,
                        right: out.border_box[0] + out.border_box[2] + p_edges.margin_right,
                        top: out.border_box[1] - p_edges.margin_top,
                        bottom: out.border_box[1] + out.border_box[3] + out.margin_bottom,
                    });
                    continue;
                }
                if !is_pseudo_block_level(&pseudo) && p_style.clear() == css::Clear::None {
                    if inline_run.is_empty() {
                        inline_first_order = order;
                    }
                    inline_run.push(item);
                    continue;
                }
                // Block-level or cleared pseudo-element.
                flush_inline(
                    ctx,
                    &mut inline_run,
                    pending_inline_before.take(),
                    None,
                    &mut cur_y,
                    &mut prev_margin_bottom,
                    paint_slices,
                    abs_entries,
                    inline_first_order,
                );
                let p_edges = BoxEdges::resolve(p_style, content_w);
                let clear = p_style.clear();
                let cur_y_before_margin = cur_y;
                let adjoining = prev_margin_bottom.merged(MarginSet::of(p_edges.margin_top));
                cur_y += adjoining.value();
                if clear != css::Clear::None {
                    cur_y = compute_clearance_y(
                        &ctx.active_floats,
                        clear,
                        cur_y_before_margin,
                        cur_y,
                        (cur_y_before_margin - content_y).abs() < 0.01,
                    );
                }
                let (layer, z) = pseudo_stacking_key(&pseudo, false);
                let c_cmd_start = ctx.arena.display_list.len();
                let out = layout_pseudo_box(
                    ctx,
                    &pseudo,
                    LayoutConstraints {
                        x: content_x,
                        y: cur_y,
                        available_width: content_w,
                        available_height: avail_h,
                    },
                );
                let c_cmd_end = ctx.arena.display_list.len();
                if c_cmd_end > c_cmd_start {
                    paint_slices.push((c_cmd_start, c_cmd_end, layer, z, order));
                }
                cur_y = out.border_box[1] + out.border_box[3];
                prev_margin_bottom = MarginSet::of(out.margin_bottom);
                continue;
            }
            FlattenedItem::Node(child) => {
                if ctx.is_not_rendered(child) {
                    continue;
                }

                let is_elem = ctx.dom.kind(child) == NodeKind::Element;
                if is_elem && ctx.styles.box_style(child).is_out_of_flow_positioned() {
                    if !inline_run.is_empty()
                        && matches!(
                            ctx.styles.box_style(child).display,
                            Display::Inline
                                | Display::InlineBlock
                                | Display::InlineFlex
                                | Display::InlineGrid
                        )
                    {
                        inline_run.push(FlattenedItem::Node(child));
                        continue;
                    }
                    let static_y = cur_y + prev_margin_bottom.value();
                    abs_entries.push(AbsChildEntry::Node {
                        node: child,
                        sx: content_x,
                        sy: static_y,
                        order,
                    });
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
                        pending_inline_before.take(),
                        None,
                        &mut cur_y,
                        &mut prev_margin_bottom,
                        paint_slices,
                        abs_entries,
                        inline_first_order,
                    );
                    // CSS 2.1 §8.3.1: Floats are out of normal flow and do NOT prevent
                    // margin collapsing between preceding and following in-flow blocks.
                    // Place the float at the position of the pending bottom margin without
                    // consuming `prev_margin_bottom` or advancing `cur_y`.
                    let float_start_y = cur_y + prev_margin_bottom.value();

                    let c_style = *ctx.styles.box_style(child);
                    let c_edges = BoxEdges::resolve(&c_style, content_w);
                    let max_avail_border =
                        (content_w - c_edges.margin_left - c_edges.margin_right).max(0.0);
                    let border_w =
                        if let Some(cw) = resolve_content_width(&c_style, &c_edges, content_w) {
                            cw + c_edges.horizontal_pb()
                        } else {
                            let intr = dispatch_measure_intrinsic(ctx, child);
                            let pref_max = (intr.max_content
                                - c_edges.margin_left
                                - c_edges.margin_right)
                                .max(0.0);
                            let pref_min = (intr.min_content
                                - c_edges.margin_left
                                - c_edges.margin_right)
                                .max(0.0);
                            let raw_border = pref_max
                                .min(max_avail_border)
                                .max(pref_min.min(max_avail_border));
                            let content_only = (raw_border - c_edges.horizontal_pb()).max(0.0);
                            clamp_width(content_only, &c_style, &c_edges, content_w)
                                + c_edges.horizontal_pb()
                        };
                    let outer_w = border_w + c_edges.margin_left + c_edges.margin_right;

                    let mut place_y = compute_clearance_y(
                        &ctx.active_floats,
                        c_style.clear(),
                        float_start_y,
                        float_start_y,
                        false,
                    );
                    for af in &ctx.active_floats {
                        if af.top > place_y {
                            place_y = af.top;
                        }
                    }

                    let (fx, final_border_w) = loop {
                        let mut left_float_max_right = f32::NEG_INFINITY;
                        let mut right_float_min_left = f32::INFINITY;
                        let mut has_left_float = false;
                        let mut has_right_float = false;
                        let mut next_y = f32::INFINITY;
                        let mut has_overlap = false;

                        for af in &ctx.active_floats {
                            if place_y >= af.top - 0.01 && place_y < af.bottom - 0.01 {
                                has_overlap = true;
                                if af.bottom > place_y + 0.01 {
                                    next_y = next_y.min(af.bottom);
                                }
                                match af.side {
                                    Float::Left => {
                                        has_left_float = true;
                                        left_float_max_right = left_float_max_right.max(af.right);
                                    }
                                    Float::Right => {
                                        has_right_float = true;
                                        right_float_min_left = right_float_min_left.min(af.left);
                                    }
                                    Float::None => {}
                                }
                            }
                        }

                        // CSS 2.1 §9.5.1 Rules 1, 2, 3, and 7:
                        // - A left float starts at `max(content_x, left_float_max_right)`.
                        //   It may not overlap any right float (`x + outer_w <= right_float_min_left`),
                        //   and if another left float is to its left, may not stick past `content_x + content_w`.
                        // - Analogously for a right float.
                        let cb_right = content_x + content_w;
                        // Absorb 0.1% fixed-point quantization for percentage-width floats
                        // (e.g. 6 × 16.6666667% stored as 16.7% = 100.2%).
                        let pct_slack = if c_style.width.is_percent() {
                            (content_w * 0.005).clamp(1.0, 6.0)
                        } else {
                            0.01
                        };
                        let fits = match child_float {
                            Float::Left | Float::None => {
                                let x = if has_left_float {
                                    content_x.max(left_float_max_right)
                                } else {
                                    content_x
                                };
                                let ok_right = !has_right_float || x + outer_w <= right_float_min_left + 0.01;
                                let ok_cb = !has_left_float || x + outer_w <= cb_right + pct_slack;
                                if !has_overlap || (ok_right && ok_cb) {
                                    let bw = if has_left_float && x + outer_w > cb_right + 0.01 {
                                        (cb_right - x - c_edges.margin_left - c_edges.margin_right).max(0.0)
                                    } else {
                                        border_w
                                    };
                                    Some((x, bw))
                                } else {
                                    None
                                }
                            }
                            Float::Right => {
                                let r = if has_right_float {
                                    cb_right.min(right_float_min_left)
                                } else {
                                    cb_right
                                };
                                let x = r - outer_w;
                                let ok_left = !has_left_float || x >= left_float_max_right - 0.01;
                                let ok_cb = !has_right_float || x >= content_x - pct_slack;
                                if !has_overlap || (ok_left && ok_cb) {
                                    let (fx, bw) = if has_right_float && x < content_x - 0.01 {
                                        (
                                            content_x,
                                            (r - content_x - c_edges.margin_left - c_edges.margin_right).max(0.0),
                                        )
                                    } else {
                                        (x, border_w)
                                    };
                                    Some((fx, bw))
                                } else {
                                    None
                                }
                            }
                        };

                        if let Some((x, bw)) = fits {
                            break (x, bw);
                        }

                        if next_y.is_finite() && next_y > place_y {
                            place_y = next_y;
                        } else {
                            let x = match child_float {
                                Float::Left | Float::None => content_x,
                                Float::Right => content_x + content_w - outer_w,
                            };
                            break (x, border_w);
                        }
                    };

                    let fy = place_y + c_edges.margin_top;
                    let box_slot = ctx.arena.rects.len();
                    ctx.arena.rects.push([0.0; 4]);
                    ctx.arena.node_ids.push(child);

                    let saved = std::mem::take(&mut ctx.active_floats);
                    ctx.forced_border_width = Some(final_border_w);
                    // CSS 2.1 Appendix E step 5: a non-positioned float paints above the in-flow
                    // block backgrounds of its stacking context. `(0, 1)` is otherwise unused, so
                    // it sorts after normal-flow `(0, 0)` content and is hoisted to the context.
                    let float_key = match stacking_key(ctx, child, false) {
                        (0, 0) => (0, 1),
                        key => key,
                    };
                    let c_cmd_start = ctx.arena.display_list.len();
                    let hoisted_start = ctx.hoisted.len();
                    ctx.hoist_enabled = true;
                    let out = dispatch_layout(
                        ctx,
                        child,
                        LayoutConstraints {
                            x: fx,
                            y: fy,
                            available_width: final_border_w
                                + c_edges.margin_left
                                + c_edges.margin_right,
                            available_height: avail_h,
                        },
                    );
                    let c_cmd_end = ctx.arena.display_list.len();
                    push_child_paint_slices(
                        ctx,
                        paint_slices,
                        hoisted_start,
                        (c_cmd_start, c_cmd_end),
                        float_key,
                        order,
                    );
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

                if is_elem && child_float == Float::None && is_table_internal_node(ctx, child) {
                    flush_inline(
                        ctx,
                        &mut inline_run,
                        pending_inline_before.take(),
                        None,
                        &mut cur_y,
                        &mut prev_margin_bottom,
                        paint_slices,
                        abs_entries,
                        inline_first_order,
                    );
                    let (run, next_idx) = collect_anon_table_run(ctx, items, idx);
                    skip_until = next_idx;
                                cur_y += prev_margin_bottom.take_value();
                    let parent_inh = ctx
                        .dom
                        .parent(child)
                        .map(|p| *ctx.styles.inherited(p))
                        .unwrap_or_default();
                    let c_cmd_start = ctx.arena.display_list.len();
                    let out = crate::table::layout_anonymous_table(
                        ctx,
                        parent_inh,
                        run,
                        LayoutConstraints {
                            x: content_x,
                            y: cur_y,
                            available_width: content_w,
                            available_height: avail_h,
                        },
                    );
                    let c_cmd_end = ctx.arena.display_list.len();
                    if c_cmd_end > c_cmd_start {
                        paint_slices.push((c_cmd_start, c_cmd_end, 0, 0, order));
                    }
                    cur_y = out.border_box[1] + out.border_box[3];
                    prev_margin_bottom = MarginSet::default();
                    continue;
                }

                if ctx.is_block_level(child) {
                    flush_inline(
                        ctx,
                        &mut inline_run,
                        pending_inline_before.take(),
                        None,
                        &mut cur_y,
                        &mut prev_margin_bottom,
                        paint_slices,
                        abs_entries,
                        inline_first_order,
                    );

                    let child_style = *ctx.styles.box_style(child);
                    let child_edges = BoxEdges::resolve(&child_style, content_w);
                    let clear = child_style.clear();
                    let self_collapsing = is_self_collapsing(ctx, child, content_w);
                    // A leading self-collapsing child's margins are already part of this box's own
                    // collapsed top margin (`top_empties`), so it sits at the top of the content.
                    let in_parent_top = top_empties.contains(&child);

                    let cur_y_before_margin = cur_y;
                    let can_adjoin_float = prev_margin_bottom.value() == 0.0;
                    // Position of a self-collapsing child, which does not advance `cur_y`: it sits
                    // where the adjoining margins so far place it, and its margins join the set below.
                    let mut empty_box_y = cur_y;
                    let mut clearance_applied = false;
                    if self_collapsing {
                        if !in_parent_top {
                            empty_box_y += prev_margin_bottom
                                .merged(self_collapse_top(ctx, child, content_w))
                                .value();
                            if clear != css::Clear::None {
                                let cleared = compute_clearance_y(
                                    &ctx.active_floats,
                                    clear,
                                    cur_y_before_margin,
                                    empty_box_y,
                                    can_adjoin_float,
                                );
                                if (cleared - empty_box_y).abs() > 0.01 {
                                    // Clearance applies, so the box's top margin is absorbed by it and
                                    // the margins below the box start afresh from its position.
                                    clearance_applied = true;
                                    cur_y = cleared;
                                    empty_box_y = cleared;
                                    prev_margin_bottom = MarginSet::default();
                                }
                            }
                        }
                    } else {
                        // The parent already applied the top margin of the first child that
                        // collapsed through its own top edge.
                        let mt_set = if in_parent_top || collapsed_top_child == Some(child) {
                            MarginSet::default()
                        } else if is_plain_block(ctx, child) {
                            top_margin_set(ctx, child, content_w)
                        } else {
                            MarginSet::of(child_edges.margin_top)
                        };
                        let adjoining = prev_margin_bottom.merged(mt_set);
                        prev_margin_bottom = MarginSet::default();
                        cur_y += adjoining.value();

                        if clear != css::Clear::None {
                            cur_y = compute_clearance_y(
                                &ctx.active_floats,
                                clear,
                                cur_y_before_margin,
                                cur_y,
                                can_adjoin_float,
                            );
                        }
                    }

                    let is_child_bfc = ctx.establishes_bfc(child);
                    // An empty formatting-context root keeps its margins outside, so it is placed at
                    // the collapsed position rather than cleared against floats.
                    let (child_x, child_avail_w) = if is_child_bfc && !self_collapsing {
                        let gutter = if is_child_bfc { 0.0 } else { 10.0 };
                        let est_h = if is_child_bfc {
                            child_style.height.to_px_raw().unwrap_or(20.0).max(16.0)
                        } else {
                            1.0
                        };
                        let min_needed = if is_child_bfc {
                            resolve_content_width(&child_style, &child_edges, content_w)
                                .map(|cw| {
                                    (cw + child_edges.horizontal_pb()
                                        + child_edges.margin_left
                                        + child_edges.margin_right)
                                        .max(0.0)
                                        .min(content_w)
                                })
                                .unwrap_or_else(|| {
                                    // Per CSS 2.1 §9.5, a `width: auto` block-level BFC (e.g.
                                    // `overflow: hidden` or `display: flow-root`) shrinks to the
                                    // available width next to floats rather than dropping below
                                    // due to its children's min-content width. Tables, flex, grid,
                                    // and replaced elements still require their min-content width.
                                    if child_style.display == Display::Block {
                                        let min_w = child_style
                                            .min_width
                                            .resolve(content_w)
                                            .unwrap_or(0.0)
                                            .max(0.0);
                                        let own_min = min_w
                                            + child_edges.horizontal_pb()
                                            + child_edges.margin_left
                                            + child_edges.margin_right;
                                        own_min.max(1.0).min(content_w)
                                    } else {
                                        dispatch_measure_intrinsic(ctx, child)
                                            .min_content
                                            .min(content_w)
                                    }
                                })
                        } else {
                            180.0f32.min(content_w)
                        };
                        let (cy, cx, cw) = find_clear_span_for_content(
                            &ctx.active_floats,
                            content_x,
                            content_w,
                            cur_y,
                            gutter,
                            est_h,
                            min_needed,
                        );
                        cur_y = cy;
                        (cx, cw)
                    } else {
                        (content_x, content_w)
                    };

                    let child_y = if self_collapsing { empty_box_y } else { cur_y };
                    let box_slot = ctx.arena.rects.len();
                    ctx.arena.rects.push([0.0; 4]);
                    ctx.arena.node_ids.push(child);

                    let (mut layer, mut z) = stacking_key(ctx, child, false);
                    if (layer, z) == (0, 0)
                        && ctx.should_clip(child)
                        && ctx.dom.children(child).next().is_some()
                    {
                        // A clipping block keeps its content (text and escaped positioned boxes)
                        // in one contiguous slice, so order it with the inline-level content.
                        (layer, z) = (0, 2);
                    }
                    let c_cmd_start = ctx.arena.display_list.len();
                    let hoisted_start = ctx.hoisted.len();
                    ctx.hoist_enabled = true;
                    let out = dispatch_layout(
                        ctx,
                        child,
                        LayoutConstraints {
                            x: child_x,
                            y: child_y,
                            available_width: child_avail_w,
                            available_height: avail_h,
                        },
                    );
                    let c_cmd_end = ctx.arena.display_list.len();
                    push_child_paint_slices(
                        ctx,
                        paint_slices,
                        hoisted_start,
                        (c_cmd_start, c_cmd_end),
                        (layer, z),
                        order,
                    );

                    ctx.arena.rects[box_slot] = out.border_box;
                    let child_rel_dy = if ctx.styles.box_style(child).position == Position::Relative {
                        let inset = ctx.styles.inset_style(child);
                        inset
                            .top()
                            .resolve(avail_h.unwrap_or(0.0))
                            .or_else(|| inset.bottom().resolve(avail_h.unwrap_or(0.0)).map(|b| -b))
                            .unwrap_or(0.0)
                    } else {
                        0.0
                    };
                    if self_collapsing {
                        if !in_parent_top {
                            let margins = if clearance_applied {
                                self_collapse_below(ctx, child, content_w)
                            } else {
                                self_collapse_set(ctx, child, content_w)
                            };
                            prev_margin_bottom = prev_margin_bottom.merged(margins);
                        }
                    } else {
                        cur_y = (out.border_box[1] - child_rel_dy) + out.border_box[3];
                        prev_margin_bottom = bottom_margin_set(ctx, child, content_w);
                    }
                } else {
                    if inline_run.is_empty() {
                        inline_first_order = order;
                    }
                    inline_run.push(FlattenedItem::Node(child));
                }
            }
        }
    }

    flush_inline(
        ctx,
        &mut inline_run,
        pending_inline_before.take(),
        pending_inline_after,
        &mut cur_y,
        &mut prev_margin_bottom,
        paint_slices,
        abs_entries,
        inline_first_order,
    );

    (cur_y - content_y, prev_margin_bottom)
}

/// `true` if `node` is laid out by the plain block formatting path (not replaced, form control,
/// preformatted, table, flex or grid).
fn is_plain_block(ctx: &LayoutContext<'_>, node: NodeId) -> bool {
    ctx.dom.kind(node) == NodeKind::Element
        && ctx.dom.tag(node) != TagId::Html
        && matches!(ctx.styles.box_style(node).display, Display::Block)
        && !matches!(
            ctx.dom.tag(node),
            TagId::Img
                | TagId::Svg
                | TagId::Input
                | TagId::Textarea
                | TagId::Select
                | TagId::Button
                | TagId::Hr
                | TagId::Br
        )
        && !crate::controls::is_renderable_image_object(ctx, node)
        && !ctx.is_preformatted_block(node)
        && !ctx.is_grid_as_flex_fallback(node)
}

/// CSS 2.1 §8.3.1: a set of vertically adjoining margins. The set collapses to its largest
/// positive member plus its most negative member (each defaults to zero).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct MarginSet {
    pos: f32,
    neg: f32,
}

impl MarginSet {
    fn of(m: f32) -> Self {
        if m < 0.0 {
            Self { pos: 0.0, neg: m }
        } else {
            Self { pos: m, neg: 0.0 }
        }
    }

    fn merged(self, other: Self) -> Self {
        Self {
            pos: self.pos.max(other.pos),
            neg: self.neg.min(other.neg),
        }
    }

    fn value(self) -> f32 {
        self.pos + self.neg
    }

    /// Returns the collapsed value once the margins are applied to the flow, and resets the set.
    fn take_value(&mut self) -> f32 {
        let v = self.value();
        *self = Self::default();
        v
    }
}

/// How one flow child of a block affects margin collapsing at the block's top or bottom edge.
enum FlowChild {
    /// Out of flow, not rendered, collapsible whitespace, or a float (floats never separate margins).
    Ignored,
    /// A self-collapsing empty box: all of its margins adjoin its neighbours'.
    Empty(NodeId),
    /// A block-level box whose outer margin joins the adjoining set.
    Block(NodeId),
    /// Anything that separates the adjoining margins (inline content, pseudo-elements, a cleared
    /// box, a block after floats that it must clear below, ...).
    Separator,
}

/// The leading children of a block whose top margin collapses through the block's top edge
/// (CSS 2.1 §8.3.1). `empties` are self-collapsing boxes whose margins are already part of the
/// block's own top margin; `absorbed` is the first non-empty child whose top margin is part of it.
#[derive(Default)]
struct TopWalk {
    empties: Vec<NodeId>,
    absorbed: Option<NodeId>,
}

/// `true` if `node` takes part in parent/child margin collapsing: a plain block box that is not a
/// formatting-context root and is not laid out by a flex, grid, fieldset or multicol container.
fn is_collapse_participant(ctx: &LayoutContext<'_>, node: NodeId) -> bool {
    if !is_plain_block(ctx, node) {
        return false;
    }
    let style = ctx.styles.box_style(node);
    // `<body>`'s `overflow` is propagated to the viewport (CSS Overflow §3.3), so on its own it
    // does not make `<body>` a BFC root.
    let is_bfc = if ctx.dom.tag(node) == TagId::Body {
        style.float != Float::None || style.is_flow_root() || style.is_out_of_flow_positioned()
    } else {
        ctx.establishes_bfc(node)
    };
    if is_bfc {
        return false;
    }
    if let Some(parent) = ctx.dom.parent(node)
        && ctx.dom.kind(parent) == NodeKind::Element
        && matches!(
            ctx.styles.box_style(parent).display,
            Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid
        )
    {
        return false;
    }
    !(ctx.dom.tag(node) == TagId::Fieldset
        || style.is_multicol()
        || style.has_extra_stacking_trigger())
}

/// `true` if the text node `text` is collapsible white space only, so it creates no line box: it
/// holds nothing but space, tab, LF, CR or FF (`&nbsp;` U+00A0 is content, not white space) and
/// its parent does not preserve white space.
fn is_collapsible_blank_text(ctx: &LayoutContext<'_>, text: NodeId) -> bool {
    let preserved = ctx.dom.parent(text).is_some_and(|p| {
        ctx.is_preformatted_block(p)
            || matches!(
                ctx.styles.inherited(p).white_space,
                css::WhiteSpace::Pre | css::WhiteSpace::PreWrap
            )
    });
    !preserved && ctx.dom.text(text).chars().all(|c| c.is_ascii_whitespace())
}

/// `true` if a rendered `::before` or `::after` pseudo-element sits on `node`.
fn has_rendered_pseudo(ctx: &LayoutContext<'_>, node: NodeId) -> bool {
    ctx.styles.before(node).is_some_and(is_pseudo_rendered)
        || ctx.styles.after(node).is_some_and(is_pseudo_rendered)
}

/// CSS 2.1 §8.3.1: `node`'s top margin may collapse with its first in-flow child's.
fn top_collapse_allowed(ctx: &LayoutContext<'_>, node: NodeId, avail_w: f32) -> bool {
    if !is_collapse_participant(ctx, node) {
        return false;
    }
    let edges = BoxEdges::resolve(ctx.styles.box_style(node), avail_w);
    edges.border[BoxStyle::TOP] == 0.0
        && edges.padding[BoxStyle::TOP] == 0.0
        && !ctx.styles.before(node).is_some_and(is_pseudo_rendered)
}

/// CSS 2.1 §8.3.1: `node`'s bottom margin may collapse with its last in-flow child's. Requires an
/// auto height (`max-height` does not prevent it) and a zero `min-height`. A rendered `::after`
/// ends the content with a box that separates the margins; a `::before` only matters when no
/// in-flow content follows it (its line box would then sit above the collapsed margins).
fn bottom_collapse_allowed(ctx: &LayoutContext<'_>, node: NodeId, avail_w: f32) -> bool {
    if !is_collapse_participant(ctx, node) {
        return false;
    }
    let style = ctx.styles.box_style(node);
    if !style.height.is_auto() || style.min_height.to_px_raw().unwrap_or(0.0) > 0.0 {
        return false;
    }
    let edges = BoxEdges::resolve(style, avail_w);
    if edges.border[BoxStyle::BOTTOM] != 0.0 || edges.padding[BoxStyle::BOTTOM] != 0.0 {
        return false;
    }
    if ctx.styles.after(node).is_some_and(is_pseudo_rendered) {
        return false;
    }
    !ctx.styles.before(node).is_some_and(is_pseudo_rendered)
        || has_in_flow_content(ctx, node, avail_w)
}

/// `true` if `node` has any in-flow content other than self-collapsing empty boxes.
fn has_in_flow_content(ctx: &LayoutContext<'_>, node: NodeId, avail_w: f32) -> bool {
    let mut items = Vec::new();
    collect_flattened_items(ctx, node, &mut items, 0);
    let mut saw_float = false;
    items.into_iter().any(|item| {
        match classify_flow_item(ctx, item, false, &mut saw_float, avail_w) {
            FlowChild::Ignored | FlowChild::Empty(_) => false,
            FlowChild::Block(_) | FlowChild::Separator => true,
        }
    })
}

/// `true` if `node` may be an empty box whose margins collapse through it: a plain block box that
/// is not a formatting-context root, or a nested `<html>` element (only the document element is a
/// root). An empty formatting-context root keeps its margins (`block-no-content-7`).
fn is_empty_box_candidate(ctx: &LayoutContext<'_>, node: NodeId) -> bool {
    if ctx.dom.tag(node) == TagId::Html {
        return ctx.dom.kind(node) == NodeKind::Element
            && ctx
                .dom
                .parent(node)
                .is_some_and(|p| ctx.dom.kind(p) == NodeKind::Element)
            && ctx.styles.box_style(node).display == Display::Block;
    }
    is_collapse_participant(ctx, node)
}

/// CSS 2.1 §8.3.1: a box whose margins collapse through it. It has zero height, no line boxes,
/// no vertical border or padding, a zero `min-height`, and only self-collapsing in-flow children
/// (floats and out-of-flow boxes do not count). A `clear` on it only matters when clearance
/// actually applies, which the stacking code checks against the active floats.
fn is_self_collapsing(ctx: &LayoutContext<'_>, node: NodeId, avail_w: f32) -> bool {
    if !is_empty_box_candidate(ctx, node) {
        return false;
    }
    let style = ctx.styles.box_style(node);
    if !(style.height.is_auto() || style.height.to_px_raw() == Some(0.0))
        || style.min_height.to_px_raw().unwrap_or(0.0) > 0.0
    {
        return false;
    }
    let edges = BoxEdges::resolve(style, avail_w);
    if edges.border[BoxStyle::TOP] != 0.0
        || edges.border[BoxStyle::BOTTOM] != 0.0
        || edges.padding[BoxStyle::TOP] != 0.0
        || edges.padding[BoxStyle::BOTTOM] != 0.0
        || has_rendered_pseudo(ctx, node)
    {
        return false;
    }
    let mut items = Vec::new();
    collect_flattened_items(ctx, node, &mut items, 0);
    items.into_iter().all(|item| {
        let FlattenedItem::Node(c) = item else {
            return false;
        };
        match ctx.dom.kind(c) {
            NodeKind::Text => is_collapsible_blank_text(ctx, c),
            NodeKind::Element => {
                if ctx.is_not_rendered(c) || ctx.styles.box_style(c).is_out_of_flow_positioned() {
                    return true;
                }
                // A cleared child may be pushed down by clearance, which gives this box a
                // non-zero height, so it cannot collapse through.
                ctx.styles.box_style(c).clear() == css::Clear::None
                    && is_self_collapsing(ctx, c, avail_w)
            }
            _ => true,
        }
    })
}

/// Every margin of a self-collapsing box and of its self-collapsing descendants. They all adjoin
/// one another, so they collapse into a single set.
fn self_collapse_set(ctx: &LayoutContext<'_>, node: NodeId, avail_w: f32) -> MarginSet {
    let top = BoxEdges::resolve(ctx.styles.box_style(node), avail_w).margin_top;
    MarginSet::of(top).merged(self_collapse_below(ctx, node, avail_w))
}

/// The margins that adjoin the top edge of a self-collapsing box: its own top margin and those of
/// its self-collapsing descendants. The box's top border edge sits after these (CSS 2.1 §8.3.1: a
/// self-collapsing box is placed where it would be with a non-zero bottom border).
fn self_collapse_top(ctx: &LayoutContext<'_>, node: NodeId, avail_w: f32) -> MarginSet {
    let top = BoxEdges::resolve(ctx.styles.box_style(node), avail_w).margin_top;
    let mut set = MarginSet::of(top);
    let mut items = Vec::new();
    collect_flattened_items(ctx, node, &mut items, 0);
    for item in items {
        if let FlattenedItem::Node(c) = item
            && ctx.dom.kind(c) == NodeKind::Element
            && !ctx.styles.box_style(c).is_out_of_flow_positioned()
            && is_self_collapsing(ctx, c, avail_w)
        {
            set = set.merged(self_collapse_top(ctx, c, avail_w));
        }
    }
    set
}

/// The margins of a self-collapsing box that lie below its top edge: its own bottom margin and the
/// margins of its self-collapsing descendants.
fn self_collapse_below(ctx: &LayoutContext<'_>, node: NodeId, avail_w: f32) -> MarginSet {
    let edges = BoxEdges::resolve(ctx.styles.box_style(node), avail_w);
    let mut set = MarginSet::of(edges.margin_bottom);
    let mut items = Vec::new();
    collect_flattened_items(ctx, node, &mut items, 0);
    for item in items {
        if let FlattenedItem::Node(c) = item
            && ctx.dom.kind(c) == NodeKind::Element
            && !ctx.styles.box_style(c).is_out_of_flow_positioned()
            && is_self_collapsing(ctx, c, avail_w)
        {
            set = set.merged(self_collapse_set(ctx, c, avail_w));
        }
    }
    set
}

/// Classifies one flow item for the top (`from_top`) or bottom edge walk. `saw_float` records
/// earlier floats, which make a following block-level formatting-context root clear below them.
fn classify_flow_item(
    ctx: &LayoutContext<'_>,
    item: FlattenedItem,
    from_top: bool,
    saw_float: &mut bool,
    avail_w: f32,
) -> FlowChild {
    let child = match item {
        FlattenedItem::Node(c) => c,
        FlattenedItem::PseudoBefore(_) | FlattenedItem::PseudoAfter(_) => {
            return FlowChild::Separator;
        }
    };
    match ctx.dom.kind(child) {
        NodeKind::Text => {
            return if is_collapsible_blank_text(ctx, child) {
                FlowChild::Ignored
            } else {
                FlowChild::Separator
            };
        }
        NodeKind::Element => {}
        _ => return FlowChild::Ignored,
    }
    if ctx.is_not_rendered(child) {
        return FlowChild::Ignored;
    }
    let cs = ctx.styles.box_style(child);
    if cs.is_out_of_flow_positioned() {
        return FlowChild::Ignored;
    }
    if cs.float != Float::None {
        *saw_float = true;
        return FlowChild::Ignored;
    }
    if !ctx.is_block_level(child) {
        return FlowChild::Separator;
    }
    if from_top
        && (cs.clear() != css::Clear::None
            || !matches!(
                cs.display,
                Display::Block | Display::Flex | Display::Grid | Display::Table
            )
            || (*saw_float && ctx.establishes_bfc(child)))
    {
        return FlowChild::Separator;
    }
    if is_self_collapsing(ctx, child, avail_w) {
        return FlowChild::Empty(child);
    }
    if from_top && ctx.dom.children(child).next().is_none() && cs.height.is_auto() {
        return FlowChild::Separator;
    }
    FlowChild::Block(child)
}

/// Walks the leading children of `node` for top margin collapsing.
fn top_walk(ctx: &LayoutContext<'_>, node: NodeId, avail_w: f32) -> TopWalk {
    let mut walk = TopWalk::default();
    if !top_collapse_allowed(ctx, node, avail_w) {
        return walk;
    }
    let mut items = Vec::new();
    collect_flattened_items(ctx, node, &mut items, 0);
    let mut saw_float = false;
    for item in items {
        match classify_flow_item(ctx, item, true, &mut saw_float, avail_w) {
            FlowChild::Ignored => {}
            FlowChild::Empty(c) => walk.empties.push(c),
            FlowChild::Block(c) => {
                walk.absorbed = Some(c);
                break;
            }
            FlowChild::Separator => break,
        }
    }
    walk
}

/// Top margin of `node` after collapsing with the margins of its leading in-flow descendants
/// (CSS 2.1 §8.3.1): its own top margin, the self-collapsing boxes before its first content, and
/// the top margin of that content.
fn top_margin_set(ctx: &LayoutContext<'_>, node: NodeId, avail_w: f32) -> MarginSet {
    let own = BoxEdges::resolve(ctx.styles.box_style(node), avail_w).margin_top;
    let walk = top_walk(ctx, node, avail_w);
    let mut set = MarginSet::of(own);
    for e in walk.empties {
        set = set.merged(self_collapse_set(ctx, e, avail_w));
    }
    if let Some(c) = walk.absorbed {
        set = set.merged(top_margin_set(ctx, c, avail_w));
    }
    set
}

/// Bottom margin of `node` after collapsing with the trailing margins of its in-flow descendants
/// (CSS 2.1 §8.3.1): its own bottom margin, the self-collapsing boxes after its last content, and
/// the bottom margin of that content.
fn bottom_margin_set(ctx: &LayoutContext<'_>, node: NodeId, avail_w: f32) -> MarginSet {
    let own = BoxEdges::resolve(ctx.styles.box_style(node), avail_w).margin_bottom;
    if !bottom_collapse_allowed(ctx, node, avail_w) {
        return MarginSet::of(own);
    }
    let mut items = Vec::new();
    collect_flattened_items(ctx, node, &mut items, 0);
    let mut saw_float = false;
    let mut set = MarginSet::of(own);
    for item in items.into_iter().rev() {
        match classify_flow_item(ctx, item, false, &mut saw_float, avail_w) {
            FlowChild::Ignored => {}
            FlowChild::Empty(c) => set = set.merged(self_collapse_set(ctx, c, avail_w)),
            FlowChild::Block(c) => return set.merged(bottom_margin_set(ctx, c, avail_w)),
            FlowChild::Separator => break,
        }
    }
    set
}

/// Top margin of `node` after collapsing with its first in-flow descendants' (CSS 2.1 §8.3.1).
pub(crate) fn effective_top_margin(ctx: &LayoutContext<'_>, node: NodeId, avail_w: f32) -> f32 {
    top_margin_set(ctx, node, avail_w).value()
}

fn compute_clearance_y(
    floats: &[ActiveFloat],
    clear: css::Clear,
    before_margin_y: f32,
    hypothetical_y: f32,
    can_adjoin_float: bool,
) -> f32 {
    if clear == css::Clear::None || floats.is_empty() {
        return hypothetical_y;
    }
    let mut max_float_bottom: Option<f32> = None;
    let mut has_adjoining_float = false;
    for af in floats {
        let matches_side = match clear {
            css::Clear::None => false,
            css::Clear::Left => af.side == Float::Left,
            css::Clear::Right => af.side == Float::Right,
            css::Clear::Both => af.side != Float::None,
        };
        if matches_side {
            max_float_bottom = Some(max_float_bottom.unwrap_or(f32::NEG_INFINITY).max(af.bottom));
            if can_adjoin_float
                && (af.top - before_margin_y).abs() < 0.01
                && af.bottom > af.top + 0.01
            {
                has_adjoining_float = true;
            }
        }
    }
    if let Some(mfb) = max_float_bottom {
        if has_adjoining_float {
            // CSS 2.1 §9.5.2: an adjoining float would move down with this block's
            // top margin if there were no clearance, so clearance is introduced
            // (possibly negative) to place the border edge flush with the float's bottom.
            mfb.max(before_margin_y)
        } else {
            mfb.max(hypothetical_y)
        }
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
    est_h: f32,
    min_needed: f32,
) -> (f32, f32, f32) {
    if floats.is_empty() {
        return (start_y, content_x, content_w);
    }
    let min_readable = min_needed.min(content_w);
    let mut y = start_y;
    let band_h = est_h.max(1.0);
    for _ in 0..=floats.len() {
        let mut left = content_x;
        let mut right = content_x + content_w;
        let mut next_y = f32::INFINITY;
        let mut has_overlap = false;
        let band_bottom = y + band_h;
        for af in floats {
            if af.top < band_bottom - 0.5 && af.bottom > y + 0.5 {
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
    let line_height = inh.line_height;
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
        width: mw,
        letter_spacing: 0.0,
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
