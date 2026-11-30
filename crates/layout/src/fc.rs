//! Pluggable `FormattingContext` trait, shared layout state (`LayoutContext`),
//! box-model helpers, and top-level formatting-context dispatcher.
//!
//! Each formatting context (`BlockFC`, `InlineFC`, `PreFC`, `TableFC`) lives in its own
//! module and implements `FormattingContext`. Future contexts (`FlexFC`, `GridFC`) can be
//! added as new modules and plugged into `dispatch_layout` without refactoring existing ones.

use core_arena::{DomArena, NodeId, NodeKind, TagId};
use css::{BoxSizing, BoxStyle, Color, Display, Float, Overflow, StyleTable, Visibility, WhiteSpace};

use crate::block::BlockFC;
use crate::controls::{
    measure_form_control, measure_image, measure_svg, paint_form_control, paint_image, paint_svg,
};
use crate::display_list::{DrawCmd, FormValues, ImageSizes, LayoutArena};
use crate::flex::FlexFC;
use crate::fonts::FontSet;
use crate::grid::GridFC;
use crate::pre::PreFC;
use crate::table::TableFC;

/// Minimum and maximum intrinsic content widths (CSS Intrinsic Sizing).
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct IntrinsicSizes {
    /// Narrowest width without overflowing atomic words/elements.
    pub min_content: f32,
    /// Preferred width when no soft line wraps occur.
    pub max_content: f32,
}

/// Constraints passed into a `FormattingContext::layout` call.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct LayoutConstraints {
    /// X origin of the containing block content area.
    pub x: f32,
    /// Y origin of the containing block content area.
    pub y: f32,
    /// Available horizontal width in CSS pixels.
    pub available_width: f32,
    /// Optional definite containing block height (for percentage heights).
    pub available_height: Option<f32>,
}

/// Output dimensions produced by a `FormattingContext::layout` call.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct LayoutOutput {
    /// Border-box rectangle `[x, y, w, h]` in document coordinates.
    pub border_box: [f32; 4],
    /// Margin-box top and bottom margins (for sibling vertical margin collapsing).
    pub margin_top: f32,
    pub margin_bottom: f32,
}

/// Pluggable formatting context boundary.
///
/// Implementing this trait in a new module is all that is required to add a new
/// layout mode (such as `FlexFC` or `GridFC`).
pub trait FormattingContext {
    /// Lays out `node` under `constraints`, appending boxes and draw commands into `ctx.arena`.
    fn layout(
        &self,
        ctx: &mut LayoutContext<'_>,
        node: NodeId,
        constraints: LayoutConstraints,
    ) -> LayoutOutput;

    /// Computes intrinsic `(min_content, max_content)` outer widths for `node`
    /// without mutating `ctx.arena`.
    fn measure_intrinsic(&self, ctx: &LayoutContext<'_>, node: NodeId) -> IntrinsicSizes;
}

/// Resolved four-sided box edges (`[top, right, bottom, left]`) in CSS pixels.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct BoxEdges {
    pub padding: [f32; 4],
    pub border: [f32; 4],
    pub margin_top: f32,
    pub margin_bottom: f32,
    pub margin_left: f32,
    pub margin_right: f32,
    pub margin_left_auto: bool,
    pub margin_right_auto: bool,
}

impl BoxEdges {
    pub fn resolve(style: &BoxStyle, containing_width: f32) -> Self {
        let padding = [
            style.padding_top().resolve_or_zero(containing_width).max(0.0),
            style.padding_right().resolve_or_zero(containing_width).max(0.0),
            style.padding_bottom().resolve_or_zero(containing_width).max(0.0),
            style.padding_left().resolve_or_zero(containing_width).max(0.0),
        ];
        let border = [
            style.border_top_px(),
            style.border_right_px(),
            style.border_bottom_px(),
            style.border_left_px(),
        ];
        let margin_left_auto = style.margin_left().is_auto();
        let margin_right_auto = style.margin_right().is_auto();
        Self {
            padding,
            border,
            margin_top: style.margin_top().resolve_or_zero(containing_width),
            margin_bottom: style.margin_bottom().resolve_or_zero(containing_width),
            margin_left: if margin_left_auto {
                0.0
            } else {
                style.margin_left().resolve_or_zero(containing_width)
            },
            margin_right: if margin_right_auto {
                0.0
            } else {
                style.margin_right().resolve_or_zero(containing_width)
            },
            margin_left_auto,
            margin_right_auto,
        }
    }

    #[inline]
    pub fn horizontal_pb(&self) -> f32 {
        self.padding[1] + self.padding[3] + self.border[1] + self.border[3]
    }

    #[inline]
    pub fn vertical_pb(&self) -> f32 {
        self.padding[0] + self.padding[2] + self.border[0] + self.border[2]
    }

    #[inline]
    pub fn left_inset(&self) -> f32 {
        self.border[3] + self.padding[3]
    }

    #[inline]
    pub fn top_inset(&self) -> f32 {
        self.border[0] + self.padding[0]
    }
}

/// Active floated box tracked within a Block Formatting Context (BFC).
#[derive(Copy, Clone, Debug)]
pub struct ActiveFloat {
    pub side: Float,
    pub left: f32,
    pub right: f32,
    pub top: f32,
    pub bottom: f32,
}

/// Shared immutable inputs and mutable output arena threaded through formatting contexts.
pub struct LayoutContext<'a> {
    pub dom: &'a DomArena,
    pub styles: &'a StyleTable,
    pub fonts: &'a FontSet,
    pub images: &'a ImageSizes,
    pub form_values: Option<&'a FormValues>,
    pub arena: LayoutArena,
    /// Recursion depth guard against pathological deeply nested HTML.
    pub depth: u32,
    /// Active containing block `[x, y, w, h]` for `position: absolute` descendants
    /// (initialized to the initial containing block / viewport).
    pub containing_block: [f32; 4],
    /// Optional forced border-box width passed from a parent FC (e.g. `FlexFC` or abspos).
    pub forced_border_width: Option<f32>,
    /// Optional forced border-box height passed from a parent FC (e.g. `FlexFC` or abspos).
    pub forced_border_height: Option<f32>,
    /// Floats currently active in the enclosing Block Formatting Context.
    pub active_floats: Vec<ActiveFloat>,
    /// Nearest ancestor scrollport `[x, y, w, h]` for `position: sticky` percentage insets.
    pub scrollport: Option<[f32; 4]>,
}

pub const MAX_LAYOUT_DEPTH: u32 = 128;

impl<'a> LayoutContext<'a> {
    pub fn new(
        dom: &'a DomArena,
        styles: &'a StyleTable,
        fonts: &'a FontSet,
        images: &'a ImageSizes,
        form_values: Option<&'a FormValues>,
        viewport_width: f32,
        viewport_height: f32,
    ) -> Self {
        Self {
            dom,
            styles,
            fonts,
            images,
            form_values,
            arena: LayoutArena::new(dom.len(), viewport_width, viewport_height),
            depth: 0,
            containing_block: [0.0, 0.0, viewport_width.max(1.0), viewport_height.max(1.0)],
            forced_border_width: None,
            forced_border_height: None,
            active_floats: Vec::new(),
            scrollport: None,
        }
    }

    /// Returns `true` if `node` establishes an independent Block Formatting Context (CSS 2.1 §9.4.1).
    #[inline]
    pub fn establishes_bfc(&self, node: NodeId) -> bool {
        if self.dom.kind(node) != NodeKind::Element {
            return true;
        }
        if matches!(self.dom.tag(node), TagId::Html | TagId::Body) {
            return true;
        }
        if let Some(style_attr) = self.dom.attr(node, "style")
            && style_attr.contains("flow-root")
        {
            return true;
        }
        let style = self.styles.box_style(node);
        style.overflow != Overflow::Visible
            || style.float != Float::None
            || style.is_out_of_flow_positioned()
            || matches!(
                style.display,
                Display::InlineBlock
                    | Display::Flex
                    | Display::InlineFlex
                    | Display::Table
                    | Display::TableCell
            )
    }

    /// Returns `true` if `node` should be completely omitted from layout (`display: none` or
    /// non-rendered metadata / comments).
    #[inline]
    pub fn is_not_rendered(&self, node: NodeId) -> bool {
        match self.dom.kind(node) {
            NodeKind::Comment => true,
            NodeKind::Element => {
                let tag = self.dom.tag(node);
                if tag.is_non_rendered_metadata() {
                    return true;
                }
                if tag == TagId::Input
                    && self
                        .dom
                        .attr_type(node)
                        .is_some_and(|t| t.eq_ignore_ascii_case("hidden"))
                {
                    return true;
                }
                self.styles.box_style(node).is_none()
            }
            NodeKind::Document | NodeKind::Text => false,
        }
    }

    /// Returns `true` if `node` establishes a block-level box in normal flow (including
    /// `display: inline` custom-element wrappers like `<react-partial>` / `<turbo-frame>`
    /// that contain rendered block-level descendants).
    #[inline]
    pub fn is_block_level(&self, node: NodeId) -> bool {
        if self.dom.kind(node) != NodeKind::Element {
            return false;
        }
        let tag = self.dom.tag(node);
        if tag == TagId::Hr {
            return true;
        }
        let d = self.styles.box_style(node).display;
        if matches!(
            d,
            Display::Block
                | Display::Flex
                | Display::Grid
                | Display::ListItem
                | Display::Table
                | Display::TableRow
                | Display::TableRowGroup
                | Display::TableHeaderGroup
                | Display::TableFooterGroup
        ) {
            return true;
        }
        if d == Display::Inline {
            return self.inline_contains_block(node);
        }
        false
    }

    /// Returns `true` if a `display: inline` element contains any rendered block-level descendant.
    fn inline_contains_block(&self, node: NodeId) -> bool {
        for child in self.dom.children(node) {
            if self.dom.kind(child) != NodeKind::Element || self.is_not_rendered(child) {
                continue;
            }
            let cd = self.styles.box_style(child).display;
            if matches!(
                cd,
                Display::Block
                    | Display::Flex
                    | Display::ListItem
                    | Display::Table
                    | Display::TableRow
                    | Display::TableRowGroup
                    | Display::TableHeaderGroup
                    | Display::TableFooterGroup
            ) {
                return true;
            }
            if cd == Display::Inline && self.inline_contains_block(child) {
                return true;
            }
        }
        false
    }

    /// Returns `true` if `node` should be laid out by `PreFC`.
    #[inline]
    pub fn is_preformatted_block(&self, node: NodeId) -> bool {
        if self.dom.kind(node) != NodeKind::Element {
            return false;
        }
        let tag = self.dom.tag(node);
        let ws = self.styles.inherited(node).white_space;
        tag == TagId::Pre || matches!(ws, WhiteSpace::Pre | WhiteSpace::PreWrap)
    }

    /// Returns the live form value for `node`, falling back to its HTML `value` attribute.
    pub fn form_value(&self, node: NodeId) -> Option<&str> {
        if let Some(map) = self.form_values
            && let Some(v) = map.get(&node)
        {
            return Some(v.as_str());
        }
        self.dom.attr_value(node)
    }

    /// Emits background and border commands for a box if visible.
    pub fn emit_box_decoration(&mut self, node: NodeId, border_box: [f32; 4]) {
        let style = self.styles.box_style(node);
        if self.styles.inherited(node).visibility == Visibility::Hidden || style.opacity == 0 {
            return;
        }
        if border_box[2] <= 0.0 || border_box[3] <= 0.0 {
            return;
        }
        if !style.background_color.is_transparent() {
            self.arena.display_list.push(DrawCmd::FillRect {
                rect: border_box,
                color: apply_opacity(style.background_color, style.opacity),
                border_radius: style.border_radius,
            });
        }
        if let Some(bg) = self.styles.background(node) {
            self.arena.display_list.push(DrawCmd::BackgroundImage {
                rect: border_box,
                bg: Box::new(bg.clone()),
            });
        }
        if style.has_visible_border() && !style.border_color.is_transparent() {
            let widths = [
                style.border_top_px(),
                style.border_right_px(),
                style.border_bottom_px(),
                style.border_left_px(),
            ];
            self.arena.display_list.push(DrawCmd::BorderRect {
                rect: border_box,
                widths,
                styles: style.border_style,
                color: apply_opacity(style.border_color, style.opacity),
                border_radius: style.border_radius,
            });
        }
    }

    /// Returns `true` if `node` should clip its descendants (`overflow: hidden|scroll|auto`
    /// or sr-only `clip` / `clip-path`).
    #[inline]
    pub fn should_clip(&self, node: NodeId) -> bool {
        let style = self.styles.box_style(node);
        style.is_clipped_sr_only()
            || matches!(
                style.overflow,
                Overflow::Hidden | Overflow::Scroll | Overflow::Auto
            )
            || matches!(
                style.overflow_x(),
                Overflow::Hidden | Overflow::Scroll | Overflow::Auto
            )
            || matches!(
                style.overflow_y(),
                Overflow::Hidden | Overflow::Scroll | Overflow::Auto
            )
    }

    /// Returns `true` if `node` is a visually-hidden / screen-reader-only box
    /// (`clip: rect(0,0,0,0)` / `clip-path: inset(50%)`, or `overflow: hidden` with explicit
    /// `width <= 1px` and `height <= 1px`).
    #[inline]
    pub fn is_visually_hidden_sr_only(&self, node: NodeId) -> bool {
        if self.dom.kind(node) != NodeKind::Element {
            return false;
        }
        let style = self.styles.box_style(node);
        if style.is_clipped_sr_only() {
            return true;
        }
        if style.overflow == Overflow::Hidden
            && let Some(w) = style.width.to_px_raw().or_else(|| style.max_width.to_px_raw())
            && let Some(h) = style
                .height
                .to_px_raw()
                .or_else(|| style.max_height.to_px_raw())
            && w <= 1.0
            && h <= 1.0
        {
            return true;
        }
        false
    }

    /// Returns `true` if a `Display::Block` / `Display::InlineBlock` element is an inline-tag
    /// wrapper (e.g. `<span>` with `display: grid; align-items: center` inside a button/control,
    /// downgraded to `Display::Block` by CSS) whose children should lay out horizontally via `FlexFC`.
    #[inline]
    pub fn is_grid_as_flex_fallback(&self, node: NodeId) -> bool {
        if self.dom.kind(node) != NodeKind::Element {
            return false;
        }
        let style = self.styles.box_style(node);
        if !matches!(style.display, Display::Block | Display::InlineBlock) {
            return false;
        }
        let flex = self.styles.flex_style(node);
        let has_grid_align = flex.align_items == css::style::AlignItems::Center
            || flex.justify_content != css::style::JustifyContent::FlexStart;
        if !has_grid_align {
            return false;
        }
        self.dom.tag(node) == TagId::Span
            || self.dom.parent(node).is_some_and(|p| {
                self.dom.kind(p) == NodeKind::Element && self.dom.tag(p) == TagId::Button
            })
    }
}

/// Applies CSS `opacity` (`0..=255`) to a `Color`'s alpha channel.
#[inline]
pub fn apply_opacity(color: Color, opacity: u8) -> Color {
    if opacity == 255 {
        return color;
    }
    let a = ((color.a as u16 * opacity as u16) / 255) as u8;
    Color::rgba(color.r, color.g, color.b, a)
}

/// Multiplies the alpha channel of all paint commands in `cmds` by `opacity / 255`.
pub(crate) fn apply_subtree_opacity(cmds: &mut [DrawCmd], opacity: u8) {
    if opacity == 255 {
        return;
    }
    for cmd in cmds {
        match cmd {
            DrawCmd::FillRect { color, .. }
            | DrawCmd::BorderRect { color, .. }
            | DrawCmd::DrawText { color, .. }
            | DrawCmd::DrawLine { color, .. } => {
                *color = apply_opacity(*color, opacity);
            }
            DrawCmd::BackgroundImage { .. }
            | DrawCmd::DrawImage { .. }
            | DrawCmd::DrawSvg { .. }
            | DrawCmd::PushClip { .. }
            | DrawCmd::PushRoundedClip { .. }
            | DrawCmd::PopClip
            | DrawCmd::PopRoundedClip => {}
        }
    }
}

/// Returns the CSS stacking context sort key `(layer, z_index)` for `node`.
/// - `(-1, z)` for negative `z-index` stacking contexts
/// - `(0, 0)` for non-positioned normal-flow boxes/floats
/// - `(1, 0)` for positioned `z-index: auto`/`0`, `transform`, or `opacity < 1` stacking contexts
/// - `(2, z)` for positive `z-index` stacking contexts
#[inline]
pub(crate) fn stacking_key(
    ctx: &LayoutContext<'_>,
    node: NodeId,
    is_flex_or_grid_item: bool,
) -> (i8, i32) {
    if ctx.dom.kind(node) != NodeKind::Element {
        return (0, 0);
    }
    let style = ctx.styles.box_style(node);
    let z_opt = ctx.styles.z_index(node);
    let creates_ctx = style.has_transform()
        || style.opacity < 255
        || (style.position != css::Position::Static && z_opt.is_some())
        || (is_flex_or_grid_item && z_opt.is_some());
    if let Some(z) = z_opt
        && creates_ctx
    {
        if z < 0 {
            return (-1, z);
        } else if z > 0 {
            return (2, z);
        } else {
            return (1, 0);
        }
    }
    if style.position != css::Position::Static || style.has_transform() || style.opacity < 255 {
        return (1, 0);
    }
    (0, 0)
}

/// Reorders contiguous `display_list[base_cmd..]` slices according to `(layer, z_index, dom_order)`.
pub(crate) fn sort_display_list_by_stacking(
    display_list: &mut Vec<DrawCmd>,
    base_cmd: usize,
    slices: &mut [(usize, usize, i8, i32, usize)],
) {
    if slices.len() <= 1 {
        return;
    }
    let needs_sort = slices
        .windows(2)
        .any(|w| (w[0].2, w[0].3, w[0].4) > (w[1].2, w[1].3, w[1].4));
    if !needs_sort {
        return;
    }
    slices.sort_by_key(|&(_, _, layer, z, order)| (layer, z, order));
    let tail = display_list.split_off(base_cmd);
    let mut reordered = Vec::with_capacity(tail.len());
    for &(start, end, _, _, _) in slices.iter() {
        if end > start {
            reordered.extend(tail[start - base_cmd..end - base_cmd].iter().cloned());
        }
    }
    display_list.extend(reordered);
}

/// Resolves a CSS length (width/min-width/max-width) to a content-box width.
pub fn resolve_content_width(
    style: &BoxStyle,
    edges: &BoxEdges,
    containing_width: f32,
) -> Option<f32> {
    let raw = style.width.resolve(containing_width)?;
    let content = match style.box_sizing {
        BoxSizing::ContentBox => raw,
        BoxSizing::BorderBox => (raw - edges.horizontal_pb()).max(0.0),
    };
    Some(clamp_width(content, style, edges, containing_width))
}

/// Clamps a content-box width against `min-width` and `max-width`.
pub fn clamp_width(
    mut content_w: f32,
    style: &BoxStyle,
    edges: &BoxEdges,
    containing_width: f32,
) -> f32 {
    if let Some(max_raw) = style.max_width.resolve(containing_width) {
        let max_c = match style.box_sizing {
            BoxSizing::ContentBox => max_raw,
            BoxSizing::BorderBox => (max_raw - edges.horizontal_pb()).max(0.0),
        };
        content_w = content_w.min(max_c.max(0.0));
    }
    if let Some(min_raw) = style.min_width.resolve(containing_width) {
        let min_c = match style.box_sizing {
            BoxSizing::ContentBox => min_raw,
            BoxSizing::BorderBox => (min_raw - edges.horizontal_pb()).max(0.0),
        };
        content_w = content_w.max(min_c.max(0.0));
    }
    content_w.max(0.0)
}

/// Clamps a content-box height against `height`, `min-height`, and `max-height`.
pub fn resolve_final_content_height(
    auto_content_h: f32,
    style: &BoxStyle,
    edges: &BoxEdges,
    containing_height: Option<f32>,
) -> f32 {
    let basis = containing_height.unwrap_or(0.0);
    let mut h = if let Some(raw) = resolve_height_length(style.height, containing_height) {
        let definite = match style.box_sizing {
            BoxSizing::ContentBox => raw,
            BoxSizing::BorderBox => (raw - edges.vertical_pb()).max(0.0),
        };
        // Respect explicit height, but allow content to expand if overflow is visible?
        // Standard CSS: height is exact when specified, though for auto-overflow pages
        // keeping definite height when >= 0 is standard.
        definite.max(0.0)
    } else {
        auto_content_h
    };

    if let Some(max_raw) = resolve_height_length(style.max_height, containing_height) {
        let max_c = match style.box_sizing {
            BoxSizing::ContentBox => max_raw,
            BoxSizing::BorderBox => (max_raw - edges.vertical_pb()).max(0.0),
        };
        h = h.min(max_c.max(0.0));
    }
    if let Some(min_raw) = resolve_height_length(style.min_height, containing_height) {
        let min_c = match style.box_sizing {
            BoxSizing::ContentBox => min_raw,
            BoxSizing::BorderBox => (min_raw - edges.vertical_pb()).max(0.0),
        };
        h = h.max(min_c.max(0.0));
    }
    let _ = basis;
    h.max(0.0)
}

pub(crate) fn resolve_height_length(
    len: css::CompactLength,
    containing_height: Option<f32>,
) -> Option<f32> {
    if len.is_auto() || len.is_none() {
        return None;
    }
    if len.is_percent() {
        let ch = containing_height?;
        len.resolve(ch)
    } else {
        len.to_px_raw()
    }
}

/// Resolves a definite content-box height if `style.height` is specified (not `auto`).
pub(crate) fn resolve_definite_content_height(
    style: &BoxStyle,
    edges: &BoxEdges,
    containing_height: Option<f32>,
) -> Option<f32> {
    let raw = resolve_height_length(style.height, containing_height)?;
    let mut h = match style.box_sizing {
        BoxSizing::ContentBox => raw,
        BoxSizing::BorderBox => (raw - edges.vertical_pb()).max(0.0),
    };
    if let Some(max_raw) = resolve_height_length(style.max_height, containing_height) {
        let max_c = match style.box_sizing {
            BoxSizing::ContentBox => max_raw,
            BoxSizing::BorderBox => (max_raw - edges.vertical_pb()).max(0.0),
        };
        h = h.min(max_c.max(0.0));
    }
    if let Some(min_raw) = resolve_height_length(style.min_height, containing_height) {
        let min_c = match style.box_sizing {
            BoxSizing::ContentBox => min_raw,
            BoxSizing::BorderBox => (min_raw - edges.vertical_pb()).max(0.0),
        };
        h = h.max(min_c.max(0.0));
    }
    Some(h.max(0.0))
}

/// Translates a single `DrawCmd` by `(dx, dy)`.
#[inline]
pub(crate) fn translate_draw_cmd(cmd: &mut DrawCmd, dx: f32, dy: f32) {
    match cmd {
        DrawCmd::FillRect { rect, .. }
        | DrawCmd::BackgroundImage { rect, .. }
        | DrawCmd::BorderRect { rect, .. }
        | DrawCmd::DrawImage { rect, .. }
        | DrawCmd::DrawSvg { rect, .. }
        | DrawCmd::PushClip { rect }
        | DrawCmd::PushRoundedClip { rect, .. } => {
            rect[0] += dx;
            rect[1] += dy;
        }
        DrawCmd::DrawText { x, y, baseline, .. } => {
            *x += dx;
            *y += dy;
            *baseline += dy;
        }
        DrawCmd::DrawLine { x1, y1, x2, y2, .. } => {
            *x1 += dx;
            *y1 += dy;
            *x2 += dx;
            *y2 += dy;
        }
        DrawCmd::PopClip | DrawCmd::PopRoundedClip => {}
    }
}

/// Translates a subrange of laid-out boxes (`rects[rect_range]`, their `node_rects`) and
/// paint commands (`display_list[cmd_range]`) by `(dx, dy)`.
pub(crate) fn translate_subrange(
    arena: &mut LayoutArena,
    rect_range: std::ops::Range<usize>,
    cmd_range: std::ops::Range<usize>,
    dx: f32,
    dy: f32,
) {
    if dx == 0.0 && dy == 0.0 {
        return;
    }
    for i in rect_range.clone() {
        arena.rects[i][0] += dx;
        arena.rects[i][1] += dy;
        let nid = arena.node_ids[i];
        if nid.index() < arena.node_rects.len() {
            arena.node_rects[nid.index()] = [0.0; 4];
        }
    }
    for i in rect_range {
        let nid = arena.node_ids[i];
        let r = arena.rects[i];
        arena.record_node_rect(nid, r);
    }
    for cmd in &mut arena.display_list[cmd_range] {
        translate_draw_cmd(cmd, dx, dy);
    }
}

/// Translates all laid-out boxes (`rects[rect_start..]`, their `node_rects`) and paint commands
/// (`display_list[cmd_start..]`) by `(dx, dy)`.
pub(crate) fn translate_layout_range(
    arena: &mut LayoutArena,
    rect_start: usize,
    cmd_start: usize,
    dx: f32,
    dy: f32,
) {
    let rect_end = arena.rects.len();
    let cmd_end = arena.display_list.len();
    translate_subrange(arena, rect_start..rect_end, cmd_start..cmd_end, dx, dy);
}

/// Lays out an out-of-flow (`position: absolute` or `position: fixed`) child against
/// its containing block `cb = [cb_x, cb_y, cb_w, cb_h]` and static position `(sx, sy)`.
pub(crate) fn layout_abspos_child(
    ctx: &mut LayoutContext<'_>,
    child: NodeId,
    cb: [f32; 4],
    static_pos: (f32, f32),
) {
    if ctx.is_not_rendered(child) {
        return;
    }

    let style = *ctx.styles.box_style(child);
    let edges = BoxEdges::resolve(&style, cb[2]);
    let inset = ctx.styles.inset_style(child);

    // Visually-hidden / sr-only or completely transparent out-of-flow elements emit nothing
    // and never overlap or block clicks on visible siblings.
    let inh_vis = ctx.styles.inherited(child).visibility;
    if ctx.is_visually_hidden_sr_only(child)
        || style.opacity == 0
        || inh_vis == Visibility::Hidden
    {
        let x = inset
            .left()
            .resolve(cb[2])
            .map(|l| cb[0] + l)
            .unwrap_or(static_pos.0);
        let y = inset
            .top()
            .resolve(cb[3])
            .map(|t| cb[1] + t)
            .unwrap_or(static_pos.1);
        ctx.arena.record_node_rect(child, [x, y, 0.0, 0.0]);
        return;
    }

    let left = inset.left().resolve(cb[2]);
    let right = inset.right().resolve(cb[2]);
    let top = inset.top().resolve(cb[3]);
    let bottom = inset.bottom().resolve(cb[3]);

    let explicit_border_w =
        resolve_content_width(&style, &edges, cb[2]).map(|cw| cw + edges.horizontal_pb());
    let shrink_w = |ctx: &LayoutContext<'_>, max_avail: f32| -> f32 {
        let intr = dispatch_measure_intrinsic(ctx, child);
        let max_b = (max_avail - edges.margin_left - edges.margin_right).max(0.0);
        let raw = (intr.max_content - edges.margin_left - edges.margin_right).max(0.0);
        let min_b = (intr.min_content - edges.margin_left - edges.margin_right).max(0.0);
        raw.min(max_b).max(min_b.min(max_b))
    };

    let (abs_x, abs_w) = match (left, right, explicit_border_w) {
        (Some(l), Some(r), None) => {
            let w = (cb[2] - l - r - edges.margin_left - edges.margin_right).max(0.0);
            (cb[0] + l + edges.margin_left, w)
        }
        (Some(l), _, Some(w)) => (cb[0] + l + edges.margin_left, w),
        (Some(l), None, None) => {
            let w = shrink_w(ctx, (cb[2] - l).max(0.0));
            (cb[0] + l + edges.margin_left, w)
        }
        (None, Some(r), Some(w)) => (cb[0] + cb[2] - r - edges.margin_right - w - edges.margin_left, w),
        (None, Some(r), None) => {
            let w = shrink_w(ctx, (cb[2] - r).max(0.0));
            (cb[0] + cb[2] - r - edges.margin_right - w - edges.margin_left, w)
        }
        (None, None, Some(w)) => (static_pos.0 + edges.margin_left, w),
        (None, None, None) => {
            let w = shrink_w(ctx, cb[2]);
            (static_pos.0 + edges.margin_left, w)
        }
    };

    let explicit_border_h =
        resolve_definite_content_height(&style, &edges, Some(cb[3])).map(|ch| ch + edges.vertical_pb());

    let (abs_y, forced_h, align_bottom) = match (top, bottom, explicit_border_h) {
        (Some(t), Some(b), None) => {
            let h = (cb[3] - t - b - edges.margin_top - edges.margin_bottom).max(0.0);
            (cb[1] + t + edges.margin_top, Some(h), None)
        }
        (Some(t), _, h_opt) => (cb[1] + t + edges.margin_top, h_opt, None),
        (None, Some(b), Some(h)) => (
            cb[1] + cb[3] - b - edges.margin_bottom - h,
            Some(h),
            None,
        ),
        (None, Some(b), None) => (cb[1], None, Some(b)),
        (None, None, h_opt) => (static_pos.1 + edges.margin_top, h_opt, None),
    };

    let rect_start = ctx.arena.rects.len();
    let cmd_start = ctx.arena.display_list.len();

    let box_slot = ctx.arena.rects.len();
    ctx.arena.rects.push([0.0; 4]);
    ctx.arena.node_ids.push(child);

    let saved_floats = std::mem::take(&mut ctx.active_floats);
    ctx.forced_border_width = Some(abs_w);
    ctx.forced_border_height = forced_h;
    let out = dispatch_layout(
        ctx,
        child,
        LayoutConstraints {
            x: abs_x,
            y: abs_y,
            available_width: abs_w + edges.margin_left + edges.margin_right,
            available_height: Some(cb[3]),
        },
    );
    ctx.active_floats = saved_floats;
    ctx.arena.rects[box_slot] = out.border_box;

    if let Some(b) = align_bottom {
        let target_y = cb[1] + cb[3] - b - edges.margin_bottom - out.border_box[3];
        let dy = target_y - out.border_box[1];
        if dy.abs() > 0.01 {
            translate_layout_range(&mut ctx.arena, rect_start, cmd_start, 0.0, dy);
        }
    }
}

/// Computes horizontal `(border_box_x, content_width)` for a block-level box,
/// handling `margin: 0 auto` centering and right-alignment.
pub fn resolve_block_horizontal(
    style: &BoxStyle,
    edges: &BoxEdges,
    containing_x: f32,
    containing_width: f32,
) -> (f32, f32) {
    let h_pb = edges.horizontal_pb();
    let content_w = if let Some(cw) = resolve_content_width(style, edges, containing_width) {
        cw
    } else {
        let avail = (containing_width - edges.margin_left - edges.margin_right - h_pb).max(0.0);
        clamp_width(avail, style, edges, containing_width)
    };

    let border_w = content_w + h_pb;
    let remaining = (containing_width - border_w).max(0.0);

    let margin_left = if edges.margin_left_auto && edges.margin_right_auto {
        remaining * 0.5
    } else if edges.margin_left_auto {
        (containing_width - border_w - edges.margin_right).max(0.0)
    } else {
        edges.margin_left
    };

    (containing_x + margin_left, content_w)
}

/// Collapses two adjacent vertical margins according to CSS 2.1 §8.3.1.
#[inline]
pub fn collapse_margins(a: f32, b: f32) -> f32 {
    if a >= 0.0 && b >= 0.0 {
        a.max(b)
    } else if a < 0.0 && b < 0.0 {
        a.min(b)
    } else {
        a + b
    }
}

/// Dispatches a block-level node to the appropriate `FormattingContext` implementation.
pub fn dispatch_layout(
    ctx: &mut LayoutContext<'_>,
    node: NodeId,
    constraints: LayoutConstraints,
) -> LayoutOutput {
    if ctx.depth >= MAX_LAYOUT_DEPTH || ctx.is_not_rendered(node) {
        ctx.forced_border_width = None;
        ctx.forced_border_height = None;
        return LayoutOutput::default();
    }
    let rect_start = ctx.arena.rects.len();
    let cmd_start = ctx.arena.display_list.len();
    ctx.depth += 1;
    let out = if ctx.dom.kind(node) == NodeKind::Element
        && (matches!(
            ctx.dom.tag(node),
            TagId::Img | TagId::Svg | TagId::Input | TagId::Textarea | TagId::Select
        ) || crate::controls::is_renderable_image_object(ctx, node))
    {
        layout_replaced_or_control(ctx, node, constraints)
    } else {
        match ctx.styles.box_style(node).display {
            Display::Flex | Display::InlineFlex => FlexFC.layout(ctx, node, constraints),
            Display::Grid | Display::InlineGrid
                if !ctx.is_grid_as_flex_fallback(node)
                    || ctx
                        .styles
                        .grid_style(node)
                        .is_some_and(|g| !g.template_columns.is_empty()) =>
            {
                GridFC.layout(ctx, node, constraints)
            }
            Display::Grid | Display::InlineGrid => FlexFC.layout(ctx, node, constraints),
            Display::Table | Display::TableRow => TableFC.layout(ctx, node, constraints),
            _ if ctx.is_preformatted_block(node) => {
                ctx.forced_border_width = None;
                ctx.forced_border_height = None;
                PreFC.layout(ctx, node, constraints)
            }
            _ if ctx.is_grid_as_flex_fallback(node) => FlexFC.layout(ctx, node, constraints),
            _ => BlockFC.layout(ctx, node, constraints),
        }
    };
    ctx.forced_border_width = None;
    ctx.forced_border_height = None;
    ctx.depth -= 1;

    // Apply CSS `transform: translate(...)` visually without altering normal-flow layout output.
    if let Some(t) = ctx.styles.transform(node) {
        let dx = t.translate_x.resolve_or_zero(out.border_box[2]);
        let dy = t.translate_y.resolve_or_zero(out.border_box[3]);
        if dx.abs() > 0.01 || dy.abs() > 0.01 {
            translate_layout_range(&mut ctx.arena, rect_start, cmd_start, dx, dy);
        }
    }
    out
}

/// Lays out a replaced element (`<img>`) or void form control (`<input>`, `<textarea>`, `<select>`)
/// when dispatched directly from a block, flex, or abspos container.
fn layout_replaced_or_control(
    ctx: &mut LayoutContext<'_>,
    node: NodeId,
    constraints: LayoutConstraints,
) -> LayoutOutput {
    let forced_w = ctx.forced_border_width.take();
    let forced_h = ctx.forced_border_height.take();
    let style = *ctx.styles.box_style(node);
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
    let avail_w = (constraints.available_width - edges.margin_left - edges.margin_right).max(0.0);

    let tag = ctx.dom.tag(node);
    let (mut w, mut h) = if tag == TagId::Img || tag == TagId::Object {
        measure_image(ctx, node, avail_w)
    } else if tag == TagId::Svg {
        measure_svg(ctx, node, avail_w)
    } else {
        measure_form_control(ctx, node, avail_w)
    };
    if let Some(fw) = forced_w {
        w = fw.max(0.0);
    }
    if let Some(fh) = forced_h {
        h = fh.max(0.0);
    }

    let bx = if forced_w.is_some() {
        constraints.x + edges.margin_left
    } else if edges.margin_left_auto && edges.margin_right_auto {
        constraints.x + (constraints.available_width - w).max(0.0) * 0.5
    } else if edges.margin_left_auto {
        constraints.x + (constraints.available_width - w - edges.margin_right).max(0.0)
    } else {
        constraints.x + edges.margin_left
    };

    let rect = [bx, constraints.y, w, h];
    if tag == TagId::Img || tag == TagId::Object {
        paint_image(ctx, node, rect);
    } else if tag == TagId::Svg {
        paint_svg(ctx, node, rect);
    } else {
        paint_form_control(ctx, node, rect);
    }
    ctx.arena.content_width = ctx.arena.content_width.max(rect[0] + rect[2]);
    LayoutOutput {
        border_box: rect,
        margin_top: edges.margin_top,
        margin_bottom: edges.margin_bottom,
    }
}

/// Dispatches intrinsic width measurement to the appropriate `FormattingContext`.
pub fn dispatch_measure_intrinsic(ctx: &LayoutContext<'_>, node: NodeId) -> IntrinsicSizes {
    if ctx.is_not_rendered(node) {
        return IntrinsicSizes::default();
    }
    if ctx.dom.kind(node) == NodeKind::Element
        && (matches!(
            ctx.dom.tag(node),
            TagId::Img | TagId::Svg | TagId::Input | TagId::Textarea | TagId::Select
        ) || crate::controls::is_renderable_image_object(ctx, node))
    {
        let style = ctx.styles.box_style(node);
        let edges = BoxEdges::resolve(style, 0.0);
        let (w, _) = if ctx.dom.tag(node) == TagId::Img || ctx.dom.tag(node) == TagId::Object {
            measure_image(ctx, node, 0.0)
        } else if ctx.dom.tag(node) == TagId::Svg {
            measure_svg(ctx, node, 0.0)
        } else {
            measure_form_control(ctx, node, 0.0)
        };
        let outer = (w + edges.margin_left + edges.margin_right).max(0.0);
        let min_c = if style.width.is_percent() {
            edges.margin_left + edges.margin_right
        } else {
            outer
        };
        return IntrinsicSizes {
            min_content: min_c.max(0.0),
            max_content: outer,
        };
    }
    match ctx.styles.box_style(node).display {
        Display::Flex | Display::InlineFlex => FlexFC.measure_intrinsic(ctx, node),
        Display::Grid | Display::InlineGrid
            if !ctx.is_grid_as_flex_fallback(node)
                || ctx
                    .styles
                    .grid_style(node)
                    .is_some_and(|g| !g.template_columns.is_empty()) =>
        {
            GridFC.measure_intrinsic(ctx, node)
        }
        Display::Grid | Display::InlineGrid => FlexFC.measure_intrinsic(ctx, node),
        Display::Table | Display::TableRow => TableFC.measure_intrinsic(ctx, node),
        _ if ctx.is_preformatted_block(node) => PreFC.measure_intrinsic(ctx, node),
        _ if ctx.is_grid_as_flex_fallback(node) => FlexFC.measure_intrinsic(ctx, node),
        _ => BlockFC.measure_intrinsic(ctx, node),
    }
}
