//! Table Formatting Context (`TableFC`): `<table>`, `<caption>`, `<thead>`, `<tbody>`,
//! `<tfoot>`, `<tr>`, `<th>`, `<td>`.
//!
//! Supports CSS 2.1 auto column width calculation (min-content, max-content, explicit px/%,
//! `colspan`, `rowspan` slot reservation), `border-spacing` / `border-collapse`, `cellpadding`,
//! vertical alignment (`valign`), row/cell backgrounds, borders, and `margin: 0 auto` centering.

use core_arena::{NodeId, NodeKind, TagId};
use css::{
    BorderCollapse, BoxStyle, Display, Position, VerticalAlign, Visibility,
};

use crate::block::layout_block_children_with_abs;
use crate::display_list::DrawCmd;
use crate::fc::{
    BoxEdges, FormattingContext, IntrinsicSizes, LayoutConstraints, LayoutContext, LayoutOutput,
    apply_opacity, dispatch_layout, dispatch_measure_intrinsic, layout_abspos_child,
    resolve_content_width,
};

/// Table formatting context implementation.
#[derive(Copy, Clone, Debug, Default)]
pub struct TableFC;

#[derive(Clone, Debug)]
struct TableCellInfo {
    node: NodeId,
    col_start: usize,
    colspan: usize,
    rowspan: usize,
}

#[derive(Clone, Debug)]
struct TableRowInfo {
    node: Option<NodeId>,
    cells: Vec<TableCellInfo>,
}

#[derive(Clone, Debug)]
struct ColGroupInfo {
    start_col: usize,
    num_cols: usize,
    style: css::BoxStyle,
}

struct ParsedTable {
    captions: Vec<NodeId>,
    colgroups: Vec<ColGroupInfo>,
    rows: Vec<TableRowInfo>,
    num_cols: usize,
}

impl FormattingContext for TableFC {
    fn layout(
        &self,
        ctx: &mut LayoutContext<'_>,
        node: NodeId,
        constraints: LayoutConstraints,
    ) -> LayoutOutput {
        let forced_w = ctx.forced_border_width.take();
        let _forced_h = ctx.forced_border_height.take();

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

        let spacing = if inh.border_collapse == BorderCollapse::Collapse {
            0.0
        } else {
            inh.border_spacing_px()
        };

        let parsed = collect_table_structure(ctx, node);
        if parsed.num_cols == 0 && parsed.captions.is_empty() {
            return LayoutOutput {
                border_box: [constraints.x, constraints.y, 0.0, 0.0],
                margin_top: edges.margin_top,
                margin_bottom: edges.margin_bottom,
            };
        }

        // Table establishes an independent BFC: isolate floats.
        let saved_floats = std::mem::take(&mut ctx.active_floats);

        // 1. Measure intrinsic column widths.
        let (col_min, col_max, col_pct) = compute_column_metrics(ctx, &parsed);
        let total_h_spacing = spacing * (parsed.num_cols as f32 + 1.0);
        let sum_min: f32 = col_min.iter().sum();
        let sum_max: f32 = col_max.iter().sum();

        // 2. Resolve table outer width and horizontal position (including `margin: 0 auto`).
        let avail_for_table =
            (constraints.available_width - edges.margin_left - edges.margin_right).max(0.0);
        let explicit_content_w = if let Some(fw) = forced_w {
            Some((fw - edges.horizontal_pb()).max(0.0))
        } else {
            resolve_content_width(&style, &edges, constraints.available_width)
        };

        let inner_target_w = if let Some(cw) = explicit_content_w {
            cw.max(sum_min + total_h_spacing)
        } else {
            let max_inner = (avail_for_table - edges.horizontal_pb()).max(0.0);
            let preferred = sum_max + total_h_spacing;
            if preferred <= max_inner {
                preferred
            } else {
                max_inner.max(sum_min + total_h_spacing)
            }
        };

        let border_w = inner_target_w + edges.horizontal_pb();
        let remaining = (constraints.available_width - border_w).max(0.0);
        let margins_unset_zero = style.margin_left().is_zero() && style.margin_right().is_zero();
        let centered_by_align_attr = margins_unset_zero
            && ctx
                .dom
                .attr_align(node)
                .is_some_and(|a| a.trim().eq_ignore_ascii_case("center"));
        let centered_by_ancestor = margins_unset_zero && has_centering_ancestor(ctx, node);
        let border_x = if (edges.margin_left_auto && edges.margin_right_auto)
            || centered_by_align_attr
            || centered_by_ancestor
        {
            constraints.x + remaining * 0.5
        } else if edges.margin_left_auto {
            constraints.x + (constraints.available_width - border_w - edges.margin_right).max(0.0)
        } else {
            constraints.x + edges.margin_left
        };

        let mut cur_y = constraints.y;

        // 3. Lay out any `<caption>` elements above the table grid.
        for &cap in &parsed.captions {
            let cap_out = dispatch_layout(
                ctx,
                cap,
                LayoutConstraints {
                    x: border_x,
                    y: cur_y,
                    available_width: border_w,
                    available_height: None,
                },
            );
            cur_y = cap_out.border_box[1] + cap_out.border_box[3];
        }

        let table_top_y = cur_y;

        // 4. Resolve concrete column widths to fill `inner_target_w - total_h_spacing`.
        let cols_avail = (inner_target_w - total_h_spacing).max(0.0);
        let col_widths = resolve_column_widths(&col_min, &col_max, &col_pct, cols_avail);

        // 5. Reserve display list slots for table background and border.
        let bg_idx = if inh.visibility == Visibility::Visible && !style.background_color.is_transparent()
        {
            let idx = ctx.arena.display_list.len();
            ctx.arena.display_list.push(DrawCmd::FillRect {
                rect: [border_x, table_top_y, border_w, 0.0],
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
                rect: [border_x, table_top_y, border_w, 0.0],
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

        // Precompute column X offsets inside table content area.
        let content_x = border_x + edges.left_inset();
        let mut col_x = Vec::with_capacity(parsed.num_cols);
        let mut x_acc = content_x + spacing;
        for &w in &col_widths {
            col_x.push(x_acc);
            x_acc += w + spacing;
        }

        // 6. Lay out rows sequentially.
        let rows_start_y = table_top_y + edges.top_inset() + spacing;
        let mut row_y = rows_start_y;
        let mut cg_bg_indices: Vec<usize> = Vec::new();
        for cg in &parsed.colgroups {
            if !cg.style.background_color.is_transparent() && cg.start_col < parsed.num_cols {
                let cg_end = (cg.start_col + cg.num_cols).min(parsed.num_cols);
                if cg_end > cg.start_col {
                    let cg_x = col_x[cg.start_col];
                    let cg_w: f32 = col_widths[cg.start_col..cg_end].iter().sum::<f32>()
                        + spacing * ((cg_end - cg.start_col).saturating_sub(1) as f32);
                    let idx = ctx.arena.display_list.len();
                    ctx.arena.display_list.push(DrawCmd::FillRect {
                        rect: [cg_x, rows_start_y, cg_w, 0.0],
                        color: apply_opacity(cg.style.background_color, cg.style.opacity),
                        border_radius: 0,
                    });
                    cg_bg_indices.push(idx);
                }
            }
        }

        for (row_idx, row) in parsed.rows.iter().enumerate() {
            let row_style = row
                .node
                .map(|n| *ctx.styles.box_style(n))
                .unwrap_or_default();
            let row_inh = row
                .node
                .map(|n| *ctx.styles.inherited(n))
                .unwrap_or_default();

            // Reserve row background slot if `<tr>` / `display: table-row` has a background color.
            let row_bg_idx = if row.node.is_some()
                && row_inh.visibility == Visibility::Visible
                && !row_style.background_color.is_transparent()
            {
                let idx = ctx.arena.display_list.len();
                ctx.arena.display_list.push(DrawCmd::FillRect {
                    rect: [content_x, row_y, inner_target_w, 0.0],
                    color: apply_opacity(row_style.background_color, row_style.opacity),
                    border_radius: 0,
                });
                Some(idx)
            } else {
                None
            };

            let mut row_h = row_style.height.to_px_raw().unwrap_or(0.0);

            // Track each cell's display list range & reserved bg/border so we can stretch all
            // cells in the row to the uniform `row_h` and apply vertical alignment!
            struct LaidCell {
                node: NodeId,
                is_explicit_cell: bool,
                box_slot: usize,
                bg_idx: Option<usize>,
                border_idx: Option<usize>,
                content_cmd_start: usize,
                content_cmd_end: usize,
                content_box_start: usize,
                content_box_end: usize,
                cell_x: f32,
                cell_w: f32,
                natural_h: f32,
                valign: VerticalAlign,
                establishes_cb: bool,
                border: [f32; 4],
                abs_children: Vec<(NodeId, f32, f32)>,
            }

            let mut laid_cells: Vec<LaidCell> = Vec::with_capacity(row.cells.len());

            for (cell_idx, cell) in row.cells.iter().enumerate() {
                let c_style = *ctx.styles.box_style(cell.node);
                let c_inh = *ctx.styles.inherited(cell.node);
                let c_edges = BoxEdges::resolve(&c_style, inner_target_w);
                let is_explicit_cell = is_table_cell(ctx, cell.node);

                let c_end = (cell.col_start + cell.colspan).min(parsed.num_cols);
                let cell_x = col_x[cell.col_start];
                let cell_w: f32 = col_widths[cell.col_start..c_end].iter().sum::<f32>()
                    + spacing * ((c_end - cell.col_start).saturating_sub(1) as f32);

                let box_slot = ctx.arena.rects.len();
                if is_explicit_cell {
                    ctx.arena.rects.push([cell_x, row_y, cell_w, 0.0]);
                    ctx.arena.node_ids.push(cell.node);
                }

                let c_bg_idx = if is_explicit_cell
                    && c_inh.visibility == Visibility::Visible
                    && !c_style.background_color.is_transparent()
                {
                    let idx = ctx.arena.display_list.len();
                    ctx.arena.display_list.push(DrawCmd::FillRect {
                        rect: [cell_x, row_y, cell_w, 0.0],
                        color: apply_opacity(c_style.background_color, c_style.opacity),
                        border_radius: c_style.border_radius,
                    });
                    Some(idx)
                } else {
                    None
                };

                let has_cg_border = inh.border_collapse == BorderCollapse::Collapse
                    && parsed.colgroups.iter().any(|cg| {
                        cell.col_start >= cg.start_col
                            && cell.col_start < cg.start_col + cg.num_cols
                            && cg.style.has_visible_border()
                    });
                let c_border_idx = if is_explicit_cell
                    && c_inh.visibility == Visibility::Visible
                    && (c_style.has_visible_border() || has_cg_border)
                {
                    let mut c_widths = [
                        c_style.border_top_px(),
                        c_style.border_right_px(),
                        c_style.border_bottom_px(),
                        c_style.border_left_px(),
                    ];
                    let mut c_styles = c_style.border_style;
                    let mut c_color = apply_opacity(c_style.border_color, c_style.opacity);
                    if inh.border_collapse == BorderCollapse::Collapse {
                        let c_start = cell.col_start;
                        let c_end = cell.col_start + cell.colspan;
                        for (cgi, cg) in parsed.colgroups.iter().enumerate() {
                            if c_start >= cg.start_col && c_start < cg.start_col + cg.num_cols {
                                if !cg.style.border_color.is_transparent() {
                                    c_color = apply_opacity(cg.style.border_color, cg.style.opacity);
                                }
                                if row_idx == 0 && cg.style.border_top_px() > c_widths[BoxStyle::TOP] {
                                    c_widths[BoxStyle::TOP] = cg.style.border_top_px();
                                    c_styles[BoxStyle::TOP] = cg.style.border_style[BoxStyle::TOP];
                                }
                                if row_idx + 1 == parsed.rows.len()
                                    && cg.style.border_bottom_px() > c_widths[BoxStyle::BOTTOM]
                                {
                                    c_widths[BoxStyle::BOTTOM] = cg.style.border_bottom_px();
                                    c_styles[BoxStyle::BOTTOM] = cg.style.border_style[BoxStyle::BOTTOM];
                                }
                                if c_start == cg.start_col {
                                    let mut lw = cg.style.border_left_px();
                                    let mut ls = cg.style.border_style[BoxStyle::LEFT];
                                    if cgi > 0 {
                                        let prev_cg = &parsed.colgroups[cgi - 1];
                                        if prev_cg.style.border_right_px() > lw {
                                            lw = prev_cg.style.border_right_px();
                                            ls = prev_cg.style.border_style[BoxStyle::RIGHT];
                                            if !prev_cg.style.border_color.is_transparent() {
                                                c_color = apply_opacity(prev_cg.style.border_color, prev_cg.style.opacity);
                                            }
                                        }
                                    }
                                    if lw > c_widths[BoxStyle::LEFT] {
                                        c_widths[BoxStyle::LEFT] = lw;
                                        c_styles[BoxStyle::LEFT] = ls;
                                    }
                                }
                                if c_end == cg.start_col + cg.num_cols {
                                    let rw = cg.style.border_right_px();
                                    let rs = cg.style.border_style[BoxStyle::RIGHT];
                                    let next_is_wider = cgi + 1 < parsed.colgroups.len()
                                        && parsed.colgroups[cgi + 1].style.border_left_px() >= rw;
                                    if !next_is_wider && rw > c_widths[BoxStyle::RIGHT] {
                                        c_widths[BoxStyle::RIGHT] = rw;
                                        c_styles[BoxStyle::RIGHT] = rs;
                                    }
                                }
                            }
                        }
                        if cell_idx > 0 {
                            let prev_bs = ctx.styles.box_style(row.cells[cell_idx - 1].node).border_style;
                            if prev_bs[BoxStyle::RIGHT] == css::BorderStyle::Hidden {
                                c_styles[BoxStyle::LEFT] = css::BorderStyle::None;
                                c_widths[BoxStyle::LEFT] = 0.0;
                            }
                        }
                        if cell_idx + 1 < row.cells.len() {
                            let next_bs = ctx.styles.box_style(row.cells[cell_idx + 1].node).border_style;
                            if next_bs[BoxStyle::LEFT] == css::BorderStyle::Hidden {
                                c_styles[BoxStyle::RIGHT] = css::BorderStyle::None;
                                c_widths[BoxStyle::RIGHT] = 0.0;
                            }
                        }
                        if row_idx > 0
                            && let Some(above) = parsed.rows[row_idx - 1]
                                .cells
                                .iter()
                                .find(|c| c.col_start == cell.col_start)
                        {
                            let above_bs = ctx.styles.box_style(above.node).border_style;
                            if above_bs[BoxStyle::BOTTOM] == css::BorderStyle::Hidden {
                                c_styles[BoxStyle::TOP] = css::BorderStyle::None;
                                c_widths[BoxStyle::TOP] = 0.0;
                            }
                        }
                        if row_idx + 1 < parsed.rows.len()
                            && let Some(below) = parsed.rows[row_idx + 1]
                                .cells
                                .iter()
                                .find(|c| c.col_start == cell.col_start)
                        {
                            let below_bs = ctx.styles.box_style(below.node).border_style;
                            if below_bs[BoxStyle::TOP] == css::BorderStyle::Hidden {
                                c_styles[BoxStyle::BOTTOM] = css::BorderStyle::None;
                                c_widths[BoxStyle::BOTTOM] = 0.0;
                            }
                        }
                        for side in 0..4 {
                            if c_styles[side] == css::BorderStyle::Hidden {
                                c_styles[side] = css::BorderStyle::None;
                                c_widths[side] = 0.0;
                            }
                        }
                    }
                    let idx = ctx.arena.display_list.len();
                    ctx.arena.display_list.push(DrawCmd::BorderRect {
                        rect: [cell_x, row_y, cell_w, 0.0],
                        widths: c_widths,
                        styles: c_styles,
                        color: c_color,
                        border_radius: c_style.border_radius,
                    });
                    Some(idx)
                } else {
                    None
                };

                let content_cmd_start = ctx.arena.display_list.len();
                let content_box_start = ctx.arena.rects.len();

                let mut cell_abs_children: Vec<(NodeId, f32, f32)> = Vec::new();
                let natural_h = if is_explicit_cell {
                    let inner_w = (cell_w - c_edges.horizontal_pb()).max(0.0);
                    let cell_content_y = row_y + c_edges.top_inset();
                    let cell_children: Vec<NodeId> = ctx.dom.children(cell.node).collect();
                    let saved_cell_floats = std::mem::take(&mut ctx.active_floats);
                    let raw_inner_h = layout_block_children_with_abs(
                        ctx,
                        &cell_children,
                        cell_x + c_edges.left_inset(),
                        cell_content_y,
                        inner_w,
                        None,
                        c_inh.text_align,
                        &mut cell_abs_children,
                    );
                    // Table cells establish an independent BFC and expand to contain floats (CSS 2.1 §10.6.7).
                    let mut max_float_bottom = cell_content_y + raw_inner_h;
                    for af in &ctx.active_floats {
                        max_float_bottom = max_float_bottom.max(af.bottom);
                    }
                    let inner_h = (max_float_bottom - cell_content_y).max(0.0);
                    ctx.active_floats = saved_cell_floats;

                    let explicit_cell_h = c_style.height.to_px_raw().unwrap_or(0.0);
                    (inner_h + c_edges.vertical_pb()).max(explicit_cell_h)
                } else {
                    // Anonymous table-cell wrapping a non-cell element (CSS 2.1 §17.2.1).
                    let saved_cell_floats = std::mem::take(&mut ctx.active_floats);
                    let out = dispatch_layout(
                        ctx,
                        cell.node,
                        LayoutConstraints {
                            x: cell_x,
                            y: row_y,
                            available_width: cell_w,
                            available_height: None,
                        },
                    );
                    ctx.active_floats = saved_cell_floats;
                    (out.border_box[3] + out.margin_top + out.margin_bottom).max(0.0)
                };

                let content_cmd_end = ctx.arena.display_list.len();
                let content_box_end = ctx.arena.rects.len();

                // Only contribute full height to single-row cells (multi-row spans don't inflate row 1 unnecessarily).
                if cell.rowspan <= 1 {
                    row_h = row_h.max(natural_h);
                } else {
                    row_h = row_h.max(natural_h / cell.rowspan as f32);
                }

                laid_cells.push(LaidCell {
                    node: cell.node,
                    is_explicit_cell,
                    box_slot,
                    bg_idx: c_bg_idx,
                    border_idx: c_border_idx,
                    content_cmd_start,
                    content_cmd_end,
                    content_box_start,
                    content_box_end,
                    cell_x,
                    cell_w,
                    natural_h,
                    valign: c_style.vertical_align,
                    establishes_cb: is_explicit_cell && c_style.establishes_containing_block(),
                    border: c_edges.border,
                    abs_children: cell_abs_children,
                });
            }

            // Patch row background height.
            if let Some(idx) = row_bg_idx
                && let DrawCmd::FillRect { rect, .. } = &mut ctx.arena.display_list[idx]
            {
                rect[3] = row_h;
            }
            if let Some(row_node) = row.node {
                ctx.arena
                    .record_node_rect(row_node, [content_x, row_y, inner_target_w, row_h]);
            }

            // Patch all cell heights to uniform `row_h` and apply vertical alignment offset.
            for lc in laid_cells {
                if lc.is_explicit_cell {
                    let cell_rect = [lc.cell_x, row_y, lc.cell_w, row_h];
                    ctx.arena.rects[lc.box_slot] = cell_rect;
                    ctx.arena.record_node_rect(lc.node, cell_rect);
                }

                if let Some(idx) = lc.bg_idx
                    && let DrawCmd::FillRect { rect, .. } = &mut ctx.arena.display_list[idx]
                {
                    rect[3] = row_h;
                }
                if let Some(idx) = lc.border_idx
                    && let DrawCmd::BorderRect { rect, .. } = &mut ctx.arena.display_list[idx]
                {
                    rect[3] = row_h;
                }

                let extra_v = (row_h - lc.natural_h).max(0.0);
                let dy = match lc.valign {
                    VerticalAlign::Top => 0.0,
                    VerticalAlign::Bottom => extra_v,
                    VerticalAlign::Middle | VerticalAlign::Baseline => extra_v * 0.5,
                    _ => 0.0,
                };
                if dy > 0.5 {
                    shift_draw_cmds(
                        &mut ctx.arena.display_list[lc.content_cmd_start..lc.content_cmd_end],
                        dy,
                    );
                    for r in &mut ctx.arena.rects[lc.content_box_start..lc.content_box_end] {
                        r[1] += dy;
                    }
                }

                if !lc.abs_children.is_empty() {
                    let prev_cb = ctx.containing_block;
                    let cell_cb = if lc.establishes_cb {
                        [
                            lc.cell_x + lc.border[BoxStyle::LEFT],
                            row_y + lc.border[BoxStyle::TOP],
                            (lc.cell_w - lc.border[BoxStyle::LEFT] - lc.border[BoxStyle::RIGHT])
                                .max(0.0),
                            (row_h - lc.border[BoxStyle::TOP] - lc.border[BoxStyle::BOTTOM])
                                .max(0.0),
                        ]
                    } else {
                        prev_cb
                    };
                    ctx.containing_block = cell_cb;
                    let static_dy = if dy > 0.5 { dy } else { 0.0 };
                    for (abs_child, sx, sy) in lc.abs_children {
                        let c_pos = ctx.styles.box_style(abs_child).position;
                        let cb = if c_pos == Position::Fixed {
                            [
                                0.0,
                                0.0,
                                ctx.arena.viewport_width,
                                ctx.arena.viewport_height,
                            ]
                        } else {
                            cell_cb
                        };
                        layout_abspos_child(ctx, abs_child, cb, (sx, sy + static_dy));
                    }
                    ctx.containing_block = prev_cb;
                }
            }

            row_y += row_h + spacing;
        }

        let cg_total_h = (row_y - rows_start_y - spacing).max(0.0);
        for idx in cg_bg_indices {
            if let DrawCmd::FillRect { rect, .. } = &mut ctx.arena.display_list[idx] {
                rect[3] = cg_total_h;
            }
        }
        let table_border_h = (row_y - table_top_y + edges.padding[2] + edges.border[2]).max(0.0);
        if let Some(idx) = bg_idx
            && let DrawCmd::FillRect { rect, .. } = &mut ctx.arena.display_list[idx]
        {
            rect[3] = table_border_h;
        }
        if let Some(idx) = border_idx
            && let DrawCmd::BorderRect { rect, .. } = &mut ctx.arena.display_list[idx]
        {
            rect[3] = table_border_h;
        }

        let total_border_box = [
            border_x,
            constraints.y,
            border_w,
            (table_top_y - constraints.y) + table_border_h,
        ];
        ctx.arena.record_node_rect(node, total_border_box);
        ctx.arena.content_width = ctx.arena.content_width.max(border_x + border_w);

        ctx.active_floats = saved_floats;

        LayoutOutput {
            border_box: total_border_box,
            margin_top: edges.margin_top,
            margin_bottom: edges.margin_bottom,
        }
    }

    fn measure_intrinsic(&self, ctx: &LayoutContext<'_>, node: NodeId) -> IntrinsicSizes {
        if ctx.is_visually_hidden_sr_only(node) {
            return IntrinsicSizes::default();
        }
        let style = ctx.styles.box_style(node);
        let inh = ctx.styles.inherited(node);
        let edges = BoxEdges::resolve(style, 0.0);
        if let Some(px_w) = style.width.to_px_raw() {
            let outer = px_w + edges.margin_left + edges.margin_right;
            return IntrinsicSizes {
                min_content: outer,
                max_content: outer,
            };
        }

        let spacing = if inh.border_collapse == BorderCollapse::Collapse {
            0.0
        } else {
            inh.border_spacing_px()
        };
        let parsed = collect_table_structure(ctx, node);
        let (col_min, col_max, _) = compute_column_metrics(ctx, &parsed);
        let h_sp = spacing * (parsed.num_cols as f32 + 1.0);
        let extra = edges.horizontal_pb() + edges.margin_left + edges.margin_right + h_sp;

        IntrinsicSizes {
            min_content: col_min.iter().sum::<f32>() + extra,
            max_content: col_max.iter().sum::<f32>() + extra,
        }
    }
}

fn has_centering_ancestor(ctx: &LayoutContext<'_>, node: NodeId) -> bool {
    let mut cur = ctx.dom.parent(node);
    while let Some(p) = cur {
        if ctx.dom.kind(p) != NodeKind::Element {
            break;
        }
        let tag = ctx.dom.tag(p);
        if tag == TagId::Center {
            return true;
        }
        if matches!(tag, TagId::Table | TagId::Td | TagId::Th | TagId::Body | TagId::Html) {
            break;
        }
        if ctx.styles.inherited(p).text_align != css::TextAlign::Center {
            break;
        }
        cur = ctx.dom.parent(p);
    }
    false
}

enum RawTableRow {
    Explicit(NodeId),
    Anonymous(Vec<NodeId>),
}

fn is_table_cell(ctx: &LayoutContext<'_>, node: NodeId) -> bool {
    matches!(ctx.dom.tag(node), TagId::Td | TagId::Th)
        || ctx.styles.box_style(node).display == Display::TableCell
}

fn collect_table_structure(ctx: &LayoutContext<'_>, table: NodeId) -> ParsedTable {
    let mut captions = Vec::new();
    let mut colgroups = Vec::new();
    let mut head_rows: Vec<RawTableRow> = Vec::new();
    let mut body_rows: Vec<RawTableRow> = Vec::new();
    let mut foot_rows: Vec<RawTableRow> = Vec::new();

    // Support an orphan `display: table-row` dispatched directly to `TableFC`.
    if ctx.styles.box_style(table).display == Display::TableRow || ctx.dom.tag(table) == TagId::Tr {
        body_rows.push(RawTableRow::Explicit(table));
    } else {
        let mut col_cursor = 0usize;
        let mut anon_cells: Vec<NodeId> = Vec::new();
        let flush_anon = |anon: &mut Vec<NodeId>, out: &mut Vec<RawTableRow>| {
            if !anon.is_empty() {
                out.push(RawTableRow::Anonymous(std::mem::take(anon)));
            }
        };

        for child in ctx.dom.children(table) {
            if ctx.dom.kind(child) != NodeKind::Element {
                continue;
            }
            let tag = ctx.dom.tag(child);
            if tag != TagId::Colgroup && tag != TagId::Col && ctx.is_not_rendered(child) {
                continue;
            }
            let c_style = ctx.styles.box_style(child);
            let disp = c_style.display;
            if is_table_cell(ctx, child) {
                anon_cells.push(child);
                continue;
            }
            flush_anon(&mut anon_cells, &mut body_rows);
            match tag {
                TagId::Caption => captions.push(child),
                TagId::Colgroup => {
                    let mut cols_in_group = 0;
                    for gc in ctx.dom.children(child) {
                        if ctx.dom.kind(gc) == NodeKind::Element && ctx.dom.tag(gc) == TagId::Col {
                            let span = ctx
                                .dom
                                .attr(gc, "span")
                                .and_then(|s| s.parse::<usize>().ok())
                                .unwrap_or(1)
                                .max(1);
                            cols_in_group += span;
                        }
                    }
                    if cols_in_group == 0 {
                        cols_in_group = ctx
                            .dom
                            .attr(child, "span")
                            .and_then(|s| s.parse::<usize>().ok())
                            .unwrap_or(1)
                            .max(1);
                    }
                    colgroups.push(ColGroupInfo {
                        start_col: col_cursor,
                        num_cols: cols_in_group,
                        style: *c_style,
                    });
                    col_cursor += cols_in_group;
                }
                TagId::Col => {
                    let span = ctx
                        .dom
                        .attr(child, "span")
                        .and_then(|s| s.parse::<usize>().ok())
                        .unwrap_or(1)
                        .max(1);
                    colgroups.push(ColGroupInfo {
                        start_col: col_cursor,
                        num_cols: span,
                        style: *c_style,
                    });
                    col_cursor += span;
                }
                TagId::Thead => collect_rows_from(ctx, child, &mut head_rows),
                TagId::Tbody => collect_rows_from(ctx, child, &mut body_rows),
                TagId::Tfoot => collect_rows_from(ctx, child, &mut foot_rows),
                TagId::Tr => body_rows.push(RawTableRow::Explicit(child)),
                _ if disp == Display::TableHeaderGroup => {
                    collect_rows_from(ctx, child, &mut head_rows)
                }
                _ if disp == Display::TableFooterGroup => {
                    collect_rows_from(ctx, child, &mut foot_rows)
                }
                _ if disp == Display::TableRowGroup => {
                    collect_rows_from(ctx, child, &mut body_rows)
                }
                _ if disp == Display::TableRow => body_rows.push(RawTableRow::Explicit(child)),
                _ if !c_style.is_out_of_flow_positioned() => anon_cells.push(child),
                _ => {}
            }
        }
        flush_anon(&mut anon_cells, &mut body_rows);
    }

    let mut all_rows = Vec::with_capacity(head_rows.len() + body_rows.len() + foot_rows.len());
    all_rows.extend(head_rows);
    all_rows.extend(body_rows);
    all_rows.extend(foot_rows);

    // Assign column indices while honoring `colspan` and `rowspan` occupancy.
    let mut rows = Vec::with_capacity(all_rows.len());
    let mut occupied: Vec<usize> = Vec::new(); // remaining rowspan per column
    let mut num_cols = 0usize;

    for raw_row in all_rows {
        let mut cells = Vec::new();
        let mut col = 0usize;

        let (row_node_opt, cell_candidates): (Option<NodeId>, Vec<NodeId>) = match raw_row {
            RawTableRow::Explicit(row_node) => (Some(row_node), ctx.dom.children(row_node).collect()),
            RawTableRow::Anonymous(direct_cells) => (None, direct_cells),
        };

        for cell_node in cell_candidates {
            if ctx.is_not_rendered(cell_node) || ctx.dom.kind(cell_node) != NodeKind::Element {
                continue;
            }
            if ctx.styles.box_style(cell_node).is_out_of_flow_positioned() {
                continue;
            }

            while col < occupied.len() && occupied[col] > 0 {
                col += 1;
            }

            let colspan = ctx
                .dom
                .attr_colspan(cell_node)
                .and_then(|s| s.trim().parse::<usize>().ok())
                .unwrap_or(1)
                .clamp(1, 64);
            let rowspan = ctx
                .dom
                .attr_rowspan(cell_node)
                .and_then(|s| s.trim().parse::<usize>().ok())
                .unwrap_or(1)
                .clamp(1, 64);

            let end_col = col + colspan;
            if occupied.len() < end_col {
                occupied.resize(end_col, 0);
            }
            if rowspan > 1 {
                for slot in &mut occupied[col..end_col] {
                    *slot = (*slot).max(rowspan);
                }
            }

            cells.push(TableCellInfo {
                node: cell_node,
                col_start: col,
                colspan,
                rowspan,
            });
            col = end_col;
            num_cols = num_cols.max(end_col);
        }

        // Decrement active rowspans for the next row.
        for slot in &mut occupied {
            *slot = slot.saturating_sub(1);
        }

        rows.push(TableRowInfo {
            node: row_node_opt,
            cells,
        });
    }

    ParsedTable {
        captions,
        colgroups,
        rows,
        num_cols,
    }
}

fn collect_rows_from(ctx: &LayoutContext<'_>, group: NodeId, out: &mut Vec<RawTableRow>) {
    let mut anon_cells: Vec<NodeId> = Vec::new();
    for child in ctx.dom.children(group) {
        if ctx.is_not_rendered(child) || ctx.dom.kind(child) != NodeKind::Element {
            continue;
        }
        if is_table_cell(ctx, child) {
            anon_cells.push(child);
            continue;
        }
        if !anon_cells.is_empty() {
            out.push(RawTableRow::Anonymous(std::mem::take(&mut anon_cells)));
        }
        if ctx.dom.tag(child) == TagId::Tr || ctx.styles.box_style(child).display == Display::TableRow
        {
            out.push(RawTableRow::Explicit(child));
        }
    }
    if !anon_cells.is_empty() {
        out.push(RawTableRow::Anonymous(anon_cells));
    }
}

fn compute_column_metrics(
    ctx: &LayoutContext<'_>,
    parsed: &ParsedTable,
) -> (Vec<f32>, Vec<f32>, Vec<Option<f32>>) {
    let n = parsed.num_cols;
    let mut col_min = vec![0.0f32; n];
    let mut col_max = vec![0.0f32; n];
    let mut col_pct: Vec<Option<f32>> = vec![None; n];

    // Pass 1: single-column cells (`colspan == 1`).
    for row in &parsed.rows {
        for cell in &row.cells {
            if cell.colspan != 1 {
                continue;
            }
            let c = cell.col_start;
            let style = ctx.styles.box_style(cell.node);
            if let Some(pct) = style.width.to_percent_raw() {
                col_pct[c] = Some(col_pct[c].unwrap_or(0.0).max(pct.clamp(0.0, 100.0)));
            }
            let intr = dispatch_measure_intrinsic(ctx, cell.node);
            col_min[c] = col_min[c].max(intr.min_content);
            col_max[c] = col_max[c].max(intr.max_content);
        }
    }

    // Pass 2: multi-column cells (`colspan > 1`) distribute deficit across spanned columns.
    for row in &parsed.rows {
        for cell in &row.cells {
            if cell.colspan <= 1 {
                continue;
            }
            let start = cell.col_start;
            let end = (start + cell.colspan).min(n);
            let span = end - start;
            if span == 0 {
                continue;
            }
            let intr = dispatch_measure_intrinsic(ctx, cell.node);
            let cur_min: f32 = col_min[start..end].iter().sum();
            if intr.min_content > cur_min {
                let extra = (intr.min_content - cur_min) / span as f32;
                for m in &mut col_min[start..end] {
                    *m += extra;
                }
            }
            let cur_max: f32 = col_max[start..end].iter().sum();
            if intr.max_content > cur_max {
                let extra = (intr.max_content - cur_max) / span as f32;
                for m in &mut col_max[start..end] {
                    *m += extra;
                }
            }
        }
    }

    for i in 0..n {
        if col_max[i] < col_min[i] {
            col_max[i] = col_min[i];
        }
    }

    (col_min, col_max, col_pct)
}

fn resolve_column_widths(
    col_min: &[f32],
    col_max: &[f32],
    col_pct: &[Option<f32>],
    avail: f32,
) -> Vec<f32> {
    let n = col_min.len();
    if n == 0 {
        return Vec::new();
    }

    // Incorporate percentage hints into target max widths.
    let mut target_max = col_max.to_vec();
    for i in 0..n {
        if let Some(pct) = col_pct[i] {
            let pct_px = avail * (pct / 100.0);
            target_max[i] = pct_px.max(col_min[i]);
        }
    }

    let sum_min: f32 = col_min.iter().sum();
    let sum_max: f32 = target_max.iter().sum();

    if avail <= sum_min || sum_min <= 0.0 && sum_max <= 0.0 {
        if sum_min <= 0.0 && avail > 0.0 {
            return vec![avail / n as f32; n];
        }
        return col_min.to_vec();
    }

    if avail >= sum_max {
        let extra = avail - sum_max;
        let mut out = target_max;
        if sum_max > 0.0 {
            for w in &mut out {
                *w += extra * (*w / sum_max);
            }
        } else {
            let share = extra / n as f32;
            for w in &mut out {
                *w += share;
            }
        }
        return out;
    }

    // Interpolate between `col_min` and `target_max`.
    let denom = (sum_max - sum_min).max(1.0);
    let ratio = ((avail - sum_min) / denom).clamp(0.0, 1.0);
    (0..n)
        .map(|i| col_min[i] + (target_max[i] - col_min[i]) * ratio)
        .collect()
}

fn shift_draw_cmds(cmds: &mut [DrawCmd], dy: f32) {
    for cmd in cmds {
        match cmd {
            DrawCmd::FillRect { rect, .. }
            | DrawCmd::BackgroundImage { rect, .. }
            | DrawCmd::BorderRect { rect, .. }
            | DrawCmd::DrawImage { rect, .. }
            | DrawCmd::DrawSvg { rect, .. }
            | DrawCmd::PushClip { rect }
            | DrawCmd::PushRoundedClip { rect, .. } => {
                rect[1] += dy;
            }
            DrawCmd::DrawText { y, baseline, .. } => {
                *y += dy;
                *baseline += dy;
            }
            DrawCmd::DrawLine { y1, y2, .. } => {
                *y1 += dy;
                *y2 += dy;
            }
            DrawCmd::PopClip | DrawCmd::PopRoundedClip => {}
        }
    }
}
