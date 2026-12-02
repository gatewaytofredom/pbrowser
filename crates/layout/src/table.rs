//! Table Formatting Context (`TableFC`): `<table>`, `<caption>`, `<thead>`, `<tbody>`,
//! `<tfoot>`, `<tr>`, `<th>`, `<td>`.
//!
//! Supports CSS 2.1 auto column width calculation (min-content, max-content, explicit px/%,
//! `colspan`, `rowspan` slot reservation), `border-spacing` / `border-collapse`, `cellpadding`,
//! vertical alignment (`valign`), row/cell backgrounds, borders, and `margin: 0 auto` centering.

use core_arena::{NodeId, NodeKind, TagId};
use css::{
    BorderCollapse, BorderStyle, BoxSizing, BoxStyle, Color, Display, Overflow, Position,
    VerticalAlign, Visibility,
};

use crate::block::layout_block_children_with_abs_and_slices;
use crate::display_list::DrawCmd;
use crate::fc::{
    BoxEdges, ClosedClipState, DeferredFixedEntry, DeferredFixedTarget, FlattenedItem,
    FormattingContext, IntrinsicSizes, LayoutConstraints, LayoutContext, LayoutOutput,
    MAX_LAYOUT_DEPTH, apply_opacity, apply_sticky_offset, apply_subtree_opacity,
    begin_container_clip, clamp_intrinsic_sizes, clamp_rects_to_clip, clamp_width,
    close_container_clip_layout,
    collect_flattened_items, dispatch_layout, dispatch_measure_intrinsic, end_container_clip,
    layout_abspos_child, layout_deferred_fixed_entry, resolve_content_width,
    resolve_definite_content_height, resolve_final_content_height, sort_clipped_stacking_context,
    sort_display_list_by_stacking, stacking_key, translate_layout_range, translate_subrange,
    update_closed_clip_height_and_clamp,
};
use crate::pseudo::{
    is_pseudo_rendered, layout_pseudo_box, measure_pseudo_intrinsic, pseudo_stacking_key,
};

/// For a floated element wrapped in an anonymous table cell (CSS 2.1 §17.2.1), returns the
/// margin-box x and the shrink-to-fit border-box width (§10.3.5) that place it against the
/// cell's left or right edge. Non-floats keep the cell's full width: `(cell_x, None)`.
fn anonymous_cell_float_box(
    ctx: &LayoutContext<'_>,
    node: NodeId,
    cell_x: f32,
    cell_w: f32,
) -> (f32, Option<f32>) {
    let style = ctx.styles.box_style(node);
    if style.float == css::Float::None {
        return (cell_x, None);
    }
    let edges = BoxEdges::resolve(style, cell_w);
    let margins = edges.margin_left + edges.margin_right;
    let border_w = match resolve_content_width(style, &edges, cell_w) {
        Some(content_w) => content_w + edges.horizontal_pb(),
        None => {
            let intr = dispatch_measure_intrinsic(ctx, node);
            // Intrinsic sizes include margins; the available border-box width excludes them.
            let avail = (cell_w - margins).max(0.0);
            (intr.max_content - margins).min(avail).max(intr.min_content - margins).max(0.0)
        }
    };
    let x = if style.float == css::Float::Right { cell_x + cell_w - border_w - margins } else { cell_x };
    (x, Some(border_w))
}

/// Table formatting context implementation.
#[derive(Copy, Clone, Debug, Default)]
pub struct TableFC;

#[derive(Copy, Clone, Debug)]
enum TableCellContent {
    Node(NodeId),
    Pseudo { owner: NodeId, is_before: bool },
}

#[derive(Clone, Debug)]
struct TableCellInfo {
    content: TableCellContent,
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
    /// `true` for a `<col>` element, `false` for a `<colgroup>`.
    is_col: bool,
}

struct ParsedTable {
    captions: Vec<NodeId>,
    /// `width` of each `<col>` (or childless `<colgroup>`): `(start_col, span, width)`.
    col_specs: Vec<(usize, usize, css::CompactLength)>,
    colgroups: Vec<ColGroupInfo>,
    rows: Vec<TableRowInfo>,
    num_cols: usize,
}

struct LaidCell {
    node: Option<NodeId>,
    /// `[top, bottom]` the cell background leaves for its winning collapsed borders, counting
    /// only visible winners (0 when the separate model applies).
    bg_inset: [f32; 2],
    is_explicit_cell: bool,
    box_slot: usize,
    bg_idx: Option<usize>,
    border_idx: Option<usize>,
    /// Number of consecutive `BorderRect` commands starting at `border_idx` (one per side in
    /// the collapsing model).
    border_cmds: usize,
    outline_idx: Option<usize>,
    cell_cmd_start: usize,
    content_cmd_start: usize,
    content_cmd_end: usize,
    content_box_start: usize,
    content_box_end: usize,
    cell_x: f32,
    cell_w: f32,
    natural_h: f32,
    /// Row-pitch contribution of the cell: `natural_h` in the separate model, and the
    /// content plus the grid-border parts that lie inside the cell in the collapsing model.
    pitch_req: f32,
    baseline_dy: f32,
    valign: VerticalAlign,
    establishes_cb: bool,
    has_transform: bool,
    cell_is_sc: bool,
    cell_opacity: u8,
    cell_sc_key: (i8, i32),
    cell_order: usize,
    border: [f32; 4],
    abs_children: Vec<(NodeId, f32, f32, usize)>,
    cell_local_slices: Vec<(usize, usize, i8, i32, usize)>,
    sc_deferred: Vec<DeferredFixedEntry>,
    clip_info: Option<ClosedClipState>,
}

struct PendingRowspanCell {
    lc: LaidCell,
    end_row: usize,
    start_y: f32,
}

// Element types that can supply a border on a collapsed grid edge (CSS 2.1 §17.6.2.1), ranked
// in precedence order: a higher value wins when width and style tie.
const ORIGIN_TABLE: u8 = 0;
const ORIGIN_COLGROUP: u8 = 1;
const ORIGIN_COLUMN: u8 = 2;
const ORIGIN_ROW: u8 = 4;
const ORIGIN_CELL: u8 = 5;

/// One border offered for a collapsed grid edge.
#[derive(Copy, Clone, Debug)]
struct EdgeCandidate {
    style: BorderStyle,
    width: f32,
    color: Color,
    origin: u8,
    /// `0` for the element on the left/top side of the grid line, `1` for the right/bottom side.
    pos: u8,
}

/// The border that won a collapsed grid edge. `width` is zero when nothing is drawn.
#[derive(Copy, Clone, Debug)]
struct CollapsedEdge {
    width: f32,
    style: BorderStyle,
    color: Color,
    origin: u8,
    pos: u8,
}

impl Default for CollapsedEdge {
    fn default() -> Self {
        Self {
            width: 0.0,
            style: BorderStyle::None,
            color: Color::BLACK,
            origin: ORIGIN_TABLE,
            pos: 0,
        }
    }
}

/// Collapsing-border-model grid (CSS 2.1 §17.6.2): the winning border on every grid edge, and
/// the widths that each grid line occupies. A grid line of width `w` covers `grid_start(w)`
/// before its coordinate and `grid_end(w)` after it.
struct CollapseGrid {
    /// `vwin[r][c]`: winner on vertical grid line `c` (`0..=num_cols`) in row `r`.
    vwin: Vec<Vec<CollapsedEdge>>,
    /// `hwin[r][c]`: winner on horizontal grid line `r` (`0..=rows`) in column `c`.
    hwin: Vec<Vec<CollapsedEdge>>,
    /// Widest winner on each vertical grid line.
    vline: Vec<f32>,
    /// Widest winner on each horizontal grid line.
    hline: Vec<f32>,
}

impl CollapseGrid {
    fn vline(&self, c: usize) -> f32 {
        self.vline.get(c).copied().unwrap_or(0.0)
    }

    fn hline(&self, r: usize) -> f32 {
        self.hline.get(r).copied().unwrap_or(0.0)
    }

    fn vedge(&self, r: usize, c: usize) -> CollapsedEdge {
        self.vwin.get(r).and_then(|row| row.get(c)).copied().unwrap_or_default()
    }

    fn hedge(&self, r: usize, c: usize) -> CollapsedEdge {
        self.hwin.get(r).and_then(|row| row.get(c)).copied().unwrap_or_default()
    }
}

/// Part of a collapsed grid border that lies before its grid line (above or left of it). Odd
/// widths give the extra pixel to the start side, so edges stay on whole pixels.
fn grid_start(w: f32) -> f32 {
    ((w + 1.0) * 0.5).floor()
}

/// Content-box width of a table from its `width`, honouring the computed `box-sizing`.
/// The UA sets `box-sizing: border-box` on `<table>`, so there the width includes border
/// and padding; `display: table` elements follow their own box-sizing.
fn table_content_width(style: &BoxStyle, edges: &BoxEdges, raw: f32) -> f32 {
    match style.box_sizing {
        BoxSizing::ContentBox => raw,
        BoxSizing::BorderBox => (raw - edges.horizontal_pb()).max(0.0),
    }
}

/// Part of a collapsed grid border that lies after its grid line (below or right of it).
fn grid_end(w: f32) -> f32 {
    w - grid_start(w)
}

/// Precedence order of border styles when widths tie (CSS 2.1 §17.6.2.1).
fn border_style_rank(style: BorderStyle) -> u8 {
    match style {
        BorderStyle::Double => 8,
        BorderStyle::Solid => 7,
        BorderStyle::Dashed => 6,
        BorderStyle::Dotted => 5,
        BorderStyle::Ridge => 4,
        BorderStyle::Outset => 3,
        BorderStyle::Groove => 2,
        BorderStyle::Inset => 1,
        _ => 0,
    }
}

/// True when `a` beats `b` on a shared grid edge: wider wins, then the style rank, then the
/// element type (cell > row > column > column group > table), then the left/top element.
fn collapsed_candidate_beats(a: &EdgeCandidate, b: &EdgeCandidate) -> bool {
    if a.width != b.width {
        return a.width > b.width;
    }
    let (ra, rb) = (border_style_rank(a.style), border_style_rank(b.style));
    if ra != rb {
        return ra > rb;
    }
    if a.origin != b.origin {
        return a.origin > b.origin;
    }
    a.pos < b.pos
}

/// Resolves the border of one collapsed grid edge (CSS 2.1 §17.6.2.1). A `hidden` candidate
/// suppresses the border outright; otherwise the widest, then the strongest style, wins.
fn resolve_collapsed_edge(cands: &[EdgeCandidate]) -> CollapsedEdge {
    if let Some(h) = cands.iter().find(|c| c.style == BorderStyle::Hidden) {
        return CollapsedEdge {
            width: 0.0,
            style: BorderStyle::Hidden,
            color: h.color,
            origin: h.origin,
            pos: h.pos,
        };
    }
    let mut best: Option<&EdgeCandidate> = None;
    for c in cands {
        best = match best {
            Some(b) if !collapsed_candidate_beats(c, b) => Some(b),
            _ => Some(c),
        };
    }
    match best {
        Some(b) if b.width > 0.0 && b.style.is_visible() => CollapsedEdge {
            width: b.width,
            style: b.style,
            color: b.color,
            origin: b.origin,
            pos: b.pos,
        },
        _ => CollapsedEdge::default(),
    }
}

/// Drops rows that take no space in the collapsing model: no cells, no explicit height, and no
/// rowspan reaching into them. Such a row would add a grid line that duplicates its neighbour's,
/// so the table would start one line lower than the same table without the row.
fn drop_empty_collapsed_rows(ctx: &LayoutContext<'_>, parsed: &mut ParsedTable) {
    let rows = parsed.rows.len();
    let mut covered = vec![false; rows];
    for (r, row) in parsed.rows.iter().enumerate() {
        for cell in &row.cells {
            for c in covered.iter_mut().take((r + cell.rowspan.max(1)).min(rows)).skip(r + 1) {
                *c = true;
            }
        }
    }
    let mut idx = 0;
    parsed.rows.retain(|row| {
        let i = idx;
        idx += 1;
        if !row.cells.is_empty() || covered[i] {
            return true;
        }
        let height = row
            .node
            .map(|n| ctx.styles.box_style(n).height.to_px_raw().unwrap_or(0.0))
            .unwrap_or(0.0);
        height > 0.0
    });
}

/// Builds the collapsing-border grid for a table. Cells are placed on the slot grid so that
/// spanned interior edges carry no border; every remaining edge is resolved against the
/// cells, rows, columns, column groups and table that touch it.
fn build_collapse_grid(ctx: &LayoutContext<'_>, parsed: &ParsedTable, table: &BoxStyle) -> CollapseGrid {
    let rows = parsed.rows.len();
    let cols = parsed.num_cols;

    // owner[r][c]: (row, cell index) of the cell covering slot (r, c).
    let mut owner: Vec<Vec<Option<(usize, usize)>>> = vec![vec![None; cols]; rows];
    let mut cell_styles: Vec<Vec<BoxStyle>> = Vec::with_capacity(rows);
    for (r, row) in parsed.rows.iter().enumerate() {
        let mut styles = Vec::with_capacity(row.cells.len());
        for (i, cell) in row.cells.iter().enumerate() {
            styles.push(cell_box_style(ctx, cell.content).unwrap_or_default());
            let end_row = (r + cell.rowspan.max(1)).min(rows);
            let start_col = cell.col_start.min(cols);
            let end_col = (cell.col_start + cell.colspan.max(1)).min(cols);
            for orow in &mut owner[r..end_row] {
                for slot in &mut orow[start_col..end_col] {
                    *slot = Some((r, i));
                }
            }
        }
        cell_styles.push(styles);
    }
    let row_styles: Vec<BoxStyle> = parsed
        .rows
        .iter()
        .map(|row| row.node.map(|n| *ctx.styles.box_style(n)).unwrap_or_default())
        .collect();

    let mut vwin = vec![vec![CollapsedEdge::default(); cols + 1]; rows];
    for (r, vrow) in vwin.iter_mut().enumerate() {
        for (c, slot) in vrow.iter_mut().enumerate() {
            let left = if c > 0 { owner[r][c - 1] } else { None };
            let right = if c < cols { owner[r][c] } else { None };
            if left.is_some() && left == right {
                continue;
            }
            let mut cands: Vec<EdgeCandidate> = Vec::with_capacity(6);
            if let Some((lr, li)) = left {
                let s = &cell_styles[lr][li];
                cands.push(EdgeCandidate {
                    style: s.border_style[BoxStyle::RIGHT],
                    width: s.border_right_px(),
                    color: s.border_color,
                    origin: ORIGIN_CELL,
                    pos: 0,
                });
            }
            if let Some((rr, ri)) = right {
                let s = &cell_styles[rr][ri];
                cands.push(EdgeCandidate {
                    style: s.border_style[BoxStyle::LEFT],
                    width: s.border_left_px(),
                    color: s.border_color,
                    origin: ORIGIN_CELL,
                    pos: 1,
                });
            }
            let rs = &row_styles[r];
            if right.is_some() && c == 0 {
                cands.push(EdgeCandidate {
                    style: rs.border_style[BoxStyle::LEFT],
                    width: rs.border_left_px(),
                    color: rs.border_color,
                    origin: ORIGIN_ROW,
                    pos: 1,
                });
            }
            if left.is_some() && c == cols {
                cands.push(EdgeCandidate {
                    style: rs.border_style[BoxStyle::RIGHT],
                    width: rs.border_right_px(),
                    color: rs.border_color,
                    origin: ORIGIN_ROW,
                    pos: 0,
                });
            }
            for g in &parsed.colgroups {
                if g.num_cols == 0 {
                    continue;
                }
                let origin = if g.is_col { ORIGIN_COLUMN } else { ORIGIN_COLGROUP };
                if right.is_some() && g.start_col == c {
                    cands.push(EdgeCandidate {
                        style: g.style.border_style[BoxStyle::LEFT],
                        width: g.style.border_left_px(),
                        color: g.style.border_color,
                        origin,
                        pos: 1,
                    });
                }
                if left.is_some() && g.start_col + g.num_cols == c {
                    cands.push(EdgeCandidate {
                        style: g.style.border_style[BoxStyle::RIGHT],
                        width: g.style.border_right_px(),
                        color: g.style.border_color,
                        origin,
                        pos: 0,
                    });
                }
            }
            if right.is_some() && c == 0 {
                cands.push(EdgeCandidate {
                    style: table.border_style[BoxStyle::LEFT],
                    width: table.border_left_px(),
                    color: table.border_color,
                    origin: ORIGIN_TABLE,
                    pos: 1,
                });
            }
            if left.is_some() && c == cols {
                cands.push(EdgeCandidate {
                    style: table.border_style[BoxStyle::RIGHT],
                    width: table.border_right_px(),
                    color: table.border_color,
                    origin: ORIGIN_TABLE,
                    pos: 0,
                });
            }
            *slot = resolve_collapsed_edge(&cands);
        }
    }

    let mut hwin = vec![vec![CollapsedEdge::default(); cols]; rows + 1];
    for (r, hrow) in hwin.iter_mut().enumerate() {
        for (c, slot) in hrow.iter_mut().enumerate() {
            let top = if r > 0 { owner[r - 1][c] } else { None };
            let bottom = if r < rows { owner[r][c] } else { None };
            if top.is_some() && top == bottom {
                continue;
            }
            let mut cands: Vec<EdgeCandidate> = Vec::with_capacity(6);
            if let Some((tr, ti)) = top {
                let s = &cell_styles[tr][ti];
                cands.push(EdgeCandidate {
                    style: s.border_style[BoxStyle::BOTTOM],
                    width: s.border_bottom_px(),
                    color: s.border_color,
                    origin: ORIGIN_CELL,
                    pos: 0,
                });
            }
            if let Some((br, bi)) = bottom {
                let s = &cell_styles[br][bi];
                cands.push(EdgeCandidate {
                    style: s.border_style[BoxStyle::TOP],
                    width: s.border_top_px(),
                    color: s.border_color,
                    origin: ORIGIN_CELL,
                    pos: 1,
                });
            }
            // A row's top/bottom border applies to the cells that start in that row.
            if let Some((br, _)) = bottom
                && br == r
            {
                let rs = &row_styles[r];
                cands.push(EdgeCandidate {
                    style: rs.border_style[BoxStyle::TOP],
                    width: rs.border_top_px(),
                    color: rs.border_color,
                    origin: ORIGIN_ROW,
                    pos: 1,
                });
            }
            if let Some((tr, _)) = top
                && tr + 1 == r
            {
                let rs = &row_styles[r - 1];
                cands.push(EdgeCandidate {
                    style: rs.border_style[BoxStyle::BOTTOM],
                    width: rs.border_bottom_px(),
                    color: rs.border_color,
                    origin: ORIGIN_ROW,
                    pos: 0,
                });
            }
            // Column and column-group borders also reach the table's top and bottom edges.
            if r == 0 || r == rows {
                for g in &parsed.colgroups {
                    if g.num_cols == 0 || c < g.start_col || c >= g.start_col + g.num_cols {
                        continue;
                    }
                    let origin = if g.is_col { ORIGIN_COLUMN } else { ORIGIN_COLGROUP };
                    if r == 0 && bottom.is_some() {
                        cands.push(EdgeCandidate {
                            style: g.style.border_style[BoxStyle::TOP],
                            width: g.style.border_top_px(),
                            color: g.style.border_color,
                            origin,
                            pos: 1,
                        });
                    }
                    if r == rows && top.is_some() {
                        cands.push(EdgeCandidate {
                            style: g.style.border_style[BoxStyle::BOTTOM],
                            width: g.style.border_bottom_px(),
                            color: g.style.border_color,
                            origin,
                            pos: 0,
                        });
                    }
                }
            }
            if r == 0 && bottom.is_some() {
                cands.push(EdgeCandidate {
                    style: table.border_style[BoxStyle::TOP],
                    width: table.border_top_px(),
                    color: table.border_color,
                    origin: ORIGIN_TABLE,
                    pos: 1,
                });
            }
            if r == rows && top.is_some() {
                cands.push(EdgeCandidate {
                    style: table.border_style[BoxStyle::BOTTOM],
                    width: table.border_bottom_px(),
                    color: table.border_color,
                    origin: ORIGIN_TABLE,
                    pos: 0,
                });
            }
            *slot = resolve_collapsed_edge(&cands);
        }
    }

    let vline = (0..=cols)
        .map(|c| vwin.iter().map(|row| row[c].width).fold(0.0f32, f32::max))
        .collect();
    let hline = hwin
        .iter()
        .map(|row| row.iter().map(|e| e.width).fold(0.0f32, f32::max))
        .collect();
    CollapseGrid { vwin, hwin, vline, hline }
}

/// Table edges for layout in the collapsing model: the table's border-box holds only the part of
/// each outer grid border that lies outside the grid line; the rest lies inside the table.
fn collapsed_table_edges(mut edges: BoxEdges, grid: &CollapseGrid, rows: usize, cols: usize) -> BoxEdges {
    edges.border = [
        grid_start(grid.hline(0)),
        grid_end(grid.vline(cols)),
        grid_end(grid.hline(rows)),
        grid_start(grid.vline(0)),
    ];
    edges
}

/// Which sides of the table box the table itself paints in the collapsing model: only the
/// sides where the table's own border won the grid edge (others are painted by the cells).
fn collapsed_table_sides(grid: &CollapseGrid, rows: usize, cols: usize) -> [Option<CollapsedEdge>; 4] {
    let pick = |e: CollapsedEdge| (e.origin == ORIGIN_TABLE && e.width > 0.0).then_some(e);
    [
        pick(grid.hedge(0, 0)),
        pick(grid.vedge(0, cols)),
        pick(grid.hedge(rows, 0)),
        pick(grid.vedge(0, 0)),
    ]
}

/// Which sides of a cell it paints in the collapsing model. A winning cell border is painted
/// only by its owner; a table border is never painted by a cell; other winners (row, column,
/// column group) are painted by the cell touching them.
fn collapsed_cell_side(e: CollapsedEdge, own_pos: u8) -> Option<CollapsedEdge> {
    if e.width <= 0.0 || !e.style.is_visible() || e.origin == ORIGIN_TABLE {
        return None;
    }
    if e.origin == ORIGIN_CELL && e.pos != own_pos {
        return None;
    }
    Some(e)
}

/// Pushes one `BorderRect` per painted side (each carrying only that side's width, style and
/// colour). Returns the index of the first command and how many were pushed.
fn push_collapsed_side_cmds(
    ctx: &mut LayoutContext<'_>,
    rect: [f32; 4],
    sides: [Option<CollapsedEdge>; 4],
    opacity: u8,
    border_radius: [u8; 4],
) -> (Option<usize>, usize) {
    let start = ctx.arena.display_list.len();
    for (s, side) in sides.iter().enumerate() {
        let Some(e) = side else { continue };
        let mut widths = [0.0f32; 4];
        let mut styles = [BorderStyle::None; 4];
        widths[s] = e.width;
        styles[s] = e.style;
        ctx.arena.display_list.push(DrawCmd::BorderRect {
            rect,
            widths,
            styles,
            color: apply_opacity(e.color, opacity),
            border_radius,
        });
    }
    let count = ctx.arena.display_list.len() - start;
    ((count > 0).then_some(start), count)
}

fn shift_laid_cell(c: &mut LaidCell, cut: usize, delta: usize) {
    if c.cell_cmd_start >= cut {
        c.cell_cmd_start -= delta;
    }
    if let Some(idx) = &mut c.bg_idx
        && *idx >= cut
    {
        *idx -= delta;
    }
    if let Some(idx) = &mut c.border_idx
        && *idx >= cut
    {
        *idx -= delta;
    }
    if let Some(idx) = &mut c.outline_idx
        && *idx >= cut
    {
        *idx -= delta;
    }
    if let Some(ci) = &mut c.clip_info {
        if ci.clip_cmd_idx >= cut {
            ci.clip_cmd_idx -= delta;
        }
        if ci.clip_pop_idx >= cut {
            ci.clip_pop_idx -= delta;
        }
    }
    if c.content_cmd_start >= cut {
        c.content_cmd_start -= delta;
    }
    if c.content_cmd_end >= cut {
        c.content_cmd_end -= delta;
    }
    for (s, e, _, _, _) in &mut c.cell_local_slices {
        if *s >= cut {
            *s -= delta;
            *e -= delta;
        }
    }
}

fn shift_table_command_indices(
    cut: usize,
    delta: usize,
    table_paint_slices: &mut [(usize, usize, i8, i32, usize)],
    laid_cells: &mut std::collections::VecDeque<(LaidCell, usize)>,
    pending_rowspans: &mut [PendingRowspanCell],
) {
    if delta == 0 {
        return;
    }
    for (s, e, _, _, _) in table_paint_slices.iter_mut() {
        if *s >= cut {
            *s -= delta;
            *e -= delta;
        }
    }
    for (c, _) in laid_cells.iter_mut() {
        shift_laid_cell(c, cut, delta);
    }
    for p in pending_rowspans.iter_mut() {
        shift_laid_cell(&mut p.lc, cut, delta);
    }
}

#[allow(clippy::too_many_arguments)]
fn finalize_table_cell(
    ctx: &mut LayoutContext<'_>,
    mut lc: LaidCell,
    cell_y: f32,
    cell_h: f32,
    prev_cb: [f32; 4],
    active_fixed_cb: Option<[f32; 4]>,
    est_table_cb: [f32; 4],
    table_establishes_cb: bool,
    table_has_transform: bool,
    table_paint_slices: &mut Vec<(usize, usize, i8, i32, usize)>,
    table_contained_abs: &mut Vec<(NodeId, f32, f32, usize)>,
    table_escaping_abs: &mut Vec<(NodeId, f32, f32, bool, usize)>,
    laid_cells: &mut std::collections::VecDeque<(LaidCell, usize)>,
    pending_rowspans: &mut [PendingRowspanCell],
) {
    if let Some(cell_node) = lc.node
        && lc.is_explicit_cell
    {
        let cell_rect = [lc.cell_x, cell_y, lc.cell_w, cell_h];
        ctx.arena.rects[lc.box_slot] = cell_rect;
        ctx.arena.record_node_rect(cell_node, cell_rect);
    }

    if let Some(idx) = lc.bg_idx
        && let DrawCmd::FillRect { rect, .. } = &mut ctx.arena.display_list[idx]
    {
        if lc.bg_inset[0] + lc.bg_inset[1] > 0.0 {
            let top = (cell_y + lc.bg_inset[0]).round();
            let bottom = (cell_y + cell_h - lc.bg_inset[1]).round();
            rect[1] = top;
            rect[3] = (bottom - top).max(0.0);
        } else {
            rect[3] = cell_h;
        }
    }
    if let Some(idx) = lc.border_idx {
        for cmd in &mut ctx.arena.display_list[idx..idx + lc.border_cmds] {
            if let DrawCmd::BorderRect { rect, .. } = cmd {
                rect[3] = cell_h;
            }
        }
    }
    if let Some(idx) = lc.outline_idx
        && let DrawCmd::OutlineRect { rect, .. } = &mut ctx.arena.display_list[idx]
    {
        rect[3] = cell_h;
    }

    let extra_v = (cell_h - lc.natural_h).max(0.0);
    let dy = match lc.valign {
        VerticalAlign::Top => 0.0,
        VerticalAlign::Bottom => extra_v,
        VerticalAlign::Middle => extra_v * 0.5,
        VerticalAlign::Baseline => lc.baseline_dy.min(extra_v),
        _ => 0.0,
    };
    let shifted = (lc.valign == VerticalAlign::Baseline && dy > 0.01) || dy > 0.5;
    if shifted {
        translate_subrange(
            &mut ctx.arena,
            lc.content_box_start..lc.content_box_end,
            lc.content_cmd_start..lc.content_cmd_end,
            0.0,
            dy,
        );
        for df in &mut lc.sc_deferred {
            df.static_pos.1 += dy;
        }
    }

    let static_dy = if shifted { dy } else { 0.0 };
    let cell_cb = [
        lc.cell_x + lc.border[BoxStyle::LEFT],
        cell_y + lc.border[BoxStyle::TOP],
        (lc.cell_w - lc.border[BoxStyle::LEFT] - lc.border[BoxStyle::RIGHT]).max(0.0),
        (cell_h - lc.border[BoxStyle::TOP] - lc.border[BoxStyle::BOTTOM]).max(0.0),
    ];

    let eff_clip_opt = lc.clip_info.as_ref().map(|ci| {
        let pad_h = (cell_h - lc.border[BoxStyle::TOP] - lc.border[BoxStyle::BOTTOM]).max(0.0);
        update_closed_clip_height_and_clamp(
            ctx,
            ci,
            pad_h,
            lc.content_box_start..lc.content_box_end,
        )
    });

    let td_translate = lc
        .node
        .filter(|_| lc.has_transform)
        .and_then(|cell_node| ctx.styles.transform(cell_node))
        .map(|t| {
            (
                t.translate_x.resolve_or_zero(lc.cell_w),
                t.translate_y.resolve_or_zero(cell_h),
            )
        })
        .filter(|&(dx, dy)| dx.abs() > 0.01 || dy.abs() > 0.01);

    if lc.cell_is_sc {
        if lc.cell_opacity == 0 {
            let old_end = lc
                .clip_info
                .as_ref()
                .map(|ci| ci.clip_pop_idx + 1)
                .unwrap_or(lc.content_cmd_end);
            if old_end > lc.cell_cmd_start {
                let old_len = old_end - lc.cell_cmd_start;
                ctx.arena.display_list.drain(lc.cell_cmd_start..old_end);
                shift_table_command_indices(
                    old_end,
                    old_len,
                    table_paint_slices,
                    laid_cells,
                    pending_rowspans,
                );
            }
            if let Some((tx, ty)) = td_translate
                && lc.is_explicit_cell
            {
                translate_subrange(&mut ctx.arena, lc.box_slot..lc.content_box_end, 0..0, tx, ty);
            }
            return;
        }

        ctx.stacking_frames.push(lc.sc_deferred);
        let abs_base = ctx.arena.display_list.len();
        let abs_box_start = ctx.arena.rects.len();
        let mut clipped_abs_slices: Vec<(usize, usize, i8, i32, usize)> = Vec::new();
        let mut unclipped_slices: Vec<(usize, usize, i8, i32, usize)> = Vec::new();
        for (abs_child, sx, sy, order) in lc.abs_children {
            let c_pos = ctx.styles.box_style(abs_child).position;
            let c_is_fixed = c_pos == Position::Fixed;
            if lc.establishes_cb && (!c_is_fixed || lc.has_transform) {
                let saved_cb = ctx.containing_block;
                let saved_fcb = ctx.fixed_cb;
                ctx.containing_block = cell_cb;
                if lc.has_transform {
                    ctx.fixed_cb = Some(cell_cb);
                }
                let child_box_start = ctx.arena.rects.len();
                let abs_start = ctx.arena.display_list.len();
                layout_abspos_child(ctx, abs_child, cell_cb, (sx, sy + static_dy));
                let abs_end = ctx.arena.display_list.len();
                let child_box_end = ctx.arena.rects.len();
                if let Some(ec) = eff_clip_opt {
                    clamp_rects_to_clip(&mut ctx.arena, child_box_start..child_box_end, ec);
                }
                if abs_end > abs_start {
                    let (layer, z) = stacking_key(ctx, abs_child, false);
                    clipped_abs_slices.push((abs_start, abs_end, layer, z, order));
                }
                ctx.containing_block = saved_cb;
                ctx.fixed_cb = saved_fcb;
            } else if c_is_fixed {
                if let Some(fcb) = active_fixed_cb {
                    let saved_cb = ctx.containing_block;
                    let saved_fcb = ctx.fixed_cb;
                    ctx.containing_block = fcb;
                    ctx.fixed_cb = Some(fcb);
                    let abs_start = ctx.arena.display_list.len();
                    layout_abspos_child(ctx, abs_child, fcb, (sx, sy + static_dy));
                    let abs_end = ctx.arena.display_list.len();
                    if abs_end > abs_start {
                        let (layer, z) = stacking_key(ctx, abs_child, false);
                        unclipped_slices.push((abs_start, abs_end, layer, z, order));
                    }
                    ctx.containing_block = saved_cb;
                    ctx.fixed_cb = saved_fcb;
                } else {
                    let (layer, z_index) = stacking_key(ctx, abs_child, false);
                    ctx.push_deferred_fixed(DeferredFixedEntry {
                        target: DeferredFixedTarget::Node(abs_child),
                        static_pos: (sx, sy + static_dy),
                        layer,
                        z_index,
                        order,
                    });
                }
            } else {
                let cb = if table_establishes_cb {
                    est_table_cb
                } else {
                    prev_cb
                };
                let saved_cb = ctx.containing_block;
                let saved_fcb = ctx.fixed_cb;
                ctx.containing_block = cb;
                ctx.fixed_cb = active_fixed_cb;
                let abs_start = ctx.arena.display_list.len();
                layout_abspos_child(ctx, abs_child, cb, (sx, sy + static_dy));
                let abs_end = ctx.arena.display_list.len();
                if abs_end > abs_start {
                    let (layer, z) = stacking_key(ctx, abs_child, false);
                    unclipped_slices.push((abs_start, abs_end, layer, z, order));
                }
                ctx.containing_block = saved_cb;
                ctx.fixed_cb = saved_fcb;
            }
        }
        let cell_sc_deferred = ctx.pop_stacking_scope();
        for df in cell_sc_deferred {
            layout_deferred_fixed_entry(ctx, df, &mut unclipped_slices);
        }
        let abs_end = ctx.arena.display_list.len();
        let abs_box_end = ctx.arena.rects.len();

        if lc.cell_opacity < 255 {
            if lc.content_cmd_end > lc.content_cmd_start {
                apply_subtree_opacity(
                    &mut ctx.arena.display_list[lc.content_cmd_start..lc.content_cmd_end],
                    lc.cell_opacity,
                );
            }
            if abs_end > abs_base {
                apply_subtree_opacity(
                    &mut ctx.arena.display_list[abs_base..abs_end],
                    lc.cell_opacity,
                );
            }
        }

        let final_range = if let Some(mut ci) = lc.clip_info {
            if abs_end == abs_base {
                if lc.cell_local_slices.len() > 1
                    && lc
                        .cell_local_slices
                        .windows(2)
                        .any(|w| (w[0].2, w[0].3, w[0].4) > (w[1].2, w[1].3, w[1].4))
                {
                    lc.cell_local_slices
                        .sort_by_key(|&(_, _, layer, z, order)| (layer, z, order));
                    let old_content_len = lc.content_cmd_end - lc.content_cmd_start;
                    let mut reordered = Vec::with_capacity(old_content_len);
                    for &(s, e, _, _, _) in &lc.cell_local_slices {
                        if e > s {
                            reordered.extend(ctx.arena.display_list[s..e].iter().cloned());
                        }
                    }
                    let new_content_len = reordered.len();
                    ctx.arena
                        .display_list
                        .splice(lc.content_cmd_start..lc.content_cmd_end, reordered);
                    if old_content_len > new_content_len {
                        let diff = old_content_len - new_content_len;
                        shift_table_command_indices(
                            lc.content_cmd_end,
                            diff,
                            table_paint_slices,
                            laid_cells,
                            pending_rowspans,
                        );
                        lc.content_cmd_end -= diff;
                        ci.clip_pop_idx -= diff;
                    }
                }
                lc.cell_cmd_start..(ci.clip_pop_idx + 1)
            } else {
                let old_cell_end = ci.clip_pop_idx + 1;
                let mut buf =
                    Vec::with_capacity((old_cell_end - lc.cell_cmd_start) + (abs_end - abs_base));
                if ci.clip_cmd_idx > lc.cell_cmd_start {
                    buf.extend(
                        ctx.arena.display_list[lc.cell_cmd_start..ci.clip_cmd_idx]
                            .iter()
                            .cloned(),
                    );
                }
                let rel_clip_cmd_idx = buf.len();
                buf.push(ctx.arena.display_list[ci.clip_cmd_idx].clone());
                let rel_children_cmd_start = buf.len();
                if lc.content_cmd_end > lc.content_cmd_start {
                    buf.extend(
                        ctx.arena.display_list[lc.content_cmd_start..lc.content_cmd_end]
                            .iter()
                            .cloned(),
                    );
                }
                let mut rel_clipped_slices = Vec::with_capacity(
                    lc.cell_local_slices.len() + clipped_abs_slices.len(),
                );
                for &(s, e, layer, z, order) in &lc.cell_local_slices {
                    if e > s {
                        rel_clipped_slices.push((
                            rel_children_cmd_start + (s - lc.content_cmd_start),
                            rel_children_cmd_start + (e - lc.content_cmd_start),
                            layer,
                            z,
                            order,
                        ));
                    }
                }
                for &(s, e, layer, z, order) in &clipped_abs_slices {
                    if e > s {
                        let ns = buf.len();
                        buf.extend(ctx.arena.display_list[s..e].iter().cloned());
                        let ne = buf.len();
                        rel_clipped_slices.push((ns, ne, layer, z, order));
                    }
                }
                let rel_clip_pop_idx = buf.len();
                buf.push(ctx.arena.display_list[ci.clip_pop_idx].clone());
                let mut rel_unclipped_slices = Vec::with_capacity(unclipped_slices.len());
                for &(s, e, layer, z, order) in &unclipped_slices {
                    if e > s {
                        let ns = buf.len();
                        buf.extend(ctx.arena.display_list[s..e].iter().cloned());
                        let ne = buf.len();
                        rel_unclipped_slices.push((ns, ne, layer, z, order));
                    }
                }

                ctx.arena.display_list.truncate(abs_base);
                let old_len = old_cell_end - lc.cell_cmd_start;
                if old_len > 0 {
                    ctx.arena.display_list.drain(lc.cell_cmd_start..old_cell_end);
                    shift_table_command_indices(
                        old_cell_end,
                        old_len,
                        table_paint_slices,
                        laid_cells,
                        pending_rowspans,
                    );
                }
                let final_start = ctx.arena.display_list.len();
                ctx.arena.display_list.extend(buf);
                for (s, e, ..) in &mut rel_clipped_slices {
                    *s += final_start;
                    *e += final_start;
                }
                for (s, e, ..) in &mut rel_unclipped_slices {
                    *s += final_start;
                    *e += final_start;
                }
                sort_clipped_stacking_context(
                    &mut ctx.arena.display_list,
                    final_start + rel_clip_cmd_idx,
                    final_start + rel_children_cmd_start,
                    final_start + rel_clip_pop_idx,
                    &rel_clipped_slices,
                    &rel_unclipped_slices,
                );
                let final_end = ctx.arena.display_list.len();
                final_start..final_end
            }
        } else if abs_end == abs_base {
            if lc.cell_local_slices.len() > 1
                && lc
                    .cell_local_slices
                    .windows(2)
                    .any(|w| (w[0].2, w[0].3, w[0].4) > (w[1].2, w[1].3, w[1].4))
            {
                lc.cell_local_slices
                    .sort_by_key(|&(_, _, layer, z, order)| (layer, z, order));
                let old_content_len = lc.content_cmd_end - lc.content_cmd_start;
                let mut reordered = Vec::with_capacity(old_content_len);
                for &(s, e, _, _, _) in &lc.cell_local_slices {
                    if e > s {
                        reordered.extend(ctx.arena.display_list[s..e].iter().cloned());
                    }
                }
                let new_content_len = reordered.len();
                ctx.arena
                    .display_list
                    .splice(lc.content_cmd_start..lc.content_cmd_end, reordered);
                if old_content_len > new_content_len {
                    let diff = old_content_len - new_content_len;
                    shift_table_command_indices(
                        lc.content_cmd_end,
                        diff,
                        table_paint_slices,
                        laid_cells,
                        pending_rowspans,
                    );
                    lc.content_cmd_end -= diff;
                }
            }
            lc.cell_cmd_start..lc.content_cmd_end
        } else {
            let mut interior_slices = Vec::with_capacity(
                lc.cell_local_slices.len() + clipped_abs_slices.len() + unclipped_slices.len(),
            );
            interior_slices.extend(lc.cell_local_slices);
            interior_slices.extend(clipped_abs_slices);
            interior_slices.extend(unclipped_slices);
            interior_slices.sort_by_key(|&(_, _, layer, z, order)| (layer, z, order));

            let header_len = lc.content_cmd_start - lc.cell_cmd_start;
            let mut assembled = Vec::with_capacity(
                header_len + (lc.content_cmd_end - lc.content_cmd_start) + (abs_end - abs_base),
            );
            if header_len > 0 {
                assembled.extend(
                    ctx.arena.display_list[lc.cell_cmd_start..lc.content_cmd_start]
                        .iter()
                        .cloned(),
                );
            }
            for &(s, e, _, _, _) in &interior_slices {
                if e > s {
                    assembled.extend(ctx.arena.display_list[s..e].iter().cloned());
                }
            }

            ctx.arena.display_list.truncate(abs_base);
            let old_len = lc.content_cmd_end - lc.cell_cmd_start;
            if old_len > 0 {
                ctx.arena
                    .display_list
                    .drain(lc.cell_cmd_start..lc.content_cmd_end);
                shift_table_command_indices(
                    lc.content_cmd_end,
                    old_len,
                    table_paint_slices,
                    laid_cells,
                    pending_rowspans,
                );
            }
            let final_start = ctx.arena.display_list.len();
            ctx.arena.display_list.extend(assembled);
            let final_end = ctx.arena.display_list.len();
            final_start..final_end
        };

        if let Some((tx, ty)) = td_translate {
            if final_range.end > final_range.start {
                translate_subrange(
                    &mut ctx.arena,
                    lc.box_slot..lc.content_box_end,
                    final_range.clone(),
                    tx,
                    ty,
                );
            } else if lc.is_explicit_cell {
                translate_subrange(&mut ctx.arena, lc.box_slot..lc.content_box_end, 0..0, tx, ty);
            }
            if abs_box_end > abs_box_start {
                translate_subrange(&mut ctx.arena, abs_box_start..abs_box_end, 0..0, tx, ty);
            }
        }

        if final_range.end > final_range.start {
            table_paint_slices.push((
                final_range.start,
                final_range.end,
                lc.cell_sc_key.0,
                lc.cell_sc_key.1,
                lc.cell_order,
            ));
        }
        return;
    }

    if let Some(ci) = lc.clip_info {
        let abs_base = ctx.arena.display_list.len();
        let mut clipped_slices: Vec<(usize, usize, i8, i32, usize)> = lc
            .cell_local_slices
            .drain(..)
            .map(|(s, e, layer, z, order)| {
                let (el, ez) = if (layer, z) == (0, 0) {
                    lc.cell_sc_key
                } else {
                    (layer, z)
                };
                (s, e, el, ez, order)
            })
            .collect();
        let mut has_clipped_abs = false;
        for (abs_child, sx, sy, order) in lc.abs_children {
            let c_pos = ctx.styles.box_style(abs_child).position;
            let c_is_fixed = c_pos == Position::Fixed;
            if lc.establishes_cb && (!c_is_fixed || lc.has_transform) {
                let saved_cb = ctx.containing_block;
                let saved_fcb = ctx.fixed_cb;
                ctx.containing_block = cell_cb;
                let child_box_start = ctx.arena.rects.len();
                let abs_start = ctx.arena.display_list.len();
                layout_abspos_child(ctx, abs_child, cell_cb, (sx, sy + static_dy));
                let abs_end = ctx.arena.display_list.len();
                let child_box_end = ctx.arena.rects.len();
                if let Some(ec) = eff_clip_opt {
                    clamp_rects_to_clip(&mut ctx.arena, child_box_start..child_box_end, ec);
                }
                if abs_end > abs_start {
                    let (layer, z) = stacking_key(ctx, abs_child, false);
                    clipped_slices.push((abs_start, abs_end, layer, z, order));
                    has_clipped_abs = true;
                }
                ctx.containing_block = saved_cb;
                ctx.fixed_cb = saved_fcb;
            } else if table_establishes_cb && (!c_is_fixed || table_has_transform) {
                table_contained_abs.push((abs_child, sx, sy + static_dy, order));
            } else {
                table_escaping_abs.push((abs_child, sx, sy + static_dy, c_is_fixed, order));
            }
        }

        let old_clip_end = ci.clip_pop_idx + 1;
        if clipped_slices.is_empty() {
            let old_len = old_clip_end - ci.clip_cmd_idx;
            if old_len > 0 {
                ctx.arena.display_list.drain(ci.clip_cmd_idx..old_clip_end);
                shift_table_command_indices(
                    old_clip_end,
                    old_len,
                    table_paint_slices,
                    laid_cells,
                    pending_rowspans,
                );
            }
        } else {
            let all_same_key_in_order = !has_clipped_abs
                && clipped_slices
                    .windows(2)
                    .all(|w| (w[0].2, w[0].3) == (w[1].2, w[1].3) && w[0].4 <= w[1].4);
            if all_same_key_in_order {
                let (_, _, layer, z, first_order) = clipped_slices[0];
                table_paint_slices.push((ci.clip_cmd_idx, old_clip_end, layer, z, first_order));
            } else {
                clipped_slices.sort_by_key(|&(_, _, layer, z, order)| (layer, z, order));
                let push_cmd = ctx.arena.display_list[ci.clip_cmd_idx].clone();
                let pop_cmd = ctx.arena.display_list[ci.clip_pop_idx].clone();
                let mut runs: Vec<(Vec<DrawCmd>, i8, i32, usize)> = Vec::new();
                for &(s, e, layer, z, order) in &clipped_slices {
                    if e <= s {
                        continue;
                    }
                    if let Some((buf, prev_l, prev_z, _)) = runs.last_mut()
                        && *prev_l == layer
                        && *prev_z == z
                    {
                        buf.extend(ctx.arena.display_list[s..e].iter().cloned());
                    } else {
                        let mut buf = Vec::with_capacity((e - s) + 2);
                        buf.push(push_cmd.clone());
                        buf.extend(ctx.arena.display_list[s..e].iter().cloned());
                        runs.push((buf, layer, z, order));
                    }
                }
                for (buf, _, _, _) in &mut runs {
                    buf.push(pop_cmd.clone());
                }

                ctx.arena.display_list.truncate(abs_base);
                let old_len = old_clip_end - ci.clip_cmd_idx;
                if old_len > 0 {
                    ctx.arena.display_list.drain(ci.clip_cmd_idx..old_clip_end);
                    shift_table_command_indices(
                        old_clip_end,
                        old_len,
                        table_paint_slices,
                        laid_cells,
                        pending_rowspans,
                    );
                }
                for (buf, layer, z, order) in runs {
                    let run_start = ctx.arena.display_list.len();
                    ctx.arena.display_list.extend(buf);
                    let run_end = ctx.arena.display_list.len();
                    table_paint_slices.push((run_start, run_end, layer, z, order));
                }
            }
        }
        return;
    }

    if !lc.abs_children.is_empty() {
        for (abs_child, sx, sy, order) in lc.abs_children {
            let c_pos = ctx.styles.box_style(abs_child).position;
            let c_is_fixed = c_pos == Position::Fixed;
            if lc.establishes_cb && (!c_is_fixed || lc.has_transform) {
                let saved_cb = ctx.containing_block;
                let saved_fcb = ctx.fixed_cb;
                ctx.containing_block = cell_cb;
                if c_is_fixed && lc.has_transform {
                    ctx.fixed_cb = Some(cell_cb);
                }
                let abs_start = ctx.arena.display_list.len();
                layout_abspos_child(ctx, abs_child, cell_cb, (sx, sy + static_dy));
                let abs_end = ctx.arena.display_list.len();
                if abs_end > abs_start {
                    let (layer, z) = stacking_key(ctx, abs_child, false);
                    table_paint_slices.push((abs_start, abs_end, layer, z, order));
                }
                ctx.containing_block = saved_cb;
                ctx.fixed_cb = saved_fcb;
            } else if table_establishes_cb && (!c_is_fixed || table_has_transform) {
                table_contained_abs.push((abs_child, sx, sy + static_dy, order));
            } else {
                table_escaping_abs.push((abs_child, sx, sy + static_dy, c_is_fixed, order));
            }
        }
    }
}

fn anonymous_table_box_style() -> BoxStyle {
    let mut s = BoxStyle::default();
    s.display = Display::Table;
    s.background_color = Color::TRANSPARENT;
    s.border_style = [BorderStyle::None; 4];
    s
}

pub(crate) fn layout_anonymous_table(
    ctx: &mut LayoutContext<'_>,
    parent_inh: css::InheritedStyle,
    items: Vec<FlattenedItem>,
    constraints: LayoutConstraints,
) -> LayoutOutput {
    let style = anonymous_table_box_style();
    let edges = BoxEdges::resolve(&style, constraints.available_width);
    let parsed = collect_table_structure_from_items(ctx, items);
    layout_parsed_table(ctx, None, style, parent_inh, edges, parsed, None, constraints)
}

pub(crate) fn measure_anonymous_table_intrinsic(
    ctx: &LayoutContext<'_>,
    parent_inh: &css::InheritedStyle,
    items: Vec<FlattenedItem>,
) -> IntrinsicSizes {
    let spacing = if parent_inh.border_collapse == BorderCollapse::Collapse {
        0.0
    } else {
        parent_inh.border_spacing_px()
    };
    let mut parsed = collect_table_structure_from_items(ctx, items);
    if parent_inh.border_collapse == BorderCollapse::Collapse {
        drop_empty_collapsed_rows(ctx, &mut parsed);
    }
    let grid = (parent_inh.border_collapse == BorderCollapse::Collapse)
        .then(|| build_collapse_grid(ctx, &parsed, &anonymous_table_box_style()));
    let (col_min, col_max, _) = compute_column_metrics(ctx, &parsed, grid.as_ref());
    let h_sp = spacing * (parsed.num_cols as f32 + 1.0);
    IntrinsicSizes {
        min_content: (col_min.iter().sum::<f32>() + h_sp).max(0.0),
        max_content: (col_max.iter().sum::<f32>() + h_sp).max(0.0),
    }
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

        let parsed = collect_table_structure(ctx, node);
        layout_parsed_table(ctx, Some(node), style, inh, edges, parsed, forced_w, constraints)
    }

    fn measure_intrinsic(&self, ctx: &LayoutContext<'_>, node: NodeId) -> IntrinsicSizes {
        if ctx.is_visually_hidden_sr_only(node) {
            return IntrinsicSizes::default();
        }
        let style = ctx.styles.box_style(node);
        let inh = ctx.styles.inherited(node);
        let mut parsed = collect_table_structure(ctx, node);
        if inh.border_collapse == BorderCollapse::Collapse {
            drop_empty_collapsed_rows(ctx, &mut parsed);
        }
        let grid = (inh.border_collapse == BorderCollapse::Collapse)
            .then(|| build_collapse_grid(ctx, &parsed, style));
        let edges = BoxEdges::resolve(style, 0.0);
        let edges = match &grid {
            Some(g) => collapsed_table_edges(edges, g, parsed.rows.len(), parsed.num_cols),
            None => edges,
        };
        // A table's `width` follows its box-sizing (CSS 2.1 §17.5.2.1; `<table>` is border-box).
        if let Some(px_w) = style.width.to_px_raw() {
            let cw = table_content_width(style, &edges, px_w);
            let clamped = clamp_intrinsic_sizes(cw, cw, style, &edges);
            let m = edges.horizontal_pb() + edges.margin_left + edges.margin_right;
            return IntrinsicSizes {
                min_content: (clamped.min_content + m).max(0.0),
                max_content: (clamped.max_content + m).max(0.0),
            };
        }

        let spacing = if inh.border_collapse == BorderCollapse::Collapse {
            0.0
        } else {
            inh.border_spacing_px()
        };
        let (col_min, col_max, _) = compute_column_metrics(ctx, &parsed, grid.as_ref());
        let h_sp = spacing * (parsed.num_cols as f32 + 1.0);
        let clamped = clamp_intrinsic_sizes(
            col_min.iter().sum::<f32>() + h_sp,
            col_max.iter().sum::<f32>() + h_sp,
            style,
            &edges,
        );
        let extra = edges.horizontal_pb() + edges.margin_left + edges.margin_right;

        IntrinsicSizes {
            min_content: (clamped.min_content + extra).max(0.0),
            max_content: (clamped.max_content + extra).max(0.0),
        }
    }
}

fn layout_parsed_table(
    ctx: &mut LayoutContext<'_>,
    node_opt: Option<NodeId>,
    style: BoxStyle,
    inh: css::InheritedStyle,
    edges: BoxEdges,
    mut parsed: ParsedTable,
    forced_w: Option<f32>,
    constraints: LayoutConstraints,
) -> LayoutOutput {
    if inh.border_collapse == BorderCollapse::Collapse {
        drop_empty_collapsed_rows(ctx, &mut parsed);
    }
    let spacing = if inh.border_collapse == BorderCollapse::Collapse {
        0.0
    } else {
        inh.border_spacing_px()
    };
    if parsed.num_cols == 0 && parsed.captions.is_empty() {
            return LayoutOutput {
                border_box: [constraints.x, constraints.y, 0.0, 0.0],
                margin_top: edges.margin_top,
                margin_bottom: edges.margin_bottom,
            };
        }

        // Collapsing model: the grid lines carry the resolved borders (CSS 2.1 §17.6.2).
        let grid = (inh.border_collapse == BorderCollapse::Collapse)
            .then(|| build_collapse_grid(ctx, &parsed, &style));
        let edges = match &grid {
            Some(g) => collapsed_table_edges(edges, g, parsed.rows.len(), parsed.num_cols),
            None => edges,
        };

        // Table establishes an independent BFC: isolate floats.
        let saved_floats = std::mem::take(&mut ctx.active_floats);

        // 1. Measure intrinsic column widths.
        let (col_min, col_max, col_pct) = compute_column_metrics(ctx, &parsed, grid.as_ref());
        let total_h_spacing = spacing * (parsed.num_cols as f32 + 1.0);
        let sum_min: f32 = col_min.iter().sum();
        let mut sum_max: f32 = col_max.iter().sum();
        // CSS Tables 3 §3: a caption widens an auto-width table only up to its own
        // min-content width; its max-content width never does.
        let caption_min_w = parsed
            .captions
            .iter()
            .map(|&cap| dispatch_measure_intrinsic(ctx, cap).min_content)
            .fold(0.0f32, f32::max);
        if caption_min_w > sum_max + total_h_spacing {
            sum_max = caption_min_w - total_h_spacing;
        }

        // 2. Resolve table outer width and horizontal position (including `margin: 0 auto`).
        let avail_for_table =
            (constraints.available_width - edges.margin_left - edges.margin_right).max(0.0);
        // A table's `width` is its border-box width, so borders and padding come out of it.
        let explicit_content_w = if let Some(fw) = forced_w {
            Some((fw - edges.horizontal_pb()).max(0.0))
        } else {
            style.width.resolve(constraints.available_width).map(|raw| {
                let content = table_content_width(&style, &edges, raw);
                clamp_width(content, &style, &edges, constraints.available_width)
            })
        };
        let max_c = style
            .max_width
            .resolve(constraints.available_width)
            .map(|raw| match style.box_sizing {
                BoxSizing::ContentBox => raw,
                BoxSizing::BorderBox => (raw - edges.horizontal_pb()).max(0.0),
            })
            .map(|v| v.max(0.0));
        let should_clip_table = node_opt.is_some_and(|n| ctx.should_clip(n));
        let clip_x_hidden = matches!(style.overflow, Overflow::Hidden)
            || matches!(style.overflow_x(), Overflow::Hidden);

        let max_inner = (avail_for_table - edges.horizontal_pb()).max(0.0);
        let capped_max_inner = max_c.map(|mc| max_inner.min(mc)).unwrap_or(max_inner);
        // Fixed layout applies only when the table has a definite width (CSS 2.1 §17.5.2.1).
        let fixed_layout = style.is_table_layout_fixed() && explicit_content_w.is_some();
        let fixed_specs = fixed_layout.then(|| {
            let cw = explicit_content_w.unwrap_or(0.0);
            fixed_layout_column_widths(ctx, &parsed, (cw - total_h_spacing).max(0.0), grid.as_ref())
        });
        let (inner_target_w, col_target_w, scale_cols) = if let Some((_, used)) = &fixed_specs {
            let cw = explicit_content_w.unwrap_or(0.0);
            let w = cw.max(used + total_h_spacing);
            (w, w, false)
        } else if let Some(cw) = explicit_content_w {
            let clamped_cw = max_c.map(|mc| cw.min(mc)).unwrap_or(cw);
            if should_clip_table || max_c.is_some_and(|mc| mc < sum_min + total_h_spacing) {
                let col_w = if clip_x_hidden || max_c.is_some() {
                    clamped_cw
                } else {
                    clamped_cw.max(sum_min + total_h_spacing)
                };
                (clamped_cw, col_w, clip_x_hidden || max_c.is_some())
            } else {
                let w = clamped_cw.max(sum_min + total_h_spacing);
                (w, w, false)
            }
        } else {
            let preferred = sum_max + total_h_spacing;
            if preferred <= capped_max_inner {
                (preferred, preferred, false)
            } else if should_clip_table || max_c.is_some_and(|mc| mc < sum_min + total_h_spacing) {
                let box_w = capped_max_inner.max(0.0);
                let col_w = if clip_x_hidden || max_c.is_some() {
                    box_w
                } else {
                    box_w.max(sum_min + total_h_spacing)
                };
                (box_w, col_w, clip_x_hidden || max_c.is_some())
            } else {
                let w = capped_max_inner.max(sum_min + total_h_spacing);
                (w, w, false)
            }
        };

        let border_w = inner_target_w + edges.horizontal_pb();
        let remaining = (constraints.available_width - border_w).max(0.0);
        let margins_unset_zero = style.margin_left().is_zero() && style.margin_right().is_zero();
        let centered_by_align_attr = margins_unset_zero
            && node_opt.is_some_and(|n| {
                ctx.dom
                    .attr_align(n)
                    .is_some_and(|a| a.trim().eq_ignore_ascii_case("center"))
            });
        let centered_by_ancestor =
            margins_unset_zero && node_opt.is_some_and(|n| has_centering_ancestor(ctx, n));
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

        let rect_start = ctx.arena.rects.len();
        let cmd_start = ctx.arena.display_list.len();
        let creates_sc = node_opt.is_some_and(|n| ctx.enter_stacking_scope(n, &style));
        let df_start = ctx.deferred_fixed_len();
        let mut cur_y = constraints.y;

        // 3. Lay out any `<caption>` elements above the table grid.
        let table_caption_bottom = style.caption_side_bottom();
        for &cap in parsed
            .captions
            .iter()
            .filter(|&&c| !(table_caption_bottom || ctx.styles.box_style(c).caption_side_bottom()))
        {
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

        // 4. Resolve concrete column widths to fill `col_target_w - total_h_spacing`.
        let cols_avail = (col_target_w - total_h_spacing).max(0.0);
        let col_widths = if let Some((spec, used)) = &fixed_specs {
            let unset = spec.iter().filter(|w| w.is_none()).count();
            let share = if unset > 0 {
                ((cols_avail - used).max(0.0)) / unset as f32
            } else {
                0.0
            };
            let mut w: Vec<f32> = spec.iter().map(|s| s.unwrap_or(share)).collect();
            // Specified columns absorb any surplus proportionally when every column is set.
            if unset == 0 && *used > 0.0 && cols_avail > *used {
                let extra = cols_avail - used;
                for c in &mut w {
                    *c += extra * (*c / used);
                }
            }
            w
        } else {
            resolve_column_widths(&col_min, &col_max, &col_pct, cols_avail, scale_cols)
        };

        // 5. Reserve display list slots for table background, border, and clip.
        let bg_idx = if inh.visibility == Visibility::Visible
            && style.opacity > 0
            && !style.background_color.is_transparent()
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

        let (border_idx, border_cmds) = if inh.visibility == Visibility::Visible && style.opacity > 0 {
            match &grid {
                Some(g) => push_collapsed_side_cmds(
                    ctx,
                    [border_x, table_top_y, border_w, 0.0],
                    collapsed_table_sides(g, parsed.rows.len(), parsed.num_cols),
                    style.opacity,
                    style.border_radius,
                ),
                None if style.has_visible_border() && !style.border_color.is_transparent() => {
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
                    (Some(idx), 1)
                }
                None => (None, 0),
            }
        } else {
            (None, 0)
        };

        let child_rect_start = ctx.arena.rects.len();
        let clip_state = node_opt.and_then(|n| {
            begin_container_clip(
                ctx,
                n,
                &style,
                &edges,
                [border_x, table_top_y, border_w, 0.0],
                None,
                child_rect_start,
            )
        });
        let children_cmd_start = ctx.arena.display_list.len();
        let mut table_paint_slices: Vec<(usize, usize, i8, i32, usize)> = Vec::new();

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
                        border_radius: [0; 4],
                    });
                    let order = ctx.alloc_stack_order();
                    table_paint_slices.push((idx, idx + 1, 0, 0, order));
                    cg_bg_indices.push(idx);
                }
            }
        }

        let prev_cb = ctx.containing_block;
        let prev_fixed_cb = ctx.fixed_cb;
        let table_establishes_cb = style.establishes_containing_block() || style.has_transform();
        let est_table_h =
            resolve_definite_content_height(&style, &edges, constraints.available_height)
                .map(|ch| ch + edges.padding[BoxStyle::TOP] + edges.padding[BoxStyle::BOTTOM])
                .unwrap_or(prev_cb[3]);
        let est_table_cb = [
            border_x + edges.border[BoxStyle::LEFT],
            table_top_y + edges.border[BoxStyle::TOP],
            (border_w - edges.border[BoxStyle::LEFT] - edges.border[BoxStyle::RIGHT]).max(0.0),
            est_table_h,
        ];
        if style.has_transform() {
            ctx.fixed_cb = Some(est_table_cb);
        }
        let active_fixed_cb = ctx.fixed_cb;
        let mut table_contained_abs: Vec<(NodeId, f32, f32, usize)> = Vec::new();
        let mut table_escaping_abs: Vec<(NodeId, f32, f32, bool, usize)> = Vec::new();

        let mut pending_rowspans: Vec<PendingRowspanCell> = Vec::new();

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
                    border_radius: [0; 4],
                });
                let order = ctx.alloc_stack_order();
                table_paint_slices.push((idx, idx + 1, 0, 0, order));
                Some(idx)
            } else {
                None
            };

            let mut row_h = row_style.height.to_px_raw().unwrap_or(0.0);
            // Top edge of this row's cell boxes: the grid line, less its start part.
            let row_top = row_y - grid.as_ref().map_or(0.0, |g| grid_start(g.hline(row_idx)));
            let mut laid_cells: std::collections::VecDeque<(LaidCell, usize)> =
                std::collections::VecDeque::with_capacity(row.cells.len());

            for cell in row.cells.iter() {
                let (c_style, c_inh, is_explicit_cell, node_opt, pseudo_opt) = match cell.content {
                    TableCellContent::Node(n) => (
                        *ctx.styles.box_style(n),
                        *ctx.styles.inherited(n),
                        is_table_cell(ctx, n),
                        Some(n),
                        None,
                    ),
                    TableCellContent::Pseudo { owner, is_before } => {
                        let p = if is_before {
                            ctx.styles.before(owner).cloned()
                        } else {
                            ctx.styles.after(owner).cloned()
                        };
                        let Some(pseudo) = p else {
                            continue;
                        };
                        (pseudo.box_style, pseudo.inherited, false, None, Some(pseudo))
                    }
                };
                let cell_is_sc = node_opt.filter(|_| is_explicit_cell).is_some_and(|cell_node| {
                    c_style.has_transform()
                        || c_style.opacity < 255
                        || (c_style.position != Position::Static
                            && ctx.styles.z_index(cell_node).is_some())
                        || matches!(c_style.position, Position::Fixed | Position::Sticky)
                });
                let cell_sc_key = node_opt
                    .filter(|_| is_explicit_cell)
                    .map(|n| stacking_key(ctx, n, false))
                    .unwrap_or((0, 0));
                let cell_order = ctx.alloc_stack_order();
                let cell_cmd_start = ctx.arena.display_list.len();

                let c_end = (cell.col_start + cell.colspan).min(parsed.num_cols);
                let end_row = (row_idx + cell.rowspan.saturating_sub(1))
                    .min(parsed.rows.len().saturating_sub(1));

                // Collapsing model: the cell's sides are the winning grid borders, ordered
                // [top, right, bottom, left]. Its box extends over each outer grid border.
                let grid_sides: Option<[CollapsedEdge; 4]> = grid.as_ref().map(|g| {
                    [
                        g.hedge(row_idx, cell.col_start),
                        g.vedge(row_idx, c_end),
                        g.hedge(end_row + 1, cell.col_start),
                        g.vedge(row_idx, cell.col_start),
                    ]
                });
                let mut c_edges = BoxEdges::resolve(&c_style, inner_target_w);
                if let Some(sides) = &grid_sides {
                    c_edges.border = sides.map(|e| e.width);
                }
                let (half_l, half_r) = grid.as_ref().map_or((0.0, 0.0), |g| {
                    (grid_start(g.vline(cell.col_start)), grid_end(g.vline(c_end)))
                });
                let cell_x = col_x[cell.col_start] - half_l;
                let cell_w: f32 = col_widths[cell.col_start..c_end].iter().sum::<f32>()
                    + spacing * ((c_end - cell.col_start).saturating_sub(1) as f32)
                    + half_l
                    + half_r;

                let box_slot = ctx.arena.rects.len();
                if let Some(cell_node) = node_opt
                    && is_explicit_cell
                {
                    ctx.arena.rects.push([cell_x, row_top, cell_w, 0.0]);
                    ctx.arena.node_ids.push(cell_node);
                }

                // Collapsing model: the background stops at the cell's winning borders, so it never
                // covers a visible border drawn by this or a neighbouring cell. Interior transparent
                // winners do not inset it (the background shows under them and neighbours meet at
                // the grid line); the table's outer edges always inset by their winner.
                // Edges snap to whole pixels, as the borders they stop at do.
                let (bg_x, bg_y, bg_w, bg_inset) = match &grid_sides {
                    Some(sides) => {
                        let rows_n = parsed.rows.len();
                        let inset = |e: &CollapsedEdge, outer: bool| {
                            if outer || (e.width > 0.0 && e.style.is_visible() && !e.color.is_transparent()) {
                                e.width
                            } else {
                                0.0
                            }
                        };
                        let bt = inset(&sides[0], row_idx == 0);
                        let br = inset(&sides[1], c_end == parsed.num_cols);
                        let bb = inset(&sides[2], end_row + 1 == rows_n);
                        let bl = inset(&sides[3], cell.col_start == 0);
                        let x0 = (cell_x + bl).round();
                        let x1 = (cell_x + cell_w - br).round();
                        (x0, row_top + bt, (x1 - x0).max(0.0), [bt, bb])
                    }
                    None => (cell_x, row_top, cell_w, [0.0, 0.0]),
                };
                let c_bg_idx = if is_explicit_cell
                    && c_inh.visibility == Visibility::Visible
                    && !c_style.background_color.is_transparent()
                {
                    let idx = ctx.arena.display_list.len();
                    ctx.arena.display_list.push(DrawCmd::FillRect {
                        rect: [bg_x, bg_y, bg_w, 0.0],
                        color: apply_opacity(c_style.background_color, c_style.opacity),
                        border_radius: c_style.border_radius,
                    });
                    Some(idx)
                } else {
                    None
                };

                // Border commands. Collapsed sides are painted by their winner: a cell paints a
                // winning cell border only when it owns it (`pos` 1 for top/left, 0 for right/bottom).
                let (c_border_idx, c_border_cmds) = if is_explicit_cell
                    && c_inh.visibility == Visibility::Visible
                {
                    match &grid_sides {
                        Some(sides) => {
                            let own = [1u8, 0, 0, 1];
                            let painted: [Option<CollapsedEdge>; 4] =
                                std::array::from_fn(|s| collapsed_cell_side(sides[s], own[s]));
                            push_collapsed_side_cmds(
                                ctx,
                                [cell_x, row_top, cell_w, 0.0],
                                painted,
                                c_style.opacity,
                                c_style.border_radius,
                            )
                        }
                        None if c_style.has_visible_border() => {
                            let idx = ctx.arena.display_list.len();
                            ctx.arena.display_list.push(DrawCmd::BorderRect {
                                rect: [cell_x, row_top, cell_w, 0.0],
                                widths: [
                                    c_style.border_top_px(),
                                    c_style.border_right_px(),
                                    c_style.border_bottom_px(),
                                    c_style.border_left_px(),
                                ],
                                styles: c_style.border_style,
                                color: apply_opacity(c_style.border_color, c_style.opacity),
                                border_radius: c_style.border_radius,
                            });
                            (Some(idx), 1)
                        }
                        None => (None, 0),
                    }
                } else {
                    (None, 0)
                };

                let c_outline_idx = if let Some(cell_node) = node_opt
                    && is_explicit_cell
                    && c_inh.visibility == Visibility::Visible
                    && c_style.opacity > 0
                {
                    let outline = ctx.styles.outline(cell_node);
                    if outline.is_visible() && !outline.color.is_transparent() {
                        let color = apply_opacity(outline.color, c_style.opacity);
                        if color.a > 0 {
                            let idx = ctx.arena.display_list.len();
                            ctx.arena.display_list.push(DrawCmd::OutlineRect {
                                rect: [cell_x, row_top, cell_w, 0.0],
                                width: outline.width,
                                style: outline.style,
                                color,
                                offset: outline.offset,
                                border_radius: c_style.border_radius,
                            });
                            Some(idx)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };

                if !cell_is_sc {
                    if let Some(idx) = c_bg_idx {
                        let order = ctx.alloc_stack_order();
                        table_paint_slices.push((
                            idx,
                            idx + 1,
                            cell_sc_key.0,
                            cell_sc_key.1,
                            order,
                        ));
                    }
                    if let Some(idx) = c_border_idx {
                        let order = ctx.alloc_stack_order();
                        table_paint_slices.push((
                            idx,
                            idx + c_border_cmds,
                            cell_sc_key.0,
                            cell_sc_key.1,
                            order,
                        ));
                    }
                    if let Some(idx) = c_outline_idx {
                        let order = ctx.alloc_stack_order();
                        table_paint_slices.push((
                            idx,
                            idx + 1,
                            cell_sc_key.0,
                            cell_sc_key.1,
                            order,
                        ));
                    }
                }

                let content_box_start = ctx.arena.rects.len();
                let clip_state = node_opt.filter(|_| is_explicit_cell).and_then(|cell_node| {
                    let definite_cell_h = resolve_definite_content_height(&c_style, &c_edges, None);
                    begin_container_clip(
                        ctx,
                        cell_node,
                        &c_style,
                        &c_edges,
                        [cell_x, row_top, cell_w, 0.0],
                        definite_cell_h,
                        content_box_start,
                    )
                });
                let content_cmd_start = ctx.arena.display_list.len();

                let mut cell_abs_children: Vec<(NodeId, f32, f32, usize)> = Vec::new();
                let mut cell_local_slices: Vec<(usize, usize, i8, i32, usize)> = Vec::new();
                let mut cell_sc_deferred: Vec<DeferredFixedEntry> = Vec::new();
                let natural_h = if let Some(cell_node) = node_opt {
                    if is_explicit_cell {
                        let inner_w = (cell_w - c_edges.horizontal_pb()).max(0.0);
                        let cell_content_y = row_top + c_edges.top_inset();
                        let cell_children: Vec<NodeId> = ctx.dom.children(cell_node).collect();
                        let saved_cell_floats = std::mem::take(&mut ctx.active_floats);
                        let saved_cell_fcb = ctx.fixed_cb;
                        if cell_is_sc {
                            let entered = ctx.enter_stacking_scope(cell_node, &c_style);
                            debug_assert!(entered);
                            if c_style.has_transform() {
                                let est_h = resolve_definite_content_height(&c_style, &c_edges, None)
                                    .map(|ch| {
                                        ch + c_edges.padding[BoxStyle::TOP]
                                            + c_edges.padding[BoxStyle::BOTTOM]
                                    })
                                    .unwrap_or(prev_cb[3]);
                                ctx.fixed_cb = Some([
                                    cell_x + c_edges.border[BoxStyle::LEFT],
                                    row_top + c_edges.border[BoxStyle::TOP],
                                    (cell_w
                                        - c_edges.border[BoxStyle::LEFT]
                                        - c_edges.border[BoxStyle::RIGHT])
                                        .max(0.0),
                                    est_h,
                                ]);
                            }
                        }
                        let slice_dst = if !cell_is_sc
                            && cell_sc_key == (0, 0)
                            && clip_state.is_none()
                        {
                            &mut table_paint_slices
                        } else {
                            &mut cell_local_slices
                        };
                        let raw_inner_h = layout_block_children_with_abs_and_slices(
                            ctx,
                            &cell_children,
                            cell_x + c_edges.left_inset(),
                            cell_content_y,
                            inner_w,
                            None,
                            c_inh.text_align,
                            &mut cell_abs_children,
                            slice_dst,
                        );
                        if cell_is_sc {
                            ctx.fixed_cb = saved_cell_fcb;
                            cell_sc_deferred = ctx.pop_stacking_scope();
                        }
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
                        let (float_x, float_w) = anonymous_cell_float_box(ctx, cell_node, cell_x, cell_w);
                        ctx.forced_border_width = float_w;
                        let out = dispatch_layout(
                            ctx,
                            cell_node,
                            LayoutConstraints {
                                x: float_x,
                                y: row_top,
                                available_width: float_w.map_or(cell_w, |w| {
                                    let e = BoxEdges::resolve(ctx.styles.box_style(cell_node), cell_w);
                                    w + e.margin_left + e.margin_right
                                }),
                                available_height: None,
                            },
                        );
                        ctx.active_floats = saved_cell_floats;
                        let c_end = ctx.arena.display_list.len();
                        if c_end > content_cmd_start {
                            let (layer, z) = stacking_key(ctx, cell_node, false);
                            table_paint_slices.push((content_cmd_start, c_end, layer, z, cell_order));
                        }
                        (out.border_box[3] + out.margin_top + out.margin_bottom).max(0.0)
                    }
                } else if let Some(pseudo) = pseudo_opt {
                    let saved_cell_floats = std::mem::take(&mut ctx.active_floats);
                    let out = layout_pseudo_box(
                        ctx,
                        &pseudo,
                        LayoutConstraints {
                            x: cell_x,
                            y: row_top,
                            available_width: cell_w,
                            available_height: None,
                        },
                    );
                    ctx.active_floats = saved_cell_floats;
                    let c_end = ctx.arena.display_list.len();
                    if c_end > content_cmd_start {
                        let (layer, z) = pseudo_stacking_key(&pseudo, false);
                        table_paint_slices.push((content_cmd_start, c_end, layer, z, cell_order));
                    }
                    (out.border_box[3] + out.margin_top + out.margin_bottom).max(0.0)
                } else {
                    0.0
                };

                let content_cmd_end = ctx.arena.display_list.len();
                let content_box_end = ctx.arena.rects.len();
                let clip_info =
                    clip_state.map(|cs| close_container_clip_layout(ctx, cs, cell_x + cell_w));
                if !cell_is_sc && cell_sc_key != (0, 0) && clip_info.is_none() {
                    for (s, e, layer, z, order) in cell_local_slices.drain(..) {
                        let (eff_layer, eff_z) = if (layer, z) == (0, 0) {
                            cell_sc_key
                        } else {
                            (layer, z)
                        };
                        table_paint_slices.push((s, e, eff_layer, eff_z, order));
                    }
                }

                // Row pitch: the separate model uses the full box; the collapsing model drops
                // the cell's own borders and adds the grid-border parts it sits on.
                let pitch_req = match &grid {
                    Some(g) => {
                        natural_h - c_edges.border[BoxStyle::TOP] - c_edges.border[BoxStyle::BOTTOM]
                            + grid_end(g.hline(row_idx))
                            + grid_start(g.hline(end_row + 1))
                    }
                    None => natural_h,
                };
                let eff_span = end_row - row_idx + 1;
                if eff_span <= 1 {
                    row_h = row_h.max(pitch_req);
                } else {
                    row_h = row_h.max(pitch_req / eff_span as f32);
                }

                laid_cells.push_back((
                    LaidCell {
                        node: node_opt,
                        is_explicit_cell,
                        box_slot,
                        bg_idx: c_bg_idx,
                        bg_inset,
                        border_idx: c_border_idx,
                        border_cmds: c_border_cmds,
                        outline_idx: c_outline_idx,
                        cell_cmd_start,
                        content_cmd_start,
                        content_cmd_end,
                        content_box_start,
                        content_box_end,
                        cell_x,
                        cell_w,
                        natural_h,
                        pitch_req,
                        baseline_dy: 0.0,
                        valign: c_style.vertical_align,
                        establishes_cb: is_explicit_cell
                            && (c_style.establishes_containing_block() || c_style.has_transform()),
                        has_transform: is_explicit_cell && c_style.has_transform(),
                        cell_is_sc,
                        cell_opacity: c_style.opacity,
                        cell_sc_key,
                        cell_order,
                        border: c_edges.border,
                        abs_children: cell_abs_children,
                        cell_local_slices,
                        sc_deferred: cell_sc_deferred,
                        clip_info,
                    },
                    end_row,
                ));
            }

            // CSS 2.1 §17.5.3: align `vertical-align: baseline` cells in this row to a shared baseline.
            let mut row_baseline = 0.0f32;
            let mut cell_baselines: Vec<Option<f32>> = vec![None; laid_cells.len()];
            for (ci, (lc, _)) in laid_cells.iter().enumerate() {
                if lc.valign == VerticalAlign::Baseline {
                    let b = ctx.arena.display_list[lc.content_cmd_start..lc.content_cmd_end]
                        .iter()
                        .find_map(|cmd| match cmd {
                            DrawCmd::DrawText { baseline, .. } => Some((*baseline - row_top).max(0.0)),
                            _ => None,
                        })
                        .unwrap_or(lc.natural_h);
                    cell_baselines[ci] = Some(b);
                    row_baseline = row_baseline.max(b);
                }
            }
            for (ci, (lc, end_r)) in laid_cells.iter_mut().enumerate() {
                if let Some(b) = cell_baselines[ci] {
                    let bdy = (row_baseline - b).max(0.0);
                    lc.baseline_dy = bdy;
                    if *end_r == row_idx {
                        row_h = row_h.max(bdy + lc.pitch_req);
                    }
                }
            }

            // Expand the final spanned row `row_idx` to absorb any `rowspan > 1` deficit.
            let bottom_half = grid.as_ref().map_or(0.0, |g| grid_end(g.hline(row_idx + 1)));
            for p in pending_rowspans.iter().filter(|p| p.end_row == row_idx) {
                let span_h_so_far = (row_y + row_h + bottom_half) - p.start_y;
                if p.lc.natural_h > span_h_so_far {
                    row_h += p.lc.natural_h - span_h_so_far;
                }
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

            while let Some((lc, end_row)) = laid_cells.pop_front() {
                if end_row > row_idx {
                    pending_rowspans.push(PendingRowspanCell {
                        lc,
                        end_row,
                        start_y: row_top,
                    });
                } else {
                    let cell_h = (row_y + row_h + bottom_half) - row_top;
                    finalize_table_cell(
                        ctx,
                        lc,
                        row_top,
                        cell_h,
                        prev_cb,
                        active_fixed_cb,
                        est_table_cb,
                        table_establishes_cb,
                        style.has_transform(),
                        &mut table_paint_slices,
                        &mut table_contained_abs,
                        &mut table_escaping_abs,
                        &mut laid_cells,
                        &mut pending_rowspans,
                    );
                }
            }

            let mut idx = 0;
            while idx < pending_rowspans.len() {
                if pending_rowspans[idx].end_row == row_idx {
                    let p = pending_rowspans.swap_remove(idx);
                    let total_spanned_h = (row_y + row_h + bottom_half) - p.start_y;
                    finalize_table_cell(
                        ctx,
                        p.lc,
                        p.start_y,
                        total_spanned_h,
                        prev_cb,
                        active_fixed_cb,
                        est_table_cb,
                        table_establishes_cb,
                        style.has_transform(),
                        &mut table_paint_slices,
                        &mut table_contained_abs,
                        &mut table_escaping_abs,
                        &mut laid_cells,
                        &mut pending_rowspans,
                    );
                } else {
                    idx += 1;
                }
            }

            row_y += row_h + spacing;
        }
        ctx.fixed_cb = prev_fixed_cb;

        let cg_total_h = (row_y - rows_start_y - spacing).max(0.0);
        for idx in cg_bg_indices {
            if let DrawCmd::FillRect { rect, .. } = &mut ctx.arena.display_list[idx] {
                rect[3] = cg_total_h;
            }
        }
        let auto_table_h = (row_y - table_top_y + edges.padding[2] + edges.border[2]).max(0.0);
        // CSS 2.1 §17.5.3: a table's `height` (incl. the `height` attribute) is a *minimum*; rows
        // taller than it grow the table instead of overflowing it onto following content.
        let auto_content_h = (auto_table_h - edges.vertical_pb()).max(0.0);
        let final_content_h = resolve_final_content_height(
            auto_content_h,
            &style,
            &edges,
            constraints.available_height,
        )
        .max(auto_content_h);
        let table_border_h = final_content_h + edges.vertical_pb();
        let table_cb = [
            border_x + edges.border[BoxStyle::LEFT],
            table_top_y + edges.border[BoxStyle::TOP],
            (border_w - edges.border[BoxStyle::LEFT] - edges.border[BoxStyle::RIGHT]).max(0.0),
            (table_border_h - edges.border[BoxStyle::TOP] - edges.border[BoxStyle::BOTTOM])
                .max(0.0),
        ];
        if !table_contained_abs.is_empty() {
            ctx.containing_block = table_cb;
            if style.has_transform() {
                ctx.fixed_cb = Some(table_cb);
            }
            for (abs_child, sx, sy, order) in table_contained_abs {
                let (layer, z) = stacking_key(ctx, abs_child, false);
                let abs_start = ctx.arena.display_list.len();
                layout_abspos_child(ctx, abs_child, table_cb, (sx, sy));
                let abs_end = ctx.arena.display_list.len();
                if abs_end > abs_start {
                    table_paint_slices.push((abs_start, abs_end, layer, z, order));
                }
            }
            ctx.containing_block = prev_cb;
            ctx.fixed_cb = prev_fixed_cb;
        }
        if !creates_sc {
            sort_display_list_by_stacking(
                &mut ctx.arena.display_list,
                children_cmd_start,
                &mut table_paint_slices,
            );
        }
        if let Some(idx) = bg_idx
            && let DrawCmd::FillRect { rect, .. } = &mut ctx.arena.display_list[idx]
        {
            rect[3] = table_border_h;
        }
        if let Some(idx) = border_idx {
            for cmd in &mut ctx.arena.display_list[idx..idx + border_cmds] {
                if let DrawCmd::BorderRect { rect, .. } = cmd {
                    rect[3] = table_border_h;
                }
            }
        }

        let mut bottom_captions_h = 0.0f32;
        {
            let mut cap_y = table_top_y + table_border_h;
            for &cap in parsed
                .captions
                .iter()
                .filter(|&&c| table_caption_bottom || ctx.styles.box_style(c).caption_side_bottom())
            {
                let cap_out = dispatch_layout(
                    ctx,
                    cap,
                    LayoutConstraints {
                        x: border_x,
                        y: cap_y,
                        available_width: border_w,
                        available_height: None,
                    },
                );
                cap_y = cap_out.border_box[1] + cap_out.border_box[3];
            }
            bottom_captions_h += cap_y - (table_top_y + table_border_h);
        }
        let total_border_box = [
            border_x,
            constraints.y,
            border_w,
            (table_top_y - constraints.y) + table_border_h + bottom_captions_h,
        ];
        let table_box_for_clip = [border_x, table_top_y, border_w, table_border_h];
        let clip_info =
            clip_state.map(|state| end_container_clip(ctx, state, &edges, table_box_for_clip));
        ctx.containing_block = prev_cb;
        ctx.fixed_cb = prev_fixed_cb;

        // Apply `position: relative` / `position: sticky` visual offset on `<table>` before
        // laying out escaping fixed/abspos elements.
        let mut final_border_box = total_border_box;
        let mut rel_dx = 0.0f32;
        let mut rel_dy = 0.0f32;
        if let Some(node) = node_opt {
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
                let (dx, dy) =
                    apply_sticky_offset(ctx, node, rect_start, cmd_start, &mut final_border_box);
                ctx.shift_deferred_fixed_static_pos(df_start, dx, dy);
                rel_dx = dx;
                rel_dy = dy;
            }
        }

        let mut local_escaping_abs = Vec::new();
        for (abs_child, sx, sy, c_is_fixed, order) in table_escaping_abs {
            let shifted_pos = (sx + rel_dx, sy + rel_dy);
            if c_is_fixed && prev_fixed_cb.is_none() {
                let (layer, z_index) = stacking_key(ctx, abs_child, false);
                ctx.push_deferred_fixed(DeferredFixedEntry {
                    target: DeferredFixedTarget::Node(abs_child),
                    static_pos: shifted_pos,
                    layer,
                    z_index,
                    order,
                });
            } else {
                local_escaping_abs.push((abs_child, shifted_pos.0, shifted_pos.1, c_is_fixed, order));
            }
        }

        let viewport_cb = [0.0, 0.0, ctx.arena.viewport_width, ctx.arena.viewport_height];
        if creates_sc {
            let sc_deferred = ctx.pop_stacking_scope();
            if let Some((clip_cmd_idx, clip_pop_idx)) = clip_info {
                let mut esc_slices = Vec::new();
                if !local_escaping_abs.is_empty() || !sc_deferred.is_empty() {
                    ctx.containing_block = prev_cb;
                    ctx.fixed_cb = prev_fixed_cb;
                    for (abs_child, sx, sy, c_is_fixed, order) in local_escaping_abs {
                        let cb = if c_is_fixed {
                            prev_fixed_cb.unwrap_or(viewport_cb)
                        } else {
                            prev_cb
                        };
                        let (layer, z) = stacking_key(ctx, abs_child, false);
                        let abs_start = ctx.arena.display_list.len();
                        layout_abspos_child(ctx, abs_child, cb, (sx, sy));
                        let abs_end = ctx.arena.display_list.len();
                        if abs_end > abs_start {
                            esc_slices.push((abs_start, abs_end, layer, z, order));
                        }
                    }
                    for df in sc_deferred {
                        layout_deferred_fixed_entry(ctx, df, &mut esc_slices);
                    }
                }
                sort_clipped_stacking_context(
                    &mut ctx.arena.display_list,
                    clip_cmd_idx,
                    children_cmd_start,
                    clip_pop_idx,
                    &table_paint_slices,
                    &esc_slices,
                );
                if style.opacity > 0 && style.opacity < 255 {
                    apply_subtree_opacity(&mut ctx.arena.display_list[clip_cmd_idx..], style.opacity);
                }
            } else {
                if !local_escaping_abs.is_empty() || !sc_deferred.is_empty() {
                    ctx.containing_block = prev_cb;
                    ctx.fixed_cb = prev_fixed_cb;
                    for (abs_child, sx, sy, c_is_fixed, order) in local_escaping_abs {
                        let cb = if c_is_fixed {
                            prev_fixed_cb.unwrap_or(viewport_cb)
                        } else {
                            prev_cb
                        };
                        let (layer, z) = stacking_key(ctx, abs_child, false);
                        let abs_start = ctx.arena.display_list.len();
                        layout_abspos_child(ctx, abs_child, cb, (sx, sy));
                        let abs_end = ctx.arena.display_list.len();
                        if abs_end > abs_start {
                            table_paint_slices.push((abs_start, abs_end, layer, z, order));
                        }
                    }
                    for df in sc_deferred {
                        layout_deferred_fixed_entry(ctx, df, &mut table_paint_slices);
                    }
                }
                sort_display_list_by_stacking(
                    &mut ctx.arena.display_list,
                    children_cmd_start,
                    &mut table_paint_slices,
                );
                if style.opacity > 0 && style.opacity < 255 {
                    apply_subtree_opacity(
                        &mut ctx.arena.display_list[children_cmd_start..],
                        style.opacity,
                    );
                }
            }
        } else if !local_escaping_abs.is_empty() {
            let esc_cmd_start = ctx.arena.display_list.len();
            let mut esc_slices = Vec::new();
            ctx.containing_block = prev_cb;
            ctx.fixed_cb = prev_fixed_cb;
            for (abs_child, sx, sy, c_is_fixed, order) in local_escaping_abs {
                let cb = if c_is_fixed {
                    prev_fixed_cb.unwrap_or(viewport_cb)
                } else {
                    prev_cb
                };
                let (layer, z) = stacking_key(ctx, abs_child, false);
                let abs_start = ctx.arena.display_list.len();
                layout_abspos_child(ctx, abs_child, cb, (sx, sy));
                let abs_end = ctx.arena.display_list.len();
                if abs_end > abs_start {
                    esc_slices.push((abs_start, abs_end, layer, z, order));
                }
            }
            sort_display_list_by_stacking(&mut ctx.arena.display_list, esc_cmd_start, &mut esc_slices);
        }
        ctx.containing_block = prev_cb;
        ctx.fixed_cb = prev_fixed_cb;
        if style.opacity == 0 {
            ctx.arena.display_list.truncate(cmd_start);
        } else if let Some(node) = node_opt {
            ctx.emit_outline(node, final_border_box);
        }
        if let Some(node) = node_opt {
            ctx.arena.record_node_rect(node, final_border_box);
        }
        ctx.update_content_width(final_border_box[0] + final_border_box[2]);

        ctx.active_floats = saved_floats;

        LayoutOutput {
            border_box: final_border_box,
            margin_top: edges.margin_top,
            margin_bottom: edges.margin_bottom,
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
    Anonymous(Vec<TableCellContent>),
}

fn is_table_cell(ctx: &LayoutContext<'_>, node: NodeId) -> bool {
    matches!(ctx.dom.tag(node), TagId::Td | TagId::Th)
        || ctx.styles.box_style(node).display == Display::TableCell
}

fn cell_box_style(ctx: &LayoutContext<'_>, content: TableCellContent) -> Option<BoxStyle> {
    match content {
        TableCellContent::Node(n) => Some(*ctx.styles.box_style(n)),
        TableCellContent::Pseudo { owner, is_before } => {
            let p = if is_before {
                ctx.styles.before(owner)
            } else {
                ctx.styles.after(owner)
            };
            p.map(|ps| ps.box_style)
        }
    }
}

fn collect_table_level_items(
    ctx: &LayoutContext<'_>,
    parent: NodeId,
    out: &mut Vec<FlattenedItem>,
    depth: u32,
) {
    if depth >= MAX_LAYOUT_DEPTH {
        return;
    }
    for child in ctx.dom.children(parent) {
        if ctx.dom.kind(child) != NodeKind::Element {
            continue;
        }
        let tag = ctx.dom.tag(child);
        if tag != TagId::Colgroup && tag != TagId::Col && ctx.is_not_rendered(child) {
            continue;
        }
        if ctx.styles.box_style(child).is_contents() {
            if let Some(before) = ctx.styles.before(child)
                && is_pseudo_rendered(before)
            {
                out.push(FlattenedItem::PseudoBefore(child));
            }
            collect_table_level_items(ctx, child, out, depth + 1);
            if let Some(after) = ctx.styles.after(child)
                && is_pseudo_rendered(after)
            {
                out.push(FlattenedItem::PseudoAfter(child));
            }
        } else {
            out.push(FlattenedItem::Node(child));
        }
    }
}

fn collect_table_structure(ctx: &LayoutContext<'_>, table: NodeId) -> ParsedTable {
    // Support an orphan `display: table-row` dispatched directly to `TableFC`.
    if ctx.styles.box_style(table).display == Display::TableRow || ctx.dom.tag(table) == TagId::Tr {
        return collect_table_structure_from_items(ctx, vec![FlattenedItem::Node(table)]);
    }
    let mut table_items = Vec::new();
    collect_table_level_items(ctx, table, &mut table_items, 0);
    collect_table_structure_from_items(ctx, table_items)
}

fn collect_table_structure_from_items(
    ctx: &LayoutContext<'_>,
    table_items: Vec<FlattenedItem>,
) -> ParsedTable {
    let mut captions = Vec::new();
    let mut colgroups = Vec::new();
    let mut col_specs: Vec<(usize, usize, css::CompactLength)> = Vec::new();
    let mut head_rows: Vec<RawTableRow> = Vec::new();
    let mut body_rows: Vec<RawTableRow> = Vec::new();
    let mut foot_rows: Vec<RawTableRow> = Vec::new();

    {
        let mut col_cursor = 0usize;
        let mut anon_cells: Vec<TableCellContent> = Vec::new();
        let flush_anon = |anon: &mut Vec<TableCellContent>, out: &mut Vec<RawTableRow>| {
            if !anon.is_empty() {
                out.push(RawTableRow::Anonymous(std::mem::take(anon)));
            }
        };

        for item in table_items {
            let child = match item {
                FlattenedItem::PseudoBefore(owner) => {
                    if let Some(bp) = ctx.styles.before(owner)
                        && is_pseudo_rendered(bp)
                        && !bp.box_style.is_out_of_flow_positioned()
                    {
                        anon_cells.push(TableCellContent::Pseudo {
                            owner,
                            is_before: true,
                        });
                    }
                    continue;
                }
                FlattenedItem::PseudoAfter(owner) => {
                    if let Some(ap) = ctx.styles.after(owner)
                        && is_pseudo_rendered(ap)
                        && !ap.box_style.is_out_of_flow_positioned()
                    {
                        anon_cells.push(TableCellContent::Pseudo {
                            owner,
                            is_before: false,
                        });
                    }
                    continue;
                }
                FlattenedItem::Node(c) => c,
            };
            let tag = ctx.dom.tag(child);
            let c_style = ctx.styles.box_style(child);
            let disp = c_style.display;
            if is_table_cell(ctx, child) {
                anon_cells.push(TableCellContent::Node(child));
                continue;
            }
            flush_anon(&mut anon_cells, &mut body_rows);
            match tag {
                _ if tag == TagId::Caption || c_style.is_table_caption() => captions.push(child),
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
                            col_specs.push((
                                col_cursor + cols_in_group,
                                span,
                                ctx.styles.box_style(gc).width,
                            ));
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
                    if ctx.dom.children(child).all(|gc| {
                        !(ctx.dom.kind(gc) == NodeKind::Element && ctx.dom.tag(gc) == TagId::Col)
                    }) {
                        col_specs.push((col_cursor, cols_in_group, c_style.width));
                    }
                    colgroups.push(ColGroupInfo {
                        start_col: col_cursor,
                        num_cols: cols_in_group,
                        style: *c_style,
                        is_col: false,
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
                    col_specs.push((col_cursor, span, c_style.width));
                    colgroups.push(ColGroupInfo {
                        start_col: col_cursor,
                        num_cols: span,
                        style: *c_style,
                        is_col: true,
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
                _ if !c_style.is_out_of_flow_positioned() => {
                    anon_cells.push(TableCellContent::Node(child));
                }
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

        let (row_node_opt, cell_candidates): (Option<NodeId>, Vec<TableCellContent>) = match raw_row
        {
            RawTableRow::Explicit(row_node) => {
                let mut flat = Vec::new();
                collect_flattened_items(ctx, row_node, &mut flat, 0);
                let mut candidates = Vec::with_capacity(flat.len() + 2);
                if let Some(bp) = ctx.styles.before(row_node)
                    && is_pseudo_rendered(bp)
                    && !bp.box_style.is_out_of_flow_positioned()
                {
                    candidates.push(TableCellContent::Pseudo {
                        owner: row_node,
                        is_before: true,
                    });
                }
                for item in flat {
                    match item {
                        FlattenedItem::Node(n) => candidates.push(TableCellContent::Node(n)),
                        FlattenedItem::PseudoBefore(owner) => {
                            if let Some(bp) = ctx.styles.before(owner)
                                && is_pseudo_rendered(bp)
                                && !bp.box_style.is_out_of_flow_positioned()
                            {
                                candidates.push(TableCellContent::Pseudo {
                                    owner,
                                    is_before: true,
                                });
                            }
                        }
                        FlattenedItem::PseudoAfter(owner) => {
                            if let Some(ap) = ctx.styles.after(owner)
                                && is_pseudo_rendered(ap)
                                && !ap.box_style.is_out_of_flow_positioned()
                            {
                                candidates.push(TableCellContent::Pseudo {
                                    owner,
                                    is_before: false,
                                });
                            }
                        }
                    }
                }
                if let Some(ap) = ctx.styles.after(row_node)
                    && is_pseudo_rendered(ap)
                    && !ap.box_style.is_out_of_flow_positioned()
                {
                    candidates.push(TableCellContent::Pseudo {
                        owner: row_node,
                        is_before: false,
                    });
                }
                (Some(row_node), candidates)
            }
            RawTableRow::Anonymous(direct_cells) => (None, direct_cells),
        };

        for content in cell_candidates {
            let (colspan, rowspan) = match content {
                TableCellContent::Node(cell_node) => {
                    if ctx.is_not_rendered(cell_node)
                        || ctx.dom.kind(cell_node) != NodeKind::Element
                    {
                        continue;
                    }
                    if ctx.styles.box_style(cell_node).is_out_of_flow_positioned() {
                        continue;
                    }
                    let cs = ctx
                        .dom
                        .attr_colspan(cell_node)
                        .and_then(|s| s.trim().parse::<usize>().ok())
                        .unwrap_or(1)
                        .clamp(1, 64);
                    let rs = ctx
                        .dom
                        .attr_rowspan(cell_node)
                        .and_then(|s| s.trim().parse::<usize>().ok())
                        .unwrap_or(1)
                        .clamp(1, 64);
                    (cs, rs)
                }
                TableCellContent::Pseudo { .. } => (1, 1),
            };

            while col < occupied.len() && occupied[col] > 0 {
                col += 1;
            }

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
                content,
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
        col_specs,
        colgroups,
        rows,
        num_cols,
    }
}

fn collect_rows_from(ctx: &LayoutContext<'_>, group: NodeId, out: &mut Vec<RawTableRow>) {
    let mut anon_cells: Vec<TableCellContent> = Vec::new();
    let mut flat = Vec::new();
    collect_flattened_items(ctx, group, &mut flat, 0);
    for item in flat {
        let child = match item {
            FlattenedItem::PseudoBefore(owner) => {
                if let Some(bp) = ctx.styles.before(owner)
                    && is_pseudo_rendered(bp)
                    && !bp.box_style.is_out_of_flow_positioned()
                {
                    anon_cells.push(TableCellContent::Pseudo {
                        owner,
                        is_before: true,
                    });
                }
                continue;
            }
            FlattenedItem::PseudoAfter(owner) => {
                if let Some(ap) = ctx.styles.after(owner)
                    && is_pseudo_rendered(ap)
                    && !ap.box_style.is_out_of_flow_positioned()
                {
                    anon_cells.push(TableCellContent::Pseudo {
                        owner,
                        is_before: false,
                    });
                }
                continue;
            }
            FlattenedItem::Node(c) => c,
        };
        if ctx.is_not_rendered(child) || ctx.dom.kind(child) != NodeKind::Element {
            continue;
        }
        if is_table_cell(ctx, child) {
            anon_cells.push(TableCellContent::Node(child));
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

fn measure_cell_intrinsic(
    ctx: &LayoutContext<'_>,
    content: TableCellContent,
) -> (Option<f32>, IntrinsicSizes) {
    match content {
        TableCellContent::Node(n) => {
            let pct = ctx.styles.box_style(n).width.to_percent_raw();
            (pct, dispatch_measure_intrinsic(ctx, n))
        }
        TableCellContent::Pseudo { owner, is_before } => {
            let p = if is_before {
                ctx.styles.before(owner)
            } else {
                ctx.styles.after(owner)
            };
            match p {
                Some(ps) => (
                    ps.box_style.width.to_percent_raw(),
                    measure_pseudo_intrinsic(ctx, ps),
                ),
                None => (None, IntrinsicSizes::default()),
            }
        }
    }
}

/// Converts a cell's own intrinsic widths (which include its own border and padding) into the
/// column-pitch contribution in the collapsing model: padding and content, plus half of the
/// grid borders on the cell's outer edges (CSS 2.1 §17.6.2.2).
fn collapsed_intrinsic(
    ctx: &LayoutContext<'_>,
    content: TableCellContent,
    intr: IntrinsicSizes,
    grid: Option<&CollapseGrid>,
    start: usize,
    end: usize,
) -> IntrinsicSizes {
    let Some(g) = grid else { return intr };
    let s = cell_box_style(ctx, content).unwrap_or_default();
    let own = s.border_left_px() + s.border_right_px();
    let halves = grid_end(g.vline(start)) + grid_start(g.vline(end));
    IntrinsicSizes {
        min_content: (intr.min_content - own + halves).max(0.0),
        max_content: (intr.max_content - own + halves).max(0.0),
    }
}

fn compute_column_metrics(
    ctx: &LayoutContext<'_>,
    parsed: &ParsedTable,
    grid: Option<&CollapseGrid>,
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
            let (pct_opt, intr) = measure_cell_intrinsic(ctx, cell.content);
            let intr = collapsed_intrinsic(ctx, cell.content, intr, grid, c, c + 1);
            if let Some(pct) = pct_opt {
                col_pct[c] = Some(col_pct[c].unwrap_or(0.0).max(pct.clamp(0.0, 100.0)));
            }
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
            let (_, intr) = measure_cell_intrinsic(ctx, cell.content);
            let intr = collapsed_intrinsic(ctx, cell.content, intr, grid, start, end);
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

/// CSS 2.1 §17.5.2.1 fixed table layout: column widths from `<col>` / first-row cell `width`s;
/// columns without one share the remaining table width equally. Percentages resolve against
/// `table_w` (the sum of columns, excluding spacing).
fn fixed_layout_column_widths(
    ctx: &LayoutContext<'_>,
    parsed: &ParsedTable,
    table_w: f32,
    grid: Option<&CollapseGrid>,
) -> (Vec<Option<f32>>, f32) {
    let n = parsed.num_cols;
    let mut spec: Vec<Option<f32>> = vec![None; n];
    let resolve = |l: css::CompactLength| -> Option<f32> {
        l.to_px_raw().or_else(|| l.to_percent_raw().map(|p| table_w * p / 100.0))
    };
    for &(start, span, w) in &parsed.col_specs {
        if let Some(px) = resolve(w) {
            for c in start..(start + span).min(n) {
                spec[c] = Some(px.max(0.0));
            }
        }
    }
    if let Some(first) = parsed.rows.first() {
        for cell in &first.cells {
            let TableCellContent::Node(node) = cell.content else { continue };
            let cs = ctx.styles.box_style(node);
            let Some(w) = resolve(cs.width) else { continue };
            let span = cell.colspan.max(1);
            let start = cell.col_start.min(n);
            let end = (cell.col_start + span).min(n);
            // Column pitch of the cell's span: the separate model counts the full border box,
            // the collapsing model counts padding and content plus the outer grid-border parts.
            let total = match (grid, cs.box_sizing) {
                (None, BoxSizing::ContentBox) => w + BoxEdges::resolve(cs, table_w).horizontal_pb(),
                (None, BoxSizing::BorderBox) => {
                    w.max(BoxEdges::resolve(cs, table_w).horizontal_pb())
                }
                (Some(g), BoxSizing::ContentBox) => {
                    let pad = BoxEdges::resolve(cs, table_w);
                    let pad_lr = pad.padding[BoxStyle::LEFT] + pad.padding[BoxStyle::RIGHT];
                    w + pad_lr + grid_end(g.vline(start)) + grid_start(g.vline(end))
                }
                (Some(g), BoxSizing::BorderBox) => {
                    (w - grid_start(g.vline(start)) - grid_end(g.vline(end))).max(0.0)
                }
            };
            for c in start..end {
                if spec[c].is_none() {
                    spec[c] = Some(total / span as f32);
                }
            }
        }
    }
    let used: f32 = spec.iter().flatten().sum();
    (spec, used)
}

fn resolve_column_widths(
    col_min: &[f32],
    col_max: &[f32],
    col_pct: &[Option<f32>],
    avail: f32,
    scale_when_constrained: bool,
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
        if scale_when_constrained && sum_min > 0.0 && avail >= 0.0 {
            let scale = avail / sum_min;
            return col_min.iter().map(|&m| m * scale).collect();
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

#[allow(dead_code)]
fn shift_draw_cmds(cmds: &mut [DrawCmd], dy: f32) {
    let mut fixed_depth: u32 = 0;
    for cmd in cmds {
        match cmd {
            DrawCmd::PushFixedLayer => {
                fixed_depth += 1;
            }
            DrawCmd::PopFixedLayer => {
                fixed_depth = fixed_depth.saturating_sub(1);
            }
            _ if fixed_depth > 0 => {}
            DrawCmd::FillRect { rect, .. }
            | DrawCmd::BackgroundImage { rect, .. }
            | DrawCmd::BorderRect { rect, .. }
            | DrawCmd::OutlineRect { rect, .. }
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
