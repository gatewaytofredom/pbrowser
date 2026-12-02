//! CSS Grid Formatting Context (`GridFC`) for `display: grid | inline-grid`.
//!
//! Supports explicit `grid-template-columns` / `grid-template-rows` (`px`, `%`, `fr`, `auto`,
//! `minmax`, `min-content`, `max-content`), explicit `grid-column` / `grid-row` line & span
//! placement, auto-placement in row-major order, `column-gap` / `row-gap`, and out-of-flow
//! `position: absolute` / `fixed` children.

use std::sync::Arc;

use core_arena::{NodeId, NodeKind};
use css::properties::GridLineSpec;
use css::style::{AlignContent, AlignItems, JustifyContent};
use css::{BoxSizing, BoxStyle, Display, GridTrack, Overflow, Position, Visibility};

use crate::display_list::DrawCmd;
use crate::fc::{
    BoxEdges, DeferredFixedEntry, DeferredFixedTarget, FlattenedItem, FormattingContext,
    IntrinsicSizes, LayoutConstraints, LayoutContext, LayoutOutput, apply_opacity,
    apply_sticky_offset, apply_subtree_opacity, begin_container_clip, clamp_intrinsic_sizes,
    clamp_width, collect_flattened_items, dispatch_layout, dispatch_measure_intrinsic,
    end_container_clip, layout_abspos_child, layout_deferred_fixed_entry,
    resolve_block_horizontal, resolve_definite_content_height, resolve_final_content_height,
    sort_clipped_stacking_context, sort_display_list_by_stacking, stacking_key,
    translate_layout_range, translate_subrange,
};
use crate::pseudo::{
    is_pseudo_rendered, layout_pseudo_abspos, layout_pseudo_box, measure_pseudo_intrinsic,
    pseudo_stacking_key,
};

#[derive(Copy, Clone, Debug)]
enum GridItemKind {
    Node(NodeId),
    Pseudo { owner: NodeId, is_before: bool },
}

#[derive(Copy, Clone, Debug)]
enum GridAbsEntry {
    Node { node: NodeId, order: usize },
    Pseudo { owner: NodeId, is_before: bool, order: usize },
}

/// CSS Grid formatting context.
pub struct GridFC;

impl FormattingContext for GridFC {
    fn layout(
        &self,
        ctx: &mut LayoutContext<'_>,
        node: NodeId,
        constraints: LayoutConstraints,
    ) -> LayoutOutput {
        let style = ctx.effective_box_style(node);
        let inh = *ctx.styles.inherited(node);
        let edges = BoxEdges::resolve(&style, constraints.available_width);
        let forced_w = ctx.forced_border_width.take();
        let forced_h = ctx.forced_border_height.take();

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
            (
                constraints.x + edges.margin_left,
                (fw - edges.horizontal_pb()).max(0.0),
            )
        } else if style.display == Display::InlineGrid && style.width.is_auto() {
            let intr = self.measure_intrinsic(ctx, node);
            let avail = (constraints.available_width
                - edges.margin_left
                - edges.margin_right
                - edges.horizontal_pb())
            .max(0.0);
            let inner = (intr.max_content - edges.horizontal_pb())
                .max(0.0)
                .min(avail);
            (constraints.x + edges.margin_left, inner)
        } else {
            resolve_block_horizontal(
                &style,
                &edges,
                constraints.x,
                constraints.available_width,
            )
        };

        let border_y = constraints.y;
        let border_w = content_w + edges.horizontal_pb();
        let content_x = border_x + edges.left_inset();
        let content_y = border_y + edges.top_inset();
        let definite_content_h = if let Some(fh) = forced_h {
            Some((fh - edges.vertical_pb()).max(0.0))
        } else {
            resolve_definite_content_height(&style, &edges, constraints.available_height)
        };

        let rect_start = ctx.arena.rects.len();
        let cmd_start = ctx.arena.display_list.len();
        let box_slot = ctx.arena.rects.len();
        ctx.arena.push_box(node, [0.0; 4]);
        let child_rect_start = ctx.arena.rects.len();
        let invisible_subtree = style.opacity == 0;

        let bg_idx = if inh.visibility == Visibility::Visible
            && !invisible_subtree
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
            && !invisible_subtree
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
            && !invisible_subtree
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

        let prev_cb = ctx.containing_block;
        let prev_fixed_cb = ctx.fixed_cb;
        let establishes_cb = style.establishes_containing_block() || style.has_transform();
        if establishes_cb {
            let pad_x = border_x + edges.border[BoxStyle::LEFT];
            let pad_y = border_y + edges.border[BoxStyle::TOP];
            let pad_w =
                (border_w - edges.border[BoxStyle::LEFT] - edges.border[BoxStyle::RIGHT]).max(0.0);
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
            let pad_w =
                (border_w - edges.border[BoxStyle::LEFT] - edges.border[BoxStyle::RIGHT]).max(0.0);
            let pad_h = definite_content_h
                .map(|ch| ch + edges.padding[BoxStyle::TOP] + edges.padding[BoxStyle::BOTTOM])
                .unwrap_or(prev_cb[3]);
            ctx.scrollport = Some([pad_x, pad_y, pad_w, pad_h]);
        }

        let hoist_here = std::mem::take(&mut ctx.hoist_enabled);
        let creates_sc = ctx.enter_stacking_scope(node, &style);
        let df_start = ctx.deferred_fixed_len();

        // Partition flattened children + `::before`/`::after` into in-flow grid items and OOF entries.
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

        let mut items: Vec<(GridItemKind, usize)> = Vec::new();
        let mut abspos_entries: Vec<GridAbsEntry> = Vec::new();
        for entry in all_entries {
            let order = ctx.alloc_stack_order();
            match entry {
                FlattenedItem::PseudoBefore(owner) => {
                    if let Some(bp) = ctx.styles.before(owner)
                        && is_pseudo_rendered(bp)
                    {
                        if bp.box_style.is_out_of_flow_positioned() {
                            abspos_entries.push(GridAbsEntry::Pseudo {
                                owner,
                                is_before: true,
                                order,
                            });
                        } else {
                            items.push((
                                GridItemKind::Pseudo {
                                    owner,
                                    is_before: true,
                                },
                                order,
                            ));
                        }
                    }
                }
                FlattenedItem::PseudoAfter(owner) => {
                    if let Some(ap) = ctx.styles.after(owner)
                        && is_pseudo_rendered(ap)
                    {
                        if ap.box_style.is_out_of_flow_positioned() {
                            abspos_entries.push(GridAbsEntry::Pseudo {
                                owner,
                                is_before: false,
                                order,
                            });
                        } else {
                            items.push((
                                GridItemKind::Pseudo {
                                    owner,
                                    is_before: false,
                                },
                                order,
                            ));
                        }
                    }
                }
                FlattenedItem::Node(child) => {
                    if ctx.is_not_rendered(child) {
                        continue;
                    }
                    if ctx.dom.kind(child) == NodeKind::Text
                        && ctx.dom.text(child).trim().is_empty()
                    {
                        continue;
                    }
                    if ctx.dom.kind(child) == NodeKind::Element {
                        if ctx.styles.box_style(child).is_out_of_flow_positioned() {
                            abspos_entries.push(GridAbsEntry::Node { node: child, order });
                        } else {
                            items.push((GridItemKind::Node(child), order));
                        }
                    }
                }
            }
        }

        let container_flex = ctx.styles.flex_style(node);
        let container_align = ctx.styles.box_alignment(node);
        let grid_style = ctx.styles.grid_style(node).cloned().unwrap_or_default();
        let col_gap = grid_style.column_gap.max(0.0);
        let row_gap = grid_style.row_gap.max(0.0);

        // Build named grid-area lookup `(col_start, col_end, row_start, row_end)` from `template_areas`.
        let mut area_map: std::collections::HashMap<&str, (usize, usize, usize, usize)> =
            std::collections::HashMap::new();
        let mut areas_max_cols = 0usize;
        for (r_idx, row) in grid_style.template_areas.iter().enumerate() {
            areas_max_cols = areas_max_cols.max(row.len());
            for (c_idx, name) in row.iter().enumerate() {
                if name.starts_with('.') {
                    continue;
                }
                area_map
                    .entry(name.as_str())
                    .and_modify(|e| {
                        e.0 = e.0.min(c_idx);
                        e.1 = e.1.max(c_idx + 1);
                        e.2 = e.2.min(r_idx);
                        e.3 = e.3.max(r_idx + 1);
                    })
                    .or_insert((c_idx, c_idx + 1, r_idx, r_idx + 1));
            }
        }

        let col_tracks = if !grid_style.template_columns.is_empty() {
            grid_style.template_columns.clone()
        } else if areas_max_cols > 0 {
            vec![GridTrack::Fr(1.0); areas_max_cols]
        } else {
            vec![GridTrack::Fr(1.0)]
        };
        let num_cols = col_tracks.len().max(1);
        let explicit_num_rows = grid_style
            .template_rows
            .len()
            .max(grid_style.template_areas.len());

        struct PlacedItem {
            kind: GridItemKind,
            dom_order: usize,
            col_start: usize,
            col_end: usize,
            row_start: usize,
            row_end: usize,
        }

        let mut occupied: Vec<Vec<bool>> = Vec::new();
        let mut placed: Vec<PlacedItem> = Vec::with_capacity(items.len());
        let mut cursor_row = 0usize;
        let mut cursor_col = 0usize;

        let ensure_rows = |occ: &mut Vec<Vec<bool>>, target_rows: usize, cols: usize| {
            while occ.len() < target_rows {
                occ.push(vec![false; cols]);
            }
        };
        let rect_is_free = |occ: &[Vec<bool>], rs: usize, re: usize, cs: usize, ce: usize| -> bool {
            for r in rs..re {
                if r >= occ.len() {
                    continue;
                }
                if occ[r][cs..ce].iter().any(|&used| used) {
                    return false;
                }
            }
            true
        };

        struct PendingGridSpec {
            kind: GridItemKind,
            dom_order: usize,
            named_area: Option<(usize, usize, usize, usize)>,
            col_spec: GridAxisSpec,
            row_spec: GridAxisSpec,
        }
        let specs: Vec<PendingGridSpec> = items
            .iter()
            .map(|&(item_kind, dom_order)| {
                let cg = match item_kind {
                    GridItemKind::Node(n) => ctx.styles.grid_style(n),
                    GridItemKind::Pseudo { .. } => None,
                };
                let named_area = cg
                    .and_then(|g| g.area.as_deref())
                    .and_then(|name| area_map.get(name).copied())
                    .map(|(cs, ce, rs, re)| {
                        let cs = cs.min(num_cols.saturating_sub(1));
                        let ce = ce.clamp(cs + 1, num_cols);
                        (cs, ce, rs, re)
                    });
                let col_spec = cg
                    .map(|g| {
                        resolve_grid_axis_with_names(
                            &g.column_start_spec,
                            &g.column_end_spec,
                            g.column_start,
                            g.column_end,
                            &grid_style.col_line_names,
                            &area_map,
                            true,
                            num_cols,
                        )
                    })
                    .unwrap_or(GridAxisSpec::Span(1));
                let row_spec = cg
                    .map(|g| {
                        resolve_grid_axis_with_names(
                            &g.row_start_spec,
                            &g.row_end_spec,
                            g.row_start,
                            g.row_end,
                            &grid_style.row_line_names,
                            &area_map,
                            false,
                            explicit_num_rows,
                        )
                    })
                    .unwrap_or(GridAxisSpec::Span(1));
                // If `grid-area: <ident>` did not match `template_areas`, also try `<ident>-start`/`<ident>-end`
                // named grid lines when explicit `column_*`/`row_*` specs were not provided.
                let (col_spec, row_spec) = if named_area.is_none()
                    && let Some(area_name) = cg.and_then(|g| g.area.as_deref())
                {
                    let c = if matches!(col_spec, GridAxisSpec::Span(1))
                        && cg.is_some_and(|g| {
                            g.column_start_spec == GridLineSpec::Auto
                                && g.column_end_spec == GridLineSpec::Auto
                                && g.column_start.is_none()
                                && g.column_end.is_none()
                        })
                    {
                        let s = GridLineSpec::Named(Arc::from(area_name));
                        resolve_grid_axis_with_names(
                            &s,
                            &s,
                            None,
                            None,
                            &grid_style.col_line_names,
                            &area_map,
                            true,
                            num_cols,
                        )
                    } else {
                        col_spec
                    };
                    let r = if matches!(row_spec, GridAxisSpec::Span(1))
                        && cg.is_some_and(|g| {
                            g.row_start_spec == GridLineSpec::Auto
                                && g.row_end_spec == GridLineSpec::Auto
                                && g.row_start.is_none()
                                && g.row_end.is_none()
                        })
                    {
                        let s = GridLineSpec::Named(Arc::from(area_name));
                        resolve_grid_axis_with_names(
                            &s,
                            &s,
                            None,
                            None,
                            &grid_style.row_line_names,
                            &area_map,
                            false,
                            explicit_num_rows,
                        )
                    } else {
                        row_spec
                    };
                    (c, r)
                } else {
                    (col_spec, row_spec)
                };
                PendingGridSpec {
                    kind: item_kind,
                    dom_order,
                    named_area,
                    col_spec,
                    row_spec,
                }
            })
            .collect();

        // Pass 1: Place items with a definite grid position (`named_area` or both axes explicit).
        let mut is_placed = vec![false; specs.len()];
        for (si, sp) in specs.iter().enumerate() {
            let coords = if let Some(area_rect) = sp.named_area {
                Some(area_rect)
            } else if let (GridAxisSpec::Explicit(cs, ce), GridAxisSpec::Explicit(rs, re)) =
                (sp.col_spec, sp.row_spec)
            {
                Some((cs, ce, rs, re))
            } else {
                None
            };
            if let Some((cs, ce, rs, re)) = coords {
                ensure_rows(&mut occupied, re, num_cols);
                for row in occupied.iter_mut().take(re).skip(rs) {
                    for cell in row.iter_mut().take(ce).skip(cs) {
                        *cell = true;
                    }
                }
                placed.push(PlacedItem {
                    kind: sp.kind,
                    dom_order: sp.dom_order,
                    col_start: cs,
                    col_end: ce,
                    row_start: rs,
                    row_end: re,
                });
                is_placed[si] = true;
            }
        }

        // Pass 2: Place items with an explicit row and auto column.
        for (si, sp) in specs.iter().enumerate() {
            if is_placed[si] {
                continue;
            }
            if let (GridAxisSpec::Span(c_span), GridAxisSpec::Explicit(rs, re)) =
                (sp.col_spec, sp.row_spec)
            {
                let c_span = c_span.clamp(1, num_cols);
                let mut r = rs;
                let r_span = (re - rs).max(1);
                let (cs, ce, rs, re) = loop {
                    ensure_rows(&mut occupied, r + r_span, num_cols);
                    let mut found_c = None;
                    for c in 0..=num_cols.saturating_sub(c_span) {
                        if rect_is_free(&occupied, r, r + r_span, c, c + c_span) {
                            found_c = Some(c);
                            break;
                        }
                    }
                    if let Some(c) = found_c {
                        break (c, c + c_span, r, r + r_span);
                    }
                    r += 1;
                };
                ensure_rows(&mut occupied, re, num_cols);
                for row in occupied.iter_mut().take(re).skip(rs) {
                    for cell in row.iter_mut().take(ce).skip(cs) {
                        *cell = true;
                    }
                }
                placed.push(PlacedItem {
                    kind: sp.kind,
                    dom_order: sp.dom_order,
                    col_start: cs,
                    col_end: ce,
                    row_start: rs,
                    row_end: re,
                });
                is_placed[si] = true;
            }
        }

        // Pass 3: Place remaining auto-row / auto-placed items in DOM order.
        for (si, sp) in specs.iter().enumerate() {
            if is_placed[si] {
                continue;
            }
            let (cs, ce, rs, re) = match (sp.col_spec, sp.row_spec) {
                (GridAxisSpec::Explicit(cs, ce), GridAxisSpec::Span(r_span)) => {
                    let r_span = r_span.max(1);
                    let mut r = 0usize;
                    loop {
                        ensure_rows(&mut occupied, r + r_span, num_cols);
                        if rect_is_free(&occupied, r, r + r_span, cs, ce) {
                            break (cs, ce, r, r + r_span);
                        }
                        r += 1;
                    }
                }
                (GridAxisSpec::Span(c_span), GridAxisSpec::Span(r_span)) => {
                    let c_span = c_span.clamp(1, num_cols);
                    let r_span = r_span.max(1);
                    loop {
                        ensure_rows(&mut occupied, cursor_row + r_span, num_cols);
                        if cursor_col + c_span <= num_cols
                            && rect_is_free(
                                &occupied,
                                cursor_row,
                                cursor_row + r_span,
                                cursor_col,
                                cursor_col + c_span,
                            )
                        {
                            let cs = cursor_col;
                            let rs = cursor_row;
                            cursor_col += c_span;
                            if cursor_col >= num_cols {
                                cursor_col = 0;
                                cursor_row += 1;
                            }
                            break (cs, cs + c_span, rs, rs + r_span);
                        }
                        cursor_col += 1;
                        if cursor_col + c_span > num_cols {
                            cursor_col = 0;
                            cursor_row += 1;
                        }
                    }
                }
                _ => unreachable!(),
            };
            ensure_rows(&mut occupied, re, num_cols);
            for row in occupied.iter_mut().take(re).skip(rs) {
                for cell in row.iter_mut().take(ce).skip(cs) {
                    *cell = true;
                }
            }
            placed.push(PlacedItem {
                kind: sp.kind,
                dom_order: sp.dom_order,
                col_start: cs,
                col_end: ce,
                row_start: rs,
                row_end: re,
            });
        }
        placed.sort_by_key(|p| p.dom_order);

        let placed_col_items: Vec<(usize, usize, GridItemKind)> = placed
            .iter()
            .map(|p| (p.col_start, p.col_end, p.kind))
            .collect();
        let col_widths =
            resolve_track_sizes(ctx, &col_tracks, &placed_col_items, content_w, col_gap);

        let total_cols_w: f32 = col_widths.iter().sum::<f32>()
            + col_gap * num_cols.saturating_sub(1) as f32;
        let rem_col_w = (content_w - total_cols_w).max(0.0);
        let (jc_init, jc_between) =
            grid_justify_offsets(container_flex.justify_content, rem_col_w, num_cols);

        let mut col_offsets = Vec::with_capacity(num_cols);
        let mut cx = content_x + jc_init;
        for (ci, &w) in col_widths.iter().enumerate() {
            if ci > 0 {
                cx += jc_between;
            }
            col_offsets.push(cx);
            cx += w + col_gap;
        }

        let num_rows = occupied.len().max(grid_style.template_rows.len());
        let saved_floats = std::mem::take(&mut ctx.active_floats);

        // Initialize explicit `template_rows` heights (including `%` and `fr` when `definite_content_h` is known).
        let mut row_heights = vec![0.0f32; num_rows];
        if let Some(dh) = definite_content_h {
            let total_row_gaps = row_gap * num_rows.saturating_sub(1) as f32;
            let row_avail = (dh - total_row_gaps).max(0.0);
            let mut fixed_row_used = 0.0f32;
            let mut fr_row_tracks: Vec<(usize, f32, f32)> = Vec::new();
            for (r, track) in grid_style.template_rows.iter().enumerate() {
                if r >= num_rows {
                    break;
                }
                match *track {
                    GridTrack::Px(px) => {
                        row_heights[r] = px.max(0.0);
                        fixed_row_used += row_heights[r];
                    }
                    GridTrack::Percent(pct) => {
                        row_heights[r] = (row_avail * pct / 100.0).max(0.0);
                        fixed_row_used += row_heights[r];
                    }
                    GridTrack::MinMax(min_px, max_px) => {
                        let min_b = min_px.max(0.0);
                        row_heights[r] = min_b;
                        if max_px.is_finite() {
                            fixed_row_used += min_b;
                        } else {
                            fr_row_tracks.push((r, min_b, 1.0));
                        }
                    }
                    GridTrack::Fr(fr) => {
                        fr_row_tracks.push((r, 0.0, fr.max(0.0)));
                    }
                    _ => {}
                }
            }
            distribute_fr_tracks(
                &mut row_heights,
                &fr_row_tracks,
                (row_avail - fixed_row_used).max(0.0),
            );
        } else {
            for (r, track) in grid_style.template_rows.iter().enumerate() {
                if r < num_rows {
                    match *track {
                        GridTrack::Px(px) => row_heights[r] = px.max(0.0),
                        GridTrack::MinMax(min_px, _) => row_heights[r] = min_px.max(0.0),
                        _ => {}
                    }
                }
            }
        }

        struct LaidGridItem {
            row_start: usize,
            row_end: usize,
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
            m_top_auto: bool,
            m_bottom_auto: bool,
            auto_height: bool,
            eff_align: AlignItems,
            item_outer_h: f32,
        }

        let mut laid_items: Vec<LaidGridItem> = Vec::with_capacity(placed.len());
        let mut row_y = content_y;
        let mut max_bottom = content_y;
        let children_cmd_start = ctx.arena.display_list.len();
        let mut paint_slices: Vec<(usize, usize, i8, i32, usize)> = Vec::new();
        let mut dom_order = 0usize;

        let mut row_spans: Vec<(usize, usize, usize, usize)> = Vec::with_capacity(num_rows);

        for r in 0..num_rows {
            let row_rect_start = ctx.arena.rects.len();
            let row_cmd_start = ctx.arena.display_list.len();
            let mut this_row_h = row_heights[r];

            for item in placed.iter().filter(|p| p.row_start == r) {
                let cell_x = col_offsets[item.col_start];
                let span_w: f32 = (col_offsets[item.col_end - 1] + col_widths[item.col_end - 1])
                    - col_offsets[item.col_start];

                let (child_style, item_align) = match item.kind {
                    GridItemKind::Node(n) => {
                        (*ctx.styles.box_style(n), ctx.styles.box_alignment(n))
                    }
                    GridItemKind::Pseudo { owner, is_before } => {
                        let p = if is_before {
                            ctx.styles.before(owner)
                        } else {
                            ctx.styles.after(owner)
                        };
                        match p {
                            Some(ps) => (ps.box_style, ps.box_alignment.unwrap_or_default()),
                            None => continue,
                        }
                    }
                };

                let child_edges = BoxEdges::resolve(&child_style, span_w);
                let child_avail =
                    (span_w - child_edges.margin_left - child_edges.margin_right).max(0.0);

                let eff_justify = item_align
                    .justify_self
                    .resolve(container_align.justify_items.to_align_items());
                let eff_align = item_align.align_self.resolve(container_flex.align_items);
                let has_h_auto_margin = child_edges.margin_left_auto || child_edges.margin_right_auto;

                let is_replaced = match item.kind {
                    GridItemKind::Node(n) => {
                        ctx.dom.kind(n) == NodeKind::Element
                            && (matches!(
                                ctx.dom.tag(n),
                                core_arena::TagId::Img
                                    | core_arena::TagId::Svg
                                    | core_arena::TagId::Input
                                    | core_arena::TagId::Textarea
                                    | core_arena::TagId::Select
                            ) || crate::controls::is_renderable_image_object(ctx, n))
                    }
                    GridItemKind::Pseudo { .. } => false,
                };

                let mut set_forced_w = false;
                if child_style.width.is_auto() && !is_replaced {
                    if eff_justify == AlignItems::Stretch && !has_h_auto_margin {
                        ctx.forced_border_width = Some(child_avail);
                    } else {
                        let intr = measure_grid_item_intrinsic(ctx, item.kind);
                        let raw_bw = (intr.max_content
                            - child_edges.margin_left
                            - child_edges.margin_right)
                            .max(0.0);
                        let min_bw = (intr.min_content
                            - child_edges.margin_left
                            - child_edges.margin_right)
                            .max(0.0);
                        let shrink_bw = raw_bw.min(child_avail).max(min_bw.min(child_avail));
                        let cw = clamp_width(
                            (shrink_bw - child_edges.horizontal_pb()).max(0.0),
                            &child_style,
                            &child_edges,
                            span_w,
                        );
                        ctx.forced_border_width = Some(cw + child_edges.horizontal_pb());
                    }
                    set_forced_w = true;
                }

                let item_rect_start = ctx.arena.rects.len();
                let c_cmd_start = ctx.arena.display_list.len();

                let (box_slot, out, layer, z) = match item.kind {
                    GridItemKind::Node(n) => {
                        let slot = ctx.arena.rects.len();
                        ctx.arena.rects.push([0.0; 4]);
                        ctx.arena.node_ids.push(n);
                        let (layer, z) = stacking_key(ctx, n, true);
                        ctx.force_stacking_context = ctx.styles.z_index(n).is_some();
                        let out = dispatch_layout(
                            ctx,
                            n,
                            LayoutConstraints {
                                x: cell_x,
                                y: row_y + child_edges.margin_top,
                                available_width: span_w.max(0.0),
                                available_height: None,
                            },
                        );
                        ctx.arena.rects[slot] = out.border_box;
                        (Some(slot), out, layer, z)
                    }
                    GridItemKind::Pseudo { owner, is_before } => {
                        let pseudo = if is_before {
                            ctx.styles.before(owner).cloned().unwrap()
                        } else {
                            ctx.styles.after(owner).cloned().unwrap()
                        };
                        let (layer, z) = pseudo_stacking_key(&pseudo, true);
                        let out = layout_pseudo_box(
                            ctx,
                            &pseudo,
                            LayoutConstraints {
                                x: cell_x,
                                y: row_y + child_edges.margin_top,
                                available_width: span_w.max(0.0),
                                available_height: None,
                            },
                        );
                        (None, out, layer, z)
                    }
                };
                let item_rect_end = ctx.arena.rects.len();
                let c_cmd_end = ctx.arena.display_list.len();

                // Horizontal `justify-self` / `justify-items` / auto-margin offset when item doesn't fill `child_avail`.
                let mut applied_dx = 0.0f32;
                let extra_h = (child_avail - out.border_box[2]).max(0.0);
                if extra_h > 0.01 && (set_forced_w || !child_style.width.is_auto() || is_replaced || eff_justify != AlignItems::Stretch || has_h_auto_margin) {
                    let dx = if child_edges.margin_left_auto && child_edges.margin_right_auto {
                        if set_forced_w { extra_h * 0.5 } else { 0.0 }
                    } else if child_edges.margin_left_auto {
                        if set_forced_w { extra_h } else { 0.0 }
                    } else if child_edges.margin_right_auto {
                        0.0
                    } else {
                        match eff_justify {
                            AlignItems::Center => extra_h * 0.5,
                            AlignItems::FlexEnd => extra_h,
                            _ => 0.0,
                        }
                    };
                    if dx.abs() > 0.01 {
                        translate_subrange(
                            &mut ctx.arena,
                            item_rect_start..item_rect_end,
                            c_cmd_start..c_cmd_end,
                            dx,
                            0.0,
                        );
                        applied_dx = dx;
                    }
                }

                if c_cmd_end > c_cmd_start {
                    paint_slices.push((c_cmd_start, c_cmd_end, layer, z, item.dom_order));
                }
                let _ = dom_order;
                dom_order += 1;

                let (item_has_clip, item_has_outline) = match item.kind {
                    GridItemKind::Node(n) => {
                        (ctx.should_clip(n), ctx.styles.outline(n).is_visible())
                    }
                    GridItemKind::Pseudo { .. } => {
                        let hc = child_style.is_clipped_sr_only()
                            || matches!(
                                child_style.overflow,
                                Overflow::Hidden | Overflow::Scroll | Overflow::Auto
                            )
                            || matches!(
                                child_style.overflow_x(),
                                Overflow::Hidden | Overflow::Scroll | Overflow::Auto
                            )
                            || matches!(
                                child_style.overflow_y(),
                                Overflow::Hidden | Overflow::Scroll | Overflow::Auto
                            );
                        (hc, false)
                    }
                };
                let item_v_border =
                    child_edges.border[BoxStyle::TOP] + child_edges.border[BoxStyle::BOTTOM];

                let item_outer_h =
                    out.border_box[3] + child_edges.margin_top + child_edges.margin_bottom;
                if item.row_end == r + 1 {
                    this_row_h = this_row_h.max(item_outer_h);
                }
                max_bottom = max_bottom
                    .max(out.border_box[1] + out.border_box[3] + child_edges.margin_bottom);

                laid_items.push(LaidGridItem {
                    row_start: item.row_start,
                    row_end: item.row_end,
                    rect_start: item_rect_start,
                    rect_end: item_rect_end,
                    cmd_start: c_cmd_start,
                    cmd_end: c_cmd_end,
                    box_slot,
                    border_box: [
                        out.border_box[0] + applied_dx,
                        out.border_box[1],
                        out.border_box[2],
                        out.border_box[3],
                    ],
                    border_h: out.border_box[3],
                    v_border: item_v_border,
                    has_clip: item_has_clip,
                    has_outline: item_has_outline,
                    m_top: child_edges.margin_top,
                    m_bottom: child_edges.margin_bottom,
                    m_top_auto: child_style.margin_top().is_auto(),
                    m_bottom_auto: child_style.margin_bottom().is_auto(),
                    auto_height: child_style.height.is_auto(),
                    eff_align,
                    item_outer_h,
                });
            }

            // Expand the final spanned row `r` to accommodate any row-spanning items ending here.
            for li in laid_items.iter().filter(|li| li.row_end == r + 1 && li.row_start < r) {
                let prior_h: f32 = row_heights[li.row_start..r].iter().sum::<f32>()
                    + row_gap * (r - li.row_start) as f32;
                let spanned_h = prior_h + this_row_h;
                if li.item_outer_h > spanned_h {
                    this_row_h += li.item_outer_h - spanned_h;
                }
            }

            row_heights[r] = this_row_h;
            row_y += this_row_h;
            if r + 1 < num_rows {
                row_y += row_gap;
            }
            row_spans.push((
                row_rect_start,
                ctx.arena.rects.len(),
                row_cmd_start,
                ctx.arena.display_list.len(),
            ));
        }

        // Post-pass: apply vertical `align-self` / `align-items` / vertical auto margins within finalized row heights.
        for li in &laid_items {
            let cell_h: f32 = row_heights[li.row_start..li.row_end].iter().sum::<f32>()
                + row_gap * li.row_end.saturating_sub(li.row_start + 1) as f32;
            let outer_h = li.m_top + li.border_h + li.m_bottom;
            let extra_v = (cell_h - outer_h).max(0.0);
            if extra_v <= 0.01 {
                continue;
            }
            if li.m_top_auto && li.m_bottom_auto {
                translate_subrange(
                    &mut ctx.arena,
                    li.rect_start..li.rect_end,
                    li.cmd_start..li.cmd_end,
                    0.0,
                    extra_v * 0.5,
                );
                continue;
            } else if li.m_top_auto {
                translate_subrange(
                    &mut ctx.arena,
                    li.rect_start..li.rect_end,
                    li.cmd_start..li.cmd_end,
                    0.0,
                    extra_v,
                );
                continue;
            } else if li.m_bottom_auto {
                continue;
            }

            match li.eff_align {
                AlignItems::Center => {
                    translate_subrange(
                        &mut ctx.arena,
                        li.rect_start..li.rect_end,
                        li.cmd_start..li.cmd_end,
                        0.0,
                        extra_v * 0.5,
                    );
                }
                AlignItems::FlexEnd => {
                    translate_subrange(
                        &mut ctx.arena,
                        li.rect_start..li.rect_end,
                        li.cmd_start..li.cmd_end,
                        0.0,
                        extra_v,
                    );
                }
                AlignItems::Stretch if li.auto_height => {
                    let stretched_h = (cell_h - li.m_top - li.m_bottom).max(li.border_h);
                    let orig_pad_h = (li.border_h - li.v_border).max(0.0);
                    let stretched_pad_h = (stretched_h - li.v_border).max(0.0);
                    if let Some(slot) = li.box_slot {
                        ctx.arena.rects[slot][3] = stretched_h;
                        let nid = ctx.arena.node_ids[slot];
                        if nid.index() < ctx.arena.node_rects.len() {
                            ctx.arena.node_rects[nid.index()][3] = stretched_h;
                        }
                    }
                    let mut in_outer_header = true;
                    for cmd in &mut ctx.arena.display_list[li.cmd_start..li.cmd_end] {
                        match cmd {
                            DrawCmd::FillRect { rect, .. }
                            | DrawCmd::BackgroundImage { rect, .. }
                            | DrawCmd::BorderRect { rect, .. }
                                if in_outer_header && (rect[3] - li.border_h).abs() < 0.5 =>
                            {
                                rect[3] = stretched_h;
                            }
                            DrawCmd::PushClip { rect }
                            | DrawCmd::PushRoundedClip { rect, .. }
                                if in_outer_header
                                    && li.has_clip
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
                    if li.has_outline {
                        for cmd in ctx.arena.display_list[li.cmd_start..li.cmd_end]
                            .iter_mut()
                            .rev()
                        {
                            if let DrawCmd::OutlineRect { rect, .. } = cmd
                                && (rect[0] - li.border_box[0]).abs() < 0.5
                                && (rect[1] - li.border_box[1]).abs() < 0.5
                                && (rect[2] - li.border_box[2]).abs() < 0.5
                                && (rect[3] - li.border_h).abs() < 0.5
                            {
                                rect[3] = stretched_h;
                                break;
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        // Apply `align-content` vertically when definite height exceeds total row heights.
        let total_rows_h: f32 =
            row_heights.iter().sum::<f32>() + row_gap * num_rows.saturating_sub(1) as f32;
        if let Some(dh) = definite_content_h
            && dh > total_rows_h + 0.01
            && !row_spans.is_empty()
        {
            let rem_v = (dh - total_rows_h).max(0.0);
            let (init_y, between_y) =
                grid_align_content_offsets(container_align.align_content, rem_v, row_spans.len());
            for (ri, &(rs, re, cs, ce)) in row_spans.iter().enumerate() {
                let dy = init_y + between_y * ri as f32;
                if dy.abs() > 0.01 {
                    translate_subrange(&mut ctx.arena, rs..re, cs..ce, 0.0, dy);
                }
            }
        }

        ctx.active_floats = saved_floats;

        let auto_content_h = (row_y - content_y).max(max_bottom - content_y).max(0.0);
        let content_h = if let Some(fh) = forced_h {
            (fh - edges.vertical_pb()).max(0.0)
        } else {
            resolve_final_content_height(
                auto_content_h,
                &style,
                &edges,
                constraints.available_height,
            )
        };
        let border_h = content_h + edges.vertical_pb();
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

        let mut contained_abs: Vec<GridAbsEntry> = Vec::new();
        let mut escaping_abs: Vec<GridAbsEntry> = Vec::new();
        let mut deferred_fixed_local: Vec<DeferredFixedEntry> = Vec::new();
        for entry in abspos_entries {
            let is_fixed = match entry {
                GridAbsEntry::Node { node: n, .. } => {
                    ctx.styles.box_style(n).position == Position::Fixed
                }
                GridAbsEntry::Pseudo {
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
                    GridAbsEntry::Node { node: n, order } => {
                        let (layer, z_index) = stacking_key(ctx, n, false);
                        deferred_fixed_local.push(DeferredFixedEntry {
                            target: DeferredFixedTarget::Node(n),
                            static_pos: (content_x, content_y),
                            layer,
                            z_index,
                            order,
                        });
                    }
                    GridAbsEntry::Pseudo {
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
                           entry: GridAbsEntry,
                           container_cb: [f32; 4],
                           fixed_cb_override: Option<[f32; 4]>,
                           static_pos: (f32, f32),
                           slices: &mut Vec<(usize, usize, i8, i32, usize)>| {
            match entry {
                GridAbsEntry::Node {
                    node: abs_child,
                    order,
                } => {
                    let is_fixed = ctx.styles.box_style(abs_child).position == Position::Fixed;
                    let cb = if is_fixed {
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
                GridAbsEntry::Pseudo {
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
        ctx.arena.rects[box_slot] = border_box;
        let clip_info = clip_state.map(|state| end_container_clip(ctx, state, &edges, border_box));

        ctx.containing_block = prev_cb;
        ctx.scrollport = prev_scrollport;
        ctx.fixed_cb = prev_fixed_cb;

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

        if invisible_subtree {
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
        if let Some(w) = style.width.to_px_raw() {
            let cw = match style.box_sizing {
                BoxSizing::ContentBox => w,
                BoxSizing::BorderBox => (w - edges.horizontal_pb()).max(0.0),
            };
            let clamped = clamp_intrinsic_sizes(cw, cw, style, &edges);
            let m = edges.horizontal_pb() + edges.margin_left + edges.margin_right;
            return IntrinsicSizes {
                min_content: (clamped.min_content + m).max(0.0),
                max_content: (clamped.max_content + m).max(0.0),
            };
        }

        let grid_style = ctx.styles.grid_style(node);
        let col_gap = grid_style.map(|g| g.column_gap.max(0.0)).unwrap_or(0.0);
        let cols = grid_style
            .map(|g| g.template_columns.len())
            .filter(|&n| n > 0)
            .unwrap_or(1);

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

        let mut col_min = vec![0.0f32; cols];
        let mut col_max = vec![0.0f32; cols];
        if let Some(gs) = grid_style {
            for (c, track) in gs.template_columns.iter().enumerate().take(cols) {
                match *track {
                    GridTrack::Px(px) => {
                        let w = px.max(0.0);
                        col_min[c] = w;
                        col_max[c] = w;
                    }
                    GridTrack::MinMax(min_px, _) => {
                        let min_w = min_px.max(0.0);
                        col_min[c] = col_min[c].max(min_w);
                        col_max[c] = col_max[c].max(min_w);
                    }
                    _ => {}
                }
            }
        }
        let mut idx = 0usize;
        for entry in all_entries {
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
                    if ctx.is_not_rendered(child) || ctx.dom.kind(child) != NodeKind::Element {
                        continue;
                    }
                    if ctx.styles.box_style(child).is_out_of_flow_positioned() {
                        continue;
                    }
                    dispatch_measure_intrinsic(ctx, child)
                }
            };
            let c = idx % cols;
            let track = grid_style.and_then(|gs| gs.template_columns.get(c)).copied();
            if !matches!(track, Some(GridTrack::Px(_))) {
                col_min[c] = col_min[c].max(intr.min_content);
                col_max[c] = col_max[c].max(intr.max_content);
                if let Some(GridTrack::MinMax(min_px, max_px)) = track
                    && max_px.is_finite()
                {
                    col_max[c] = col_max[c].min(max_px.max(min_px.max(0.0)));
                }
            }
            idx += 1;
        }

        let gaps = col_gap * cols.saturating_sub(1) as f32;
        let clamped = clamp_intrinsic_sizes(
            col_min.iter().sum::<f32>() + gaps,
            col_max.iter().sum::<f32>() + gaps,
            style,
            &edges,
        );
        let pb_m = edges.horizontal_pb() + edges.margin_left + edges.margin_right;
        IntrinsicSizes {
            min_content: (clamped.min_content + pb_m).max(0.0),
            max_content: (clamped.max_content + pb_m).max(0.0),
        }
    }
}

#[inline]
fn measure_grid_item_intrinsic(ctx: &LayoutContext<'_>, kind: GridItemKind) -> IntrinsicSizes {
    match kind {
        GridItemKind::Node(n) => dispatch_measure_intrinsic(ctx, n),
        GridItemKind::Pseudo { owner, is_before } => {
            let p = if is_before {
                ctx.styles.before(owner)
            } else {
                ctx.styles.after(owner)
            };
            p.map(|ps| measure_pseudo_intrinsic(ctx, ps))
                .unwrap_or_default()
        }
    }
}

#[inline]
fn grid_justify_offsets(justify: JustifyContent, remaining: f32, count: usize) -> (f32, f32) {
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

#[inline]
fn grid_align_content_offsets(align: AlignContent, remaining: f32, count: usize) -> (f32, f32) {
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

fn distribute_fr_tracks(widths: &mut [f32], fr_tracks: &[(usize, f32, f32)], avail_for_fr: f32) {
    if fr_tracks.is_empty() {
        return;
    }
    let mut frozen = vec![false; fr_tracks.len()];
    for &(idx, min_b, _) in fr_tracks {
        widths[idx] = min_b;
    }
    for _ in 0..=fr_tracks.len() {
        let mut used_frozen = 0.0f32;
        let mut active_fr = 0.0f32;
        for (fi, &(idx, _, fr_w)) in fr_tracks.iter().enumerate() {
            if frozen[fi] {
                used_frozen += widths[idx];
            } else {
                active_fr += fr_w;
            }
        }
        if active_fr <= 0.0 {
            break;
        }
        let rem = (avail_for_fr - used_frozen).max(0.0);
        let per_fr = rem / active_fr;
        let mut froze_any = false;
        for (fi, &(idx, min_b, fr_w)) in fr_tracks.iter().enumerate() {
            if !frozen[fi] && per_fr * fr_w < min_b - 0.001 {
                widths[idx] = min_b;
                frozen[fi] = true;
                froze_any = true;
            }
        }
        if !froze_any {
            for (fi, &(idx, min_b, fr_w)) in fr_tracks.iter().enumerate() {
                if !frozen[fi] {
                    widths[idx] = (per_fr * fr_w).max(min_b);
                }
            }
            break;
        }
    }
}

fn resolve_track_sizes(
    ctx: &LayoutContext<'_>,
    tracks: &[GridTrack],
    placed_cols: &[(usize, usize, GridItemKind)],
    available: f32,
    gap: f32,
) -> Vec<f32> {
    let n = tracks.len().max(1);
    let total_gap = gap * n.saturating_sub(1) as f32;
    let avail = (available - total_gap).max(0.0);

    let mut widths = vec![0.0f32; n];
    let mut non_fr_used = 0.0f32;
    let mut inf_minmax_min_reserved = 0.0f32;
    let mut fr_tracks: Vec<(usize, f32, f32)> = Vec::new();
    let mut auto_indices: Vec<usize> = Vec::new();
    let mut finite_minmax_indices: Vec<(usize, f32, f32)> = Vec::new();

    for (i, track) in tracks.iter().enumerate() {
        match *track {
            GridTrack::Px(px) => {
                widths[i] = px.max(0.0);
                non_fr_used += widths[i];
            }
            GridTrack::Percent(pct) => {
                widths[i] = (avail * pct / 100.0).max(0.0);
                non_fr_used += widths[i];
            }
            GridTrack::Fr(fr) => {
                fr_tracks.push((i, 0.0, fr.max(0.0)));
            }
            GridTrack::MinMax(min_px, max_px) => {
                let min_b = min_px.max(0.0);
                widths[i] = min_b;
                if max_px.is_finite() {
                    non_fr_used += min_b;
                    finite_minmax_indices.push((i, min_b, max_px.max(min_b)));
                } else {
                    inf_minmax_min_reserved += min_b;
                    fr_tracks.push((i, min_b, 1.0));
                }
            }
            GridTrack::MinContent | GridTrack::MaxContent | GridTrack::Auto => {
                auto_indices.push(i);
            }
        }
    }

    // Measure intrinsic widths for `auto` / `min-content` / `max-content` tracks:
    // Pass 1: non-spanning items.
    if !auto_indices.is_empty() {
        for &(col_start, col_end, kind) in placed_cols {
            if col_end == col_start + 1 && auto_indices.contains(&col_start) {
                let intr = measure_grid_item_intrinsic(ctx, kind);
                let target = match tracks[col_start] {
                    GridTrack::MinContent => intr.min_content,
                    _ => intr.max_content,
                };
                widths[col_start] = widths[col_start].max(target);
            }
        }
        // Pass 2: spanning items distribute deficit across spanned auto tracks
        // (skipped whenever the span crosses any flexible `fr` track so `fr` takes remaining space).
        for &(col_start, col_end, kind) in placed_cols {
            if col_end <= col_start + 1 {
                continue;
            }
            if (col_start..col_end.min(tracks.len())).any(|c| {
                matches!(tracks[c], GridTrack::Fr(_))
                    || matches!(tracks[c], GridTrack::MinMax(_, max_px) if !max_px.is_finite())
            }) {
                continue;
            }
            let spanned_auto: Vec<usize> = (col_start..col_end)
                .filter(|c| auto_indices.contains(c))
                .collect();
            if spanned_auto.is_empty() {
                continue;
            }
            let intr = measure_grid_item_intrinsic(ctx, kind);
            let all_min = spanned_auto
                .iter()
                .all(|&c| matches!(tracks[c], GridTrack::MinContent));
            let target = if all_min {
                intr.min_content
            } else {
                intr.max_content
            };
            let cur_span: f32 = widths[col_start..col_end].iter().sum::<f32>()
                + gap * (col_end - col_start).saturating_sub(1) as f32;
            if target > cur_span {
                let extra = (target - cur_span) / spanned_auto.len() as f32;
                for c in spanned_auto {
                    widths[c] += extra;
                }
            }
        }
        let remaining_before_auto = (avail - non_fr_used - inf_minmax_min_reserved).max(0.0);
        let auto_sum: f32 = auto_indices.iter().map(|&i| widths[i]).sum();
        if auto_sum > remaining_before_auto && auto_sum > 0.0 {
            let scale = remaining_before_auto / auto_sum;
            for &i in &auto_indices {
                widths[i] *= scale;
            }
        }
        non_fr_used += auto_indices.iter().map(|&i| widths[i]).sum::<f32>();
    }

    // Expand finite `MinMax(min, max)` tracks up to `max` BEFORE distributing `fr` space.
    if !finite_minmax_indices.is_empty() {
        let rem_for_mm = (avail - non_fr_used - inf_minmax_min_reserved).max(0.0);
        let total_headroom: f32 = finite_minmax_indices
            .iter()
            .map(|&(i, _, max_px)| (max_px - widths[i]).max(0.0))
            .sum();
        if rem_for_mm > 0.0 && total_headroom > 0.0 {
            let ratio = (rem_for_mm / total_headroom).min(1.0);
            for &(i, _, max_px) in &finite_minmax_indices {
                let add = (max_px - widths[i]).max(0.0) * ratio;
                widths[i] += add;
                non_fr_used += add;
            }
        }
    }

    // Distribute remaining space across `fr` tracks and infinite `MinMax(min, 1fr)` tracks
    // using an iterative freeze-and-redistribute loop.
    let avail_for_fr = (avail - non_fr_used).max(0.0);
    distribute_fr_tracks(&mut widths, &fr_tracks, avail_for_fr);

    widths
}

#[derive(Copy, Clone, Debug)]
enum GridAxisSpec {
    Explicit(usize, usize),
    Span(usize),
}

fn resolve_named_line(
    name: &str,
    is_end: bool,
    line_names: &[(Arc<str>, u16)],
    area_map: &std::collections::HashMap<&str, (usize, usize, usize, usize)>,
    is_col: bool,
) -> Option<i16> {
    if let Some((_, line)) = line_names.iter().find(|(n, _)| n.as_ref() == name) {
        return Some((*line).min(i16::MAX as u16) as i16);
    }
    if let Some(base) = name.strip_suffix("-start")
        && let Some(&(cs, _, rs, _)) = area_map.get(base)
    {
        let idx = if is_col { cs } else { rs };
        return Some((idx + 1).min(i16::MAX as usize) as i16);
    }
    if let Some(base) = name.strip_suffix("-end")
        && let Some(&(_, ce, _, re)) = area_map.get(base)
    {
        let idx = if is_col { ce } else { re };
        return Some((idx + 1).min(i16::MAX as usize) as i16);
    }
    let suffix = if is_end { "-end" } else { "-start" };
    let implicit = format!("{name}{suffix}");
    if let Some((_, line)) = line_names.iter().find(|(n, _)| n.as_ref() == implicit) {
        return Some((*line).min(i16::MAX as u16) as i16);
    }
    if let Some(&(cs, ce, rs, re)) = area_map.get(name) {
        let idx = match (is_col, is_end) {
            (true, false) => cs,
            (true, true) => ce,
            (false, false) => rs,
            (false, true) => re,
        };
        return Some((idx + 1).min(i16::MAX as usize) as i16);
    }
    None
}

fn resolve_nth_named_line(
    count: i16,
    name: &str,
    is_end: bool,
    line_names: &[(Arc<str>, u16)],
    area_map: &std::collections::HashMap<&str, (usize, usize, usize, usize)>,
    is_col: bool,
) -> Option<i16> {
    if count == 0 {
        return None;
    }
    let mut matches: Vec<i16> = line_names
        .iter()
        .filter(|(n, _)| n.as_ref() == name)
        .map(|(_, l)| (*l).min(i16::MAX as u16) as i16)
        .collect();
    if matches.is_empty()
        && let Some(line) = resolve_named_line(name, is_end, line_names, area_map, is_col)
    {
        matches.push(line);
    }
    if matches.is_empty() {
        return None;
    }
    matches.sort_unstable();
    matches.dedup();
    if count > 0 {
        let idx = (count - 1) as usize;
        matches.get(idx).copied()
    } else {
        let idx = (-count - 1) as usize;
        matches.iter().rev().nth(idx).copied()
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_span_named_line(
    anchor_1based: i16,
    count: u16,
    name: &str,
    forward: bool,
    line_names: &[(Arc<str>, u16)],
    area_map: &std::collections::HashMap<&str, (usize, usize, usize, usize)>,
    is_col: bool,
    track_count: usize,
) -> i16 {
    let resolved_anchor = if anchor_1based < 0 && track_count > 0 {
        (track_count as isize + 2 + anchor_1based as isize) as i16
    } else {
        anchor_1based
    };
    let mut matches: Vec<i16> = line_names
        .iter()
        .filter(|(n, _)| n.as_ref() == name)
        .map(|(_, l)| (*l).min(i16::MAX as u16) as i16)
        .collect();
    if matches.is_empty()
        && let Some(area_line) = resolve_named_line(name, forward, line_names, area_map, is_col)
    {
        matches.push(area_line);
    }
    matches.sort_unstable();
    matches.dedup();
    let idx = count.saturating_sub(1) as usize;
    if forward {
        let cands: Vec<i16> = matches
            .into_iter()
            .filter(|&l| l > resolved_anchor)
            .collect();
        if let Some(&l) = cands.get(idx).or_else(|| cands.last()) {
            return l;
        }
        resolved_anchor.saturating_add(count as i16)
    } else {
        let cands: Vec<i16> = matches
            .into_iter()
            .filter(|&l| l < resolved_anchor)
            .rev()
            .collect();
        if let Some(&l) = cands.get(idx).or_else(|| cands.last()) {
            return l;
        }
        resolved_anchor.saturating_sub(count as i16).max(1)
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_grid_axis_with_names(
    start_spec: &GridLineSpec,
    end_spec: &GridLineSpec,
    legacy_start: Option<i16>,
    legacy_end: Option<i16>,
    line_names: &[(Arc<str>, u16)],
    area_map: &std::collections::HashMap<&str, (usize, usize, usize, usize)>,
    is_col: bool,
    track_count: usize,
) -> GridAxisSpec {
    if matches!(start_spec, GridLineSpec::Auto) && matches!(end_spec, GridLineSpec::Auto) {
        return if is_col {
            resolve_col_spec(legacy_start, legacy_end, track_count, true)
        } else {
            resolve_row_spec(legacy_start, legacy_end, track_count, true)
        };
    }

    let mut start_line: Option<i16> = match start_spec {
        GridLineSpec::Auto => None,
        &GridLineSpec::Line(n) => Some(n),
        GridLineSpec::Named(name) => resolve_named_line(name, false, line_names, area_map, is_col),
        GridLineSpec::NthNamed(n, name) => {
            resolve_nth_named_line(*n, name, false, line_names, area_map, is_col)
        }
        GridLineSpec::Span(_) | GridLineSpec::SpanNamed(_, _) => None,
    };
    let mut end_line: Option<i16> = match end_spec {
        GridLineSpec::Auto => None,
        &GridLineSpec::Line(n) => Some(n),
        GridLineSpec::Named(name) => resolve_named_line(name, true, line_names, area_map, is_col),
        GridLineSpec::NthNamed(n, name) => {
            resolve_nth_named_line(*n, name, true, line_names, area_map, is_col)
        }
        GridLineSpec::Span(_) | GridLineSpec::SpanNamed(_, _) => None,
    };

    let clamp_span = |n: u16| -> GridAxisSpec {
        if is_col {
            GridAxisSpec::Span((n as usize).clamp(1, track_count.max(1)))
        } else {
            GridAxisSpec::Span((n as usize).max(1))
        }
    };

    match (start_spec, end_spec) {
        (_, &GridLineSpec::Span(n)) => {
            if let Some(s) = start_line {
                end_line = Some(s.saturating_add(n as i16));
            } else {
                return clamp_span(n);
            }
        }
        (_, GridLineSpec::SpanNamed(n, name)) => {
            if let Some(s) = start_line {
                end_line = Some(resolve_span_named_line(
                    s, *n, name, true, line_names, area_map, is_col, track_count,
                ));
            } else {
                return clamp_span(*n);
            }
        }
        (&GridLineSpec::Span(n), _) => {
            if let Some(e) = end_line {
                start_line = Some(if e > 0 {
                    e.saturating_sub(n as i16).max(1)
                } else {
                    e.saturating_sub(n as i16)
                });
            } else {
                return clamp_span(n);
            }
        }
        (GridLineSpec::SpanNamed(n, name), _) => {
            if let Some(e) = end_line {
                start_line = Some(resolve_span_named_line(
                    e, *n, name, false, line_names, area_map, is_col, track_count,
                ));
            } else {
                return clamp_span(*n);
            }
        }
        _ => {}
    }

    if is_col {
        resolve_col_spec(start_line, end_line, track_count, false)
    } else {
        resolve_row_spec(start_line, end_line, track_count, false)
    }
}

fn resolve_col_spec(
    start: Option<i16>,
    end: Option<i16>,
    num_cols: usize,
    legacy_end_as_span: bool,
) -> GridAxisSpec {
    let resolve_line = |line: i16| -> usize {
        if line > 0 {
            (line as usize).saturating_sub(1).min(num_cols)
        } else if line < 0 {
            (num_cols as isize + 1 + line as isize).clamp(0, num_cols as isize) as usize
        } else {
            0
        }
    };

    match (start, end) {
        (Some(st), Some(en)) => {
            let rs = resolve_line(st).min(num_cols.saturating_sub(1));
            let re = resolve_line(en);
            if re > rs {
                GridAxisSpec::Explicit(rs, re.min(num_cols))
            } else {
                GridAxisSpec::Explicit(rs, (rs + 1).min(num_cols))
            }
        }
        (Some(st), None) => {
            let rs = resolve_line(st).min(num_cols.saturating_sub(1));
            GridAxisSpec::Explicit(rs, (rs + 1).min(num_cols))
        }
        (None, Some(en)) => {
            if legacy_end_as_span && en > 0 {
                GridAxisSpec::Span((en as usize).clamp(1, num_cols.max(1)))
            } else {
                let re = resolve_line(en).clamp(1, num_cols.max(1));
                GridAxisSpec::Explicit(re.saturating_sub(1), re)
            }
        }
        (None, None) => GridAxisSpec::Span(1),
    }
}

fn resolve_row_spec(
    start: Option<i16>,
    end: Option<i16>,
    explicit_rows: usize,
    legacy_end_as_span: bool,
) -> GridAxisSpec {
    match (start, end) {
        (Some(st), Some(en)) if st > 0 => {
            let rs = (st as usize).saturating_sub(1);
            let re = if en > st {
                (en as usize).saturating_sub(1)
            } else if en < 0 && explicit_rows > 0 {
                (explicit_rows as isize + 1 + en as isize).max(rs as isize + 1) as usize
            } else {
                rs + 1
            };
            GridAxisSpec::Explicit(rs, re.max(rs + 1))
        }
        (Some(st), None) if st > 0 => {
            let rs = (st as usize).saturating_sub(1);
            GridAxisSpec::Explicit(rs, rs + 1)
        }
        (None, Some(en)) if en > 0 => {
            if legacy_end_as_span {
                GridAxisSpec::Span(en as usize)
            } else {
                let re = (en as usize).saturating_sub(1).max(1);
                GridAxisSpec::Explicit(re.saturating_sub(1), re)
            }
        }
        (None, Some(en)) if en < 0 && explicit_rows > 0 => {
            let re = (explicit_rows as isize + 1 + en as isize)
                .clamp(1, explicit_rows as isize) as usize;
            GridAxisSpec::Explicit(re.saturating_sub(1), re)
        }
        _ => GridAxisSpec::Span(1),
    }
}
