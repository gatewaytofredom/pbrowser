//! CSS Grid Formatting Context (`GridFC`) for `display: grid | inline-grid`.
//!
//! Supports explicit `grid-template-columns` / `grid-template-rows` (`px`, `%`, `fr`, `auto`,
//! `minmax`, `min-content`, `max-content`), explicit `grid-column` / `grid-row` line & span
//! placement, auto-placement in row-major order, `column-gap` / `row-gap`, and out-of-flow
//! `position: absolute` / `fixed` children.

use core_arena::{NodeId, NodeKind};
use css::{Display, GridTrack, Position, Visibility};

use crate::display_list::DrawCmd;
use crate::fc::{
    BoxEdges, FormattingContext, IntrinsicSizes, LayoutConstraints, LayoutContext, LayoutOutput,
    dispatch_layout, dispatch_measure_intrinsic, layout_abspos_child, resolve_block_horizontal,
    resolve_definite_content_height, sort_display_list_by_stacking, stacking_key,
};

/// CSS Grid formatting context.
pub struct GridFC;

impl FormattingContext for GridFC {
    fn layout(
        &self,
        ctx: &mut LayoutContext<'_>,
        node: NodeId,
        constraints: LayoutConstraints,
    ) -> LayoutOutput {
        let style = *ctx.styles.box_style(node);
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

        let border_w = content_w + edges.horizontal_pb();
        let content_x = border_x + edges.left_inset();
        let content_y = constraints.y + edges.top_inset();

        let box_slot = ctx.arena.rects.len();
        ctx.arena.push_box(node, [0.0; 4]);
        let cmd_start = ctx.arena.display_list.len();
        let invisible_subtree = style.opacity == 0;

        let clip_pushed = ctx.should_clip(node);
        let clip_cmd_idx = if clip_pushed {
            let idx = ctx.arena.display_list.len();
            ctx.arena
                .display_list
                .push(DrawCmd::PushClip { rect: [0.0; 4] });
            Some(idx)
        } else {
            None
        };

        // Partition children into in-flow grid items and out-of-flow abspos children.
        let mut items: Vec<NodeId> = Vec::new();
        let mut abspos_children: Vec<NodeId> = Vec::new();
        for child in ctx.dom.children(node) {
            if ctx.is_not_rendered(child) {
                continue;
            }
            if ctx.dom.kind(child) == NodeKind::Text && ctx.dom.text(child).trim().is_empty() {
                continue;
            }
            if ctx.dom.kind(child) == NodeKind::Element
                && ctx.styles.box_style(child).is_out_of_flow_positioned()
            {
                abspos_children.push(child);
            } else if ctx.dom.kind(child) == NodeKind::Element {
                items.push(child);
            }
        }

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

        // Determine column count.
        let col_tracks = if !grid_style.template_columns.is_empty() {
            grid_style.template_columns.clone()
        } else if areas_max_cols > 0 {
            vec![GridTrack::Fr(1.0); areas_max_cols]
        } else {
            // Single-column fallback when `grid-template-columns` is unset/none.
            vec![GridTrack::Fr(1.0)]
        };
        let num_cols = col_tracks.len().max(1);

        // Place items onto the grid FIRST (named `grid-area` > explicit line/span > row-major auto)
        // so intrinsic track sizing (`auto`/`min-content`/`max-content`) only measures items
        // actually assigned to each column!
        struct PlacedItem {
            node: NodeId,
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

        for &child in &items {
            let cg = ctx.styles.grid_style(child);
            let named_area = cg
                .and_then(|g| g.area.as_deref())
                .and_then(|name| area_map.get(name).copied())
                .map(|(cs, ce, rs, re)| {
                    let cs = cs.min(num_cols.saturating_sub(1));
                    let ce = ce.clamp(cs + 1, num_cols);
                    (cs, ce, rs, re)
                });
            let explicit_col = cg.and_then(|g| resolve_line_pair(g.column_start, g.column_end, num_cols));
            let explicit_row = cg.and_then(|g| resolve_row_pair(g.row_start, g.row_end));

            let (cs, ce, rs, re) = if let Some(area_rect) = named_area {
                area_rect
            } else if let Some((cs, ce)) = explicit_col {
                let (rs, re) = if let Some((rs, re)) = explicit_row {
                    (rs, re)
                } else {
                    // Find first row starting from 0 where `cs..ce` is free.
                    let mut r = 0usize;
                    loop {
                        ensure_rows(&mut occupied, r + 1, num_cols);
                        if occupied[r][cs..ce].iter().all(|&used| !used) {
                            break (r, r + 1);
                        }
                        r += 1;
                    }
                };
                (cs, ce, rs, re)
            } else if let Some((rs, re)) = explicit_row {
                ensure_rows(&mut occupied, re, num_cols);
                let mut c = 0usize;
                while c < num_cols && occupied[rs][c] {
                    c += 1;
                }
                let cs = c.min(num_cols - 1);
                (cs, cs + 1, rs, re)
            } else {
                // Row-major auto placement.
                loop {
                    ensure_rows(&mut occupied, cursor_row + 1, num_cols);
                    if !occupied[cursor_row][cursor_col] {
                        let cs = cursor_col;
                        let rs = cursor_row;
                        cursor_col += 1;
                        if cursor_col >= num_cols {
                            cursor_col = 0;
                            cursor_row += 1;
                        }
                        break (cs, cs + 1, rs, rs + 1);
                    }
                    cursor_col += 1;
                    if cursor_col >= num_cols {
                        cursor_col = 0;
                        cursor_row += 1;
                    }
                }
            };

            ensure_rows(&mut occupied, re, num_cols);
            for row in occupied.iter_mut().take(re).skip(rs) {
                for cell in row.iter_mut().take(ce).skip(cs) {
                    *cell = true;
                }
            }
            placed.push(PlacedItem {
                node: child,
                col_start: cs,
                col_end: ce,
                row_start: rs,
                row_end: re,
            });
        }

        let placed_col_nodes: Vec<(usize, usize, NodeId)> = placed
            .iter()
            .map(|p| (p.col_start, p.col_end, p.node))
            .collect();
        let col_widths =
            resolve_track_sizes(ctx, &col_tracks, &placed_col_nodes, content_w, col_gap);

        let mut col_offsets = Vec::with_capacity(num_cols);
        let mut cx = content_x;
        for &w in &col_widths {
            col_offsets.push(cx);
            cx += w + col_gap;
        }

        let num_rows = occupied.len();
        let saved_floats = std::mem::take(&mut ctx.active_floats);

        // Lay out row by row so each row's Y offset reflects the tallest item in previous rows.
        let mut row_heights = vec![0.0f32; num_rows];
        for (r, track) in grid_style.template_rows.iter().enumerate() {
            if r < num_rows {
                match *track {
                    GridTrack::Px(px) => row_heights[r] = px.max(0.0),
                    GridTrack::MinMax(min_px, _) => row_heights[r] = min_px.max(0.0),
                    _ => {}
                }
            }
        }

        let mut row_y = content_y;
        let mut max_bottom = content_y;
        let children_cmd_start = ctx.arena.display_list.len();
        let mut paint_slices: Vec<(usize, usize, i8, i32, usize)> = Vec::new();
        let mut dom_order = 0usize;

        for (r, row_h_slot) in row_heights.iter_mut().enumerate().take(num_rows) {
            let mut this_row_h = *row_h_slot;
            for item in placed.iter().filter(|p| p.row_start == r) {
                let cell_x = col_offsets[item.col_start];
                let span_w: f32 = col_widths[item.col_start..item.col_end].iter().sum::<f32>()
                    + col_gap * (item.col_end - item.col_start).saturating_sub(1) as f32;

                let child_style = *ctx.styles.box_style(item.node);
                let child_edges = BoxEdges::resolve(&child_style, span_w);
                let child_avail = (span_w - child_edges.margin_left - child_edges.margin_right).max(0.0);

                if child_style.width.is_auto() {
                    ctx.forced_border_width = Some(child_avail);
                }

                let (layer, z) = stacking_key(ctx, item.node, true);
                let c_cmd_start = ctx.arena.display_list.len();
                let out = dispatch_layout(
                    ctx,
                    item.node,
                    LayoutConstraints {
                        x: cell_x,
                        y: row_y + child_edges.margin_top,
                        available_width: span_w.max(0.0),
                        available_height: None,
                    },
                );
                let c_cmd_end = ctx.arena.display_list.len();
                if c_cmd_end > c_cmd_start {
                    paint_slices.push((c_cmd_start, c_cmd_end, layer, z, dom_order));
                }
                dom_order += 1;

                let item_h = out.border_box[3] + child_edges.margin_top + child_edges.margin_bottom;
                if item.row_end == r + 1 {
                    this_row_h = this_row_h.max(item_h);
                }
                max_bottom = max_bottom.max(out.border_box[1] + out.border_box[3] + child_edges.margin_bottom);
            }

            *row_h_slot = this_row_h;
            row_y += this_row_h;
            if r + 1 < num_rows {
                row_y += row_gap;
            }
        }

        ctx.active_floats = saved_floats;

        let auto_content_h = (row_y - content_y).max(max_bottom - content_y).max(0.0);
        let content_h = if let Some(fh) = forced_h {
            (fh - edges.vertical_pb()).max(0.0)
        } else if let Some(dh) =
            resolve_definite_content_height(&style, &edges, constraints.available_height)
        {
            dh
        } else {
            auto_content_h
        };
        let border_h = content_h + edges.vertical_pb();
        let border_box = [border_x, constraints.y, border_w, border_h];

        // Patch clip rect & close clip.
        if let Some(cidx) = clip_cmd_idx {
            let clip_rect = [
                border_box[0] + edges.border[3],
                border_box[1] + edges.border[0],
                (border_box[2] - edges.border[1] - edges.border[3]).max(0.0),
                (border_box[3] - edges.border[0] - edges.border[2]).max(0.0),
            ];
            ctx.arena.display_list[cidx] = DrawCmd::PushClip { rect: clip_rect };
            ctx.arena.display_list.push(DrawCmd::PopClip);
        }

        // Insert container background/border BEFORE children.
        let mut bg_cmds = Vec::new();
        if !invisible_subtree
            && ctx.styles.inherited(node).visibility != Visibility::Hidden
            && border_box[2] > 0.0
            && border_box[3] > 0.0
        {
            let before_len = ctx.arena.display_list.len();
            ctx.emit_box_decoration(node, border_box);
            bg_cmds = ctx.arena.display_list.split_off(before_len);
        }
        if !bg_cmds.is_empty() {
            ctx.arena
                .display_list
                .splice(cmd_start..cmd_start, bg_cmds);
        }

        // Lay out out-of-flow abspos children (honoring negative z-index behind in-flow children).
        if !abspos_children.is_empty() {
            let prev_cb = ctx.containing_block;
            if style.position != Position::Static {
                ctx.containing_block = border_box;
            }
            for abs_child in abspos_children {
                let is_fixed = ctx.styles.box_style(abs_child).position == Position::Fixed;
                let cb = if is_fixed {
                    [0.0, 0.0, ctx.arena.viewport_width, ctx.arena.viewport_height]
                } else {
                    ctx.containing_block
                };
                let (layer, z) = stacking_key(ctx, abs_child, false);
                let abs_cmd_start = ctx.arena.display_list.len();
                layout_abspos_child(ctx, abs_child, cb, (content_x, content_y));
                let abs_cmd_end = ctx.arena.display_list.len();
                if abs_cmd_end > abs_cmd_start {
                    paint_slices.push((abs_cmd_start, abs_cmd_end, layer, z, dom_order));
                }
                dom_order += 1;
            }
            ctx.containing_block = prev_cb;
        }

        sort_display_list_by_stacking(&mut ctx.arena.display_list, children_cmd_start, &mut paint_slices);

        if invisible_subtree {
            ctx.arena.display_list.truncate(cmd_start);
        }

        ctx.arena.rects[box_slot] = border_box;
        ctx.arena.record_node_rect(node, border_box);
        ctx.arena.content_width = ctx.arena.content_width.max(border_box[0] + border_box[2]);

        LayoutOutput {
            border_box,
            margin_top: edges.margin_top,
            margin_bottom: edges.margin_bottom,
        }
    }

    fn measure_intrinsic(&self, ctx: &LayoutContext<'_>, node: NodeId) -> IntrinsicSizes {
        let style = ctx.styles.box_style(node);
        let edges = BoxEdges::resolve(style, 0.0);
        if let Some(w) = style.width.to_px_raw() {
            let outer = w + edges.horizontal_pb() + edges.margin_left + edges.margin_right;
            return IntrinsicSizes {
                min_content: outer.max(0.0),
                max_content: outer.max(0.0),
            };
        }

        let grid_style = ctx.styles.grid_style(node);
        let col_gap = grid_style.map(|g| g.column_gap.max(0.0)).unwrap_or(0.0);
        let cols = grid_style
            .map(|g| g.template_columns.len())
            .filter(|&n| n > 0)
            .unwrap_or(1);

        let mut col_min = vec![0.0f32; cols];
        let mut col_max = vec![0.0f32; cols];
        let mut idx = 0usize;
        for child in ctx.dom.children(node) {
            if ctx.is_not_rendered(child) || ctx.dom.kind(child) != NodeKind::Element {
                continue;
            }
            if ctx.styles.box_style(child).is_out_of_flow_positioned() {
                continue;
            }
            let intr = dispatch_measure_intrinsic(ctx, child);
            let c = idx % cols;
            col_min[c] = col_min[c].max(intr.min_content);
            col_max[c] = col_max[c].max(intr.max_content);
            idx += 1;
        }

        let gaps = col_gap * cols.saturating_sub(1) as f32;
        let pb_m = edges.horizontal_pb() + edges.margin_left + edges.margin_right;
        IntrinsicSizes {
            min_content: (col_min.iter().sum::<f32>() + gaps + pb_m).max(0.0),
            max_content: (col_max.iter().sum::<f32>() + gaps + pb_m).max(0.0),
        }
    }
}

fn resolve_track_sizes(
    ctx: &LayoutContext<'_>,
    tracks: &[GridTrack],
    placed_cols: &[(usize, usize, NodeId)],
    available: f32,
    gap: f32,
) -> Vec<f32> {
    let n = tracks.len().max(1);
    let total_gap = gap * n.saturating_sub(1) as f32;
    let avail = (available - total_gap).max(0.0);

    let mut widths = vec![0.0f32; n];
    let mut fr_total = 0.0f32;
    let mut fixed_used = 0.0f32;
    let mut auto_indices: Vec<usize> = Vec::new();

    for (i, track) in tracks.iter().enumerate() {
        match *track {
            GridTrack::Px(px) => {
                widths[i] = px.max(0.0);
                fixed_used += widths[i];
            }
            GridTrack::Percent(pct) => {
                widths[i] = (avail * pct / 100.0).max(0.0);
                fixed_used += widths[i];
            }
            GridTrack::Fr(fr) => {
                fr_total += fr.max(0.0);
            }
            GridTrack::MinMax(min_px, max_px) => {
                if max_px.is_finite() && max_px > 0.0 {
                    widths[i] = min_px.max(0.0);
                    fixed_used += widths[i];
                    // Treat remaining flex headroom as 1fr so minmax(min, max) expands up to max_px.
                    fr_total += 1.0;
                } else {
                    widths[i] = min_px.max(0.0);
                    fixed_used += widths[i];
                    fr_total += 1.0;
                }
            }
            GridTrack::MinContent | GridTrack::MaxContent | GridTrack::Auto => {
                auto_indices.push(i);
            }
        }
    }

    // Measure intrinsic widths for `auto` / `min-content` / `max-content` tracks
    // using only non-spanning items actually placed into that column.
    if !auto_indices.is_empty() {
        for &(col_start, col_end, child) in placed_cols {
            if col_end == col_start + 1 && auto_indices.contains(&col_start) {
                let intr = dispatch_measure_intrinsic(ctx, child);
                let target = match tracks[col_start] {
                    GridTrack::MinContent => intr.min_content,
                    _ => intr.max_content,
                };
                widths[col_start] = widths[col_start].max(target);
            }
        }
        let remaining_before_auto = (avail - fixed_used).max(0.0);
        let auto_sum: f32 = auto_indices.iter().map(|&i| widths[i]).sum();
        if auto_sum > remaining_before_auto && auto_sum > 0.0 {
            let scale = remaining_before_auto / auto_sum;
            for &i in &auto_indices {
                widths[i] *= scale;
            }
        }
        fixed_used += auto_indices.iter().map(|&i| widths[i]).sum::<f32>();
    }

    // Distribute remaining space across `fr` tracks (and `MinMax` tracks).
    let remaining = (avail - fixed_used).max(0.0);
    if fr_total > 0.0 {
        let per_fr = remaining / fr_total;
        for (i, track) in tracks.iter().enumerate() {
            match *track {
                GridTrack::Fr(fr) => {
                    widths[i] = (per_fr * fr.max(0.0)).max(0.0);
                }
                GridTrack::MinMax(min_px, max_px) => {
                    let grown = min_px.max(0.0) + per_fr;
                    widths[i] = if max_px.is_finite() && max_px > 0.0 {
                        grown.min(max_px.max(min_px))
                    } else {
                        grown
                    };
                }
                _ => {}
            }
        }
    }

    widths
}

/// Converts 1-based CSS grid column lines (supporting negative lines and negative spans)
/// into 0-based `[start, end)` column indices clamped to `0..num_cols`.
fn resolve_line_pair(
    start: Option<i16>,
    end: Option<i16>,
    num_cols: usize,
) -> Option<(usize, usize)> {
    if start.is_none() && end.is_none() {
        return None;
    }
    let resolve_line = |line: i16| -> usize {
        if line > 0 {
            (line as usize).saturating_sub(1).min(num_cols)
        } else if line < 0 {
            (num_cols as isize + 1 + line as isize).clamp(0, num_cols as isize) as usize
        } else {
            0
        }
    };

    // Convention: negative `end` with `start == None` or `end <= -1000`? Check standard line indices:
    let (s, e) = match (start, end) {
        (Some(st), Some(en)) => {
            let rs = resolve_line(st);
            let re = resolve_line(en);
            if re > rs { (rs, re) } else { (rs, (rs + 1).min(num_cols)) }
        }
        (Some(st), None) => {
            let rs = resolve_line(st).min(num_cols.saturating_sub(1));
            (rs, (rs + 1).min(num_cols))
        }
        (None, Some(en)) => {
            let re = resolve_line(en).clamp(1, num_cols);
            (re.saturating_sub(1), re)
        }
        (None, None) => return None,
    };
    if s < e && e <= num_cols {
        Some((s, e))
    } else {
        None
    }
}

fn resolve_row_pair(start: Option<i16>, end: Option<i16>) -> Option<(usize, usize)> {
    let st = start?;
    if st <= 0 {
        return None;
    }
    let rs = (st as usize).saturating_sub(1);
    let re = match end {
        Some(en) if en > st => (en as usize).saturating_sub(1),
        _ => rs + 1,
    };
    Some((rs, re.max(rs + 1)))
}
