//! Pluggable `FormattingContext` trait, shared layout state (`LayoutContext`),
//! box-model helpers, and top-level formatting-context dispatcher.
//!
//! Each formatting context (`BlockFC`, `InlineFC`, `PreFC`, `TableFC`) lives in its own
//! module and implements `FormattingContext`. Future contexts (`FlexFC`, `GridFC`) can be
//! added as new modules and plugged into `dispatch_layout` without refactoring existing ones.

use core_arena::{DomArena, NodeId, NodeKind, TagId};
use css::{
    BoxSizing, BoxStyle, Color, Display, Float, Overflow, Position, StyleTable, Visibility,
    WhiteSpace,
};

use crate::block::BlockFC;
use crate::controls::{
    measure_form_control, measure_form_control_with_height, measure_image, measure_svg,
    paint_form_control, paint_image, paint_svg,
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

/// Target of a deferred `position: fixed` (`fixed_cb.is_none()`) element bubbling up
/// to its nearest CSS stacking context root.
#[derive(Clone, Debug)]
pub(crate) enum DeferredFixedTarget {
    Node(NodeId),
    Pseudo(Box<css::PseudoElementStyle>),
}

#[derive(Clone, Debug)]
pub(crate) struct DeferredFixedEntry {
    pub(crate) target: DeferredFixedTarget,
    pub(crate) static_pos: (f32, f32),
    pub(crate) layer: i8,
    pub(crate) z_index: i32,
    pub(crate) order: usize,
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
    /// Active intersected padding-box clip rect `[x, y, w, h]` from enclosing `should_clip` ancestors.
    pub active_clip: Option<[f32; 4]>,
    /// Containing block established by an ancestor `transform` for `position: fixed` descendants.
    pub(crate) fixed_cb: Option<[f32; 4]>,
    /// Active stacking-context frames collecting `position: fixed` (`fixed_cb.is_none()`)
    /// entries that bubble up from non-stacking-context descendants.
    pub(crate) stacking_frames: Vec<Vec<DeferredFixedEntry>>,
    /// Consumed by the next child FC when a flex/grid item has an explicit `z-index`.
    pub(crate) force_stacking_context: bool,
    /// Set by a block parent right before laying out a block-level child so that the child
    /// may report its non-`(0,0)` paint slices upward (via `hoisted`) instead of sorting them
    /// locally. Consumed by `dispatch_layout` / the child's block layout.
    pub(crate) hoist_enabled: bool,
    /// Set by a block right before laying out its children: the first in-flow child whose top
    /// margin collapses into the parent's (CSS 2.1 §8.3.1) and is therefore applied by the parent.
    pub(crate) collapsed_top_child: Option<NodeId>,
    /// Paint slices of positioned / z-indexed descendants that must be ordered by the nearest
    /// enclosing stacking context rather than by the non-stacking-context block that laid them out.
    pub(crate) hoisted: Vec<(usize, usize, i8, i32, usize)>,
    /// When set to a node being probed for `min-height: auto` content size, ignore its
    /// specified `height`/`min-height`/`max-height` so its intrinsic content height is returned.
    pub(crate) measure_auto_height_node: Option<NodeId>,
    /// Monotonic DOM-order counter for stacking-context paint slices.
    pub(crate) next_stack_order: usize,
    /// Resolved CSS `text-indent` for the first formatted line, set by a block container right
    /// before laying out its first inline run and consumed (reset to `0.0`) by that run.
    pub(crate) first_line_indent: f32,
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
            active_clip: None,
            fixed_cb: None,
            stacking_frames: Vec::new(),
            force_stacking_context: false,
            hoist_enabled: false,
            collapsed_top_child: None,
            hoisted: Vec::new(),
            measure_auto_height_node: None,
            next_stack_order: 0,
            first_line_indent: 0.0,
        }
    }

    pub fn new_scratch(&self) -> Self {
        Self {
            dom: self.dom,
            styles: self.styles,
            fonts: self.fonts,
            images: self.images,
            form_values: self.form_values,
            arena: LayoutArena::new(0, self.arena.viewport_width, self.arena.viewport_height),
            depth: self.depth + 1,
            containing_block: self.containing_block,
            forced_border_width: None,
            forced_border_height: None,
            active_floats: Vec::new(),
            scrollport: self.scrollport,
            active_clip: None,
            fixed_cb: self.fixed_cb,
            stacking_frames: Vec::new(),
            force_stacking_context: false,
            hoist_enabled: false,
            collapsed_top_child: None,
            hoisted: Vec::new(),
            measure_auto_height_node: None,
            next_stack_order: 0,
            first_line_indent: 0.0,
        }
    }

    #[inline]
    pub(crate) fn effective_box_style(&mut self, node: NodeId) -> BoxStyle {
        let mut s = *self.styles.box_style(node);
        if self.measure_auto_height_node == Some(node) {
            self.measure_auto_height_node = None;
            s.height = css::CompactLength::AUTO;
            s.min_height = css::CompactLength::AUTO;
            s.max_height = css::CompactLength::AUTO;
        }
        s
    }

    #[inline]
    pub(crate) fn alloc_stack_order(&mut self) -> usize {
        let o = self.next_stack_order;
        self.next_stack_order += 1;
        o
    }

    pub(crate) fn enter_stacking_scope(&mut self, node: NodeId, style: &BoxStyle) -> bool {
        let forced = std::mem::take(&mut self.force_stacking_context);
        let creates_sc = self.stacking_frames.is_empty()
            || forced
            || style.has_transform()
            || style.has_extra_stacking_trigger()
            || style.opacity < 255
            || (style.position != Position::Static && self.styles.z_index(node).is_some())
            || matches!(style.position, Position::Fixed | Position::Sticky);
        if creates_sc {
            self.stacking_frames.push(Vec::new());
        }
        creates_sc
    }

    #[inline]
    pub(crate) fn deferred_fixed_len(&self) -> usize {
        self.stacking_frames.last().map_or(0, |f| f.len())
    }

    #[inline]
    pub(crate) fn push_deferred_fixed(&mut self, entry: DeferredFixedEntry) {
        if let Some(frame) = self.stacking_frames.last_mut() {
            frame.push(entry);
        }
    }

    pub(crate) fn shift_deferred_fixed_static_pos(&mut self, from_idx: usize, dx: f32, dy: f32) {
        if (dx != 0.0 || dy != 0.0)
            && let Some(frame) = self.stacking_frames.last_mut()
        {
            for entry in frame.iter_mut().skip(from_idx) {
                entry.static_pos.0 += dx;
                entry.static_pos.1 += dy;
            }
        }
    }

    #[inline]
    pub(crate) fn pop_stacking_scope(&mut self) -> Vec<DeferredFixedEntry> {
        self.stacking_frames.pop().unwrap_or_default()
    }

    /// Returns `true` if `node` establishes an independent Block Formatting Context (CSS 2.1 §9.4.1).
    #[inline]
    pub fn establishes_bfc(&self, node: NodeId) -> bool {
        if self.dom.kind(node) != NodeKind::Element {
            return true;
        }
        // CSS 2.1 §9.4.1: Only the root element (`<html>`) establishes a BFC automatically;
        // `<body>` is a normal block box unless one of its CSS properties creates a BFC.
        if self.dom.tag(node) == TagId::Html {
            return true;
        }
        if let Some(style_attr) = self.dom.attr(node, "style")
            && style_attr.contains("flow-root")
        {
            return true;
        }
        let style = self.styles.box_style(node);
        style.overflow != Overflow::Visible
            || style.overflow_x() != Overflow::Visible
            || style.overflow_y() != Overflow::Visible
            || style.float != Float::None
            || style.is_flow_root()
            || style.is_out_of_flow_positioned()
            || matches!(
                style.display,
                Display::InlineBlock
                    | Display::Flex
                    | Display::InlineFlex
                    | Display::Grid
                    | Display::InlineGrid
                    | Display::Table
                    | Display::TableCell
            )
            // A stray row group is wrapped in an anonymous table, which is a BFC root.
            || (matches!(
                style.display,
                Display::TableRowGroup | Display::TableHeaderGroup | Display::TableFooterGroup
            ) && self.has_table_row_child(node))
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

    /// Returns `true` if `node` has a rendered `display: table-row` child.
    pub(crate) fn has_table_row_child(&self, node: NodeId) -> bool {
        self.dom.children(node).any(|c| {
            self.dom.kind(c) == NodeKind::Element
                && !self.is_not_rendered(c)
                && self.styles.box_style(c).display == Display::TableRow
        })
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
            if matches!(cd, Display::Inline | Display::Contents) && self.inline_contains_block(child)
            {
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
                border_radius: style.border_radius,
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

    /// Emits `DrawCmd::OutlineRect` outside the box's clip/border without affecting geometry.
    pub fn emit_outline(&mut self, node: NodeId, border_box: [f32; 4]) {
        let style = self.styles.box_style(node);
        if self.styles.inherited(node).visibility == Visibility::Hidden || style.opacity == 0 {
            return;
        }
        if border_box[2] <= 0.0 || border_box[3] <= 0.0 {
            return;
        }
        let outline = self.styles.outline(node);
        if !outline.is_visible() || outline.color.is_transparent() {
            return;
        }
        let color = apply_opacity(outline.color, style.opacity);
        if color.a == 0 {
            return;
        }
        self.arena.display_list.push(DrawCmd::OutlineRect {
            rect: border_box,
            width: outline.width,
            style: outline.style,
            color,
            offset: outline.offset,
            border_radius: style.border_radius,
        });
    }

    /// Updates `arena.content_width`, clamping to `active_clip` when inside an overflow clip.
    #[inline]
    pub(crate) fn update_content_width(&mut self, right_x: f32) {
        let clamped = if let Some(ac) = self.active_clip {
            right_x.min(ac[0] + ac[2])
        } else {
            right_x
        };
        self.arena.content_width = self.arena.content_width.max(clamped);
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
            | DrawCmd::OutlineRect { color, .. }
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
            | DrawCmd::PopRoundedClip
            | DrawCmd::PushFixedLayer
            | DrawCmd::PopFixedLayer => {}
        }
    }
}

/// Flattened child entry produced by `display: contents` flattening.
#[derive(Copy, Clone, Debug)]
pub(crate) enum FlattenedItem {
    Node(NodeId),
    PseudoBefore(NodeId),
    PseudoAfter(NodeId),
}

/// Flattens `Display::Contents` children of `parent` while preserving `::before`/`::after`
/// pseudo-elements on `display: contents` elements.
pub(crate) fn collect_flattened_items(
    ctx: &LayoutContext<'_>,
    parent: NodeId,
    out: &mut Vec<FlattenedItem>,
    depth: u32,
) {
    if depth >= MAX_LAYOUT_DEPTH {
        return;
    }
    for child in ctx.dom.children(parent) {
        if ctx.is_not_rendered(child) {
            continue;
        }
        if ctx.dom.kind(child) == NodeKind::Element && ctx.styles.box_style(child).is_contents() {
            if let Some(before) = ctx.styles.before(child)
                && crate::pseudo::is_pseudo_rendered(before)
            {
                out.push(FlattenedItem::PseudoBefore(child));
            }
            collect_flattened_items(ctx, child, out, depth + 1);
            if let Some(after) = ctx.styles.after(child)
                && crate::pseudo::is_pseudo_rendered(after)
            {
                out.push(FlattenedItem::PseudoAfter(child));
            }
        } else {
            out.push(FlattenedItem::Node(child));
        }
    }
}

#[inline]
pub(crate) fn intersect_clip_rect(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    let x0 = a[0].max(b[0]);
    let y0 = a[1].max(b[1]);
    let x1 = (a[0] + a[2]).min(b[0] + b[2]);
    let y1 = (a[1] + a[3]).min(b[1] + b[3]);
    [x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0)]
}

pub(crate) struct ActiveClipState {
    cmd_idx: usize,
    is_rounded: bool,
    pad_x: f32,
    pad_y: f32,
    pad_w: f32,
    prev_clip: Option<[f32; 4]>,
    prev_content_w: f32,
    child_rect_start: usize,
}

pub(crate) fn begin_container_clip(
    ctx: &mut LayoutContext<'_>,
    node: NodeId,
    style: &BoxStyle,
    edges: &BoxEdges,
    border_box: [f32; 4],
    definite_content_h: Option<f32>,
    child_rect_start: usize,
) -> Option<ActiveClipState> {
    if !ctx.should_clip(node) {
        return None;
    }
    let pad_x = border_box[0] + edges.border[BoxStyle::LEFT];
    let pad_y = border_box[1] + edges.border[BoxStyle::TOP];
    let pad_w =
        (border_box[2] - edges.border[BoxStyle::LEFT] - edges.border[BoxStyle::RIGHT]).max(0.0);
    let avg_border =
        (edges.border[0] + edges.border[1] + edges.border[2] + edges.border[3]) * 0.25;
    let inner_r = style.border_radius.map(|r| (r as f32 - avg_border).max(0.0));
    let is_rounded = style.border_radius.iter().any(|&r| r > 0) && inner_r.iter().any(|&r| r > 0.0);
    let cmd_idx = ctx.arena.display_list.len();
    if is_rounded {
        ctx.arena.display_list.push(DrawCmd::PushRoundedClip {
            rect: [pad_x, pad_y, pad_w, 0.0],
            radii: inner_r,
        });
    } else {
        ctx.arena.display_list.push(DrawCmd::PushClip {
            rect: [pad_x, pad_y, pad_w, 0.0],
        });
    }

    let prev_clip = ctx.active_clip;
    let prev_content_w = ctx.arena.content_width;
    let layout_clip_h = definite_content_h
        .map(|ch| ch + edges.padding[BoxStyle::TOP] + edges.padding[BoxStyle::BOTTOM])
        .unwrap_or(1.0e9);
    let new_clip = [pad_x, pad_y, pad_w, layout_clip_h];
    ctx.active_clip = Some(match prev_clip {
        Some(pc) => intersect_clip_rect(pc, new_clip),
        None => new_clip,
    });

    Some(ActiveClipState {
        cmd_idx,
        is_rounded,
        pad_x,
        pad_y,
        pad_w,
        prev_clip,
        prev_content_w,
        child_rect_start,
    })
}

pub(crate) fn end_container_clip(
    ctx: &mut LayoutContext<'_>,
    state: ActiveClipState,
    edges: &BoxEdges,
    border_box: [f32; 4],
) -> (usize, usize) {
    let pad_h =
        (border_box[3] - edges.border[BoxStyle::TOP] - edges.border[BoxStyle::BOTTOM]).max(0.0);
    let final_pad_clip = [state.pad_x, state.pad_y, state.pad_w, pad_h];
    let pop_cmd_idx = ctx.arena.display_list.len();
    if state.is_rounded {
        if let DrawCmd::PushRoundedClip { rect, .. } = &mut ctx.arena.display_list[state.cmd_idx] {
            rect[3] = pad_h;
        }
        ctx.arena.display_list.push(DrawCmd::PopRoundedClip);
    } else {
        if let DrawCmd::PushClip { rect } = &mut ctx.arena.display_list[state.cmd_idx] {
            rect[3] = pad_h;
        }
        ctx.arena.display_list.push(DrawCmd::PopClip);
    }
    let eff_clip = match state.prev_clip {
        Some(pc) => intersect_clip_rect(pc, final_pad_clip),
        None => final_pad_clip,
    };
    let rect_end = ctx.arena.rects.len();
    if state.child_rect_start <= rect_end {
        clamp_rects_to_clip(&mut ctx.arena, state.child_rect_start..rect_end, eff_clip);
    }
    ctx.active_clip = state.prev_clip;
    ctx.arena.content_width = state.prev_content_w;
    ctx.update_content_width(border_box[0] + border_box[2]);
    (state.cmd_idx, pop_cmd_idx)
}

#[derive(Clone, Debug)]
pub(crate) struct ClosedClipState {
    pub(crate) clip_cmd_idx: usize,
    pub(crate) clip_pop_idx: usize,
    pub(crate) is_rounded: bool,
    pub(crate) pad_x: f32,
    pub(crate) pad_y: f32,
    pub(crate) pad_w: f32,
    pub(crate) prev_clip: Option<[f32; 4]>,
}

pub(crate) fn clamp_rects_to_clip(
    arena: &mut LayoutArena,
    rect_range: std::ops::Range<usize>,
    eff_clip: [f32; 4],
) {
    let cx0 = eff_clip[0];
    let cy0 = eff_clip[1];
    let cx1 = eff_clip[0] + eff_clip[2];
    let cy1 = eff_clip[1] + eff_clip[3];
    for i in rect_range {
        if arena.is_fixed_rect(i) {
            continue;
        }
        let r = &mut arena.rects[i];
        let x0 = r[0].max(cx0);
        let y0 = r[1].max(cy0);
        let x1 = (r[0] + r[2]).min(cx1);
        let y1 = (r[1] + r[3]).min(cy1);
        *r = [x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0)];
    }
}

pub(crate) fn close_container_clip_layout(
    ctx: &mut LayoutContext<'_>,
    state: ActiveClipState,
    right_x: f32,
) -> ClosedClipState {
    let clip_pop_idx = ctx.arena.display_list.len();
    if state.is_rounded {
        ctx.arena.display_list.push(DrawCmd::PopRoundedClip);
    } else {
        ctx.arena.display_list.push(DrawCmd::PopClip);
    }
    ctx.active_clip = state.prev_clip;
    ctx.arena.content_width = state.prev_content_w;
    ctx.update_content_width(right_x);
    ClosedClipState {
        clip_cmd_idx: state.cmd_idx,
        clip_pop_idx,
        is_rounded: state.is_rounded,
        pad_x: state.pad_x,
        pad_y: state.pad_y,
        pad_w: state.pad_w,
        prev_clip: state.prev_clip,
    }
}

pub(crate) fn update_closed_clip_height_and_clamp(
    ctx: &mut LayoutContext<'_>,
    ci: &ClosedClipState,
    pad_h: f32,
    rect_range: std::ops::Range<usize>,
) -> [f32; 4] {
    if ci.is_rounded {
        if let DrawCmd::PushRoundedClip { rect, .. } = &mut ctx.arena.display_list[ci.clip_cmd_idx]
        {
            rect[3] = pad_h;
        }
    } else if let DrawCmd::PushClip { rect } = &mut ctx.arena.display_list[ci.clip_cmd_idx] {
        rect[3] = pad_h;
    }
    let final_pad_clip = [ci.pad_x, ci.pad_y, ci.pad_w, pad_h];
    let eff_clip = match ci.prev_clip {
        Some(pc) => intersect_clip_rect(pc, final_pad_clip),
        None => final_pad_clip,
    };
    clamp_rects_to_clip(&mut ctx.arena, rect_range, eff_clip);
    eff_clip
}

/// Clamps content-box intrinsic widths against pixel `max-width` and `min-width`.
pub(crate) fn clamp_intrinsic_sizes(
    mut min_c: f32,
    mut max_c: f32,
    style: &BoxStyle,
    edges: &BoxEdges,
) -> IntrinsicSizes {
    if let Some(max_raw) = style.max_width.to_px_raw() {
        let max_bound = match style.box_sizing {
            BoxSizing::ContentBox => max_raw,
            BoxSizing::BorderBox => (max_raw - edges.horizontal_pb()).max(0.0),
        }
        .max(0.0);
        min_c = min_c.min(max_bound);
        max_c = max_c.min(max_bound);
    }
    if let Some(min_raw) = style.min_width.to_px_raw()
        && !style.min_width.is_zero()
    {
        let min_bound = match style.box_sizing {
            BoxSizing::ContentBox => min_raw,
            BoxSizing::BorderBox => (min_raw - edges.horizontal_pb()).max(0.0),
        }
        .max(0.0);
        min_c = min_c.max(min_bound);
        max_c = max_c.max(min_bound);
    }
    IntrinsicSizes {
        min_content: min_c.max(0.0),
        max_content: max_c.max(min_c).max(0.0),
    }
}

/// Applies `position: sticky` clamping against the nearest scrollport (or viewport fallback)
/// and containing block.
pub(crate) fn apply_sticky_offset(
    ctx: &mut LayoutContext<'_>,
    node: NodeId,
    rect_start: usize,
    cmd_start: usize,
    border_box: &mut [f32; 4],
) -> (f32, f32) {
    let inset = ctx.styles.inset_style(node);
    if inset.is_all_auto() {
        return (0.0, 0.0);
    }
    let sp = ctx.scrollport.unwrap_or([
        0.0,
        0.0,
        ctx.arena.viewport_width,
        ctx.arena.viewport_height,
    ]);
    let cb = ctx.containing_block;
    let mut dx = 0.0f32;
    let mut dy = 0.0f32;
    if let Some(t) = inset.top().resolve(sp[3]) {
        let min_y = sp[1] + t;
        if border_box[1] < min_y {
            let max_y = (cb[1] + cb[3] - border_box[3]).max(border_box[1]);
            dy = min_y.min(max_y) - border_box[1];
        }
    } else if let Some(b) = inset.bottom().resolve(sp[3]) {
        let max_y = sp[1] + sp[3] - b - border_box[3];
        if border_box[1] > max_y {
            let min_y = cb[1].min(border_box[1]);
            dy = max_y.max(min_y) - border_box[1];
        }
    }
    if let Some(l) = inset.left().resolve(sp[2]) {
        let min_x = sp[0] + l;
        if border_box[0] < min_x {
            let max_x = (cb[0] + cb[2] - border_box[2]).max(border_box[0]);
            dx = min_x.min(max_x) - border_box[0];
        }
    } else if let Some(r) = inset.right().resolve(sp[2]) {
        let max_x = sp[0] + sp[2] - r - border_box[2];
        if border_box[0] > max_x {
            let min_x = cb[0].min(border_box[0]);
            dx = max_x.max(min_x) - border_box[0];
        }
    }
    if dx != 0.0 || dy != 0.0 {
        translate_layout_range(&mut ctx.arena, rect_start, cmd_start, dx, dy);
        border_box[0] += dx;
        border_box[1] += dy;
    }
    (dx, dy)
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
        || style.has_extra_stacking_trigger()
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
    if style.position != css::Position::Static
        || style.has_transform()
        || style.has_extra_stacking_trigger()
        || style.opacity < 255
    {
        return (1, 0);
    }
    (0, 0)
}

/// Pushes the paint slice(s) of a block-level child laid out by `dispatch_layout`.
/// Any slices the child hoisted (`ctx.hoisted[hoisted_start..]`) keep their own stacking keys;
/// the rest of the child's command range keeps the child's key.
pub(crate) fn push_child_paint_slices(
    ctx: &mut LayoutContext<'_>,
    paint_slices: &mut Vec<(usize, usize, i8, i32, usize)>,
    hoisted_start: usize,
    range: (usize, usize),
    key: (i8, i32),
    order: usize,
) {
    let (c_start, c_end) = range;
    let mut hoisted: Vec<_> = ctx.hoisted.drain(hoisted_start.min(ctx.hoisted.len())..).collect();
    if hoisted.is_empty() {
        if c_end > c_start {
            paint_slices.push((c_start, c_end, key.0, key.1, order));
        }
        return;
    }
    hoisted.sort_by_key(|h| h.0);
    let mut cur = c_start;
    for &(s, e, layer, z, o) in &hoisted {
        if s > cur {
            paint_slices.push((cur, s, key.0, key.1, order));
        }
        paint_slices.push((s, e, layer, z, o));
        cur = cur.max(e);
    }
    if c_end > cur {
        paint_slices.push((cur, c_end, key.0, key.1, order));
    }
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
        .any(|w| (w[0].2, w[0].3, w[0].4) > (w[1].2, w[1].3, w[1].4) || w[0].0 > w[1].0);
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

/// Sorts `clipped_slices` (inside `display_list[clip_cmd_idx..=clip_pop_idx]`) together with
/// `unclipped_slices` (laid out after `clip_pop_idx`) by `(layer, z_index, dom_order)`,
/// wrapping each contiguous run of clipped slices in `PushClip`/`PopClip` (or
/// `PushRoundedClip`/`PopRoundedClip`) and keeping `unclipped_slices` outside any clip.
pub(crate) fn sort_clipped_stacking_context(
    display_list: &mut Vec<DrawCmd>,
    clip_cmd_idx: usize,
    children_cmd_start: usize,
    clip_pop_idx: usize,
    clipped_slices: &[(usize, usize, i8, i32, usize)],
    unclipped_slices: &[(usize, usize, i8, i32, usize)],
) {
    let mut tagged: Vec<(usize, usize, i8, i32, usize, bool)> =
        Vec::with_capacity(1 + clipped_slices.len() + unclipped_slices.len());
    if children_cmd_start > clip_cmd_idx + 1 {
        tagged.push((clip_cmd_idx + 1, children_cmd_start, 0, 0, 0, true));
    }
    for &(s, e, layer, z, order) in clipped_slices {
        if e > s {
            tagged.push((s, e, layer, z, order, true));
        }
    }
    for &(s, e, layer, z, order) in unclipped_slices {
        if e > s {
            tagged.push((s, e, layer, z, order, false));
        }
    }
    if tagged.is_empty() {
        return;
    }
    let needs_sort = tagged
        .windows(2)
        .any(|w| (w[0].2, w[0].3, w[0].4) > (w[1].2, w[1].3, w[1].4) || w[0].0 > w[1].0);
    if !needs_sort {
        return;
    }

    tagged.sort_by_key(|&(_, _, layer, z, order, _)| (layer, z, order));
    let push_cmd = display_list[clip_cmd_idx].clone();
    let pop_cmd = display_list[clip_pop_idx].clone();
    let tail = display_list.split_off(clip_cmd_idx);
    let mut reordered = Vec::with_capacity(tail.len() + 8);
    let mut in_clip = false;
    for &(s, e, _, _, _, is_clipped) in &tagged {
        if is_clipped {
            if !in_clip {
                reordered.push(push_cmd.clone());
                in_clip = true;
            }
        } else if in_clip {
            reordered.push(pop_cmd.clone());
            in_clip = false;
        }
        reordered.extend(tail[s - clip_cmd_idx..e - clip_cmd_idx].iter().cloned());
    }
    if in_clip {
        reordered.push(pop_cmd);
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
        | DrawCmd::OutlineRect { rect, .. }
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
        DrawCmd::PopClip
        | DrawCmd::PopRoundedClip
        | DrawCmd::PushFixedLayer
        | DrawCmd::PopFixedLayer => {}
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
        if arena.is_fixed_rect(i) {
            continue;
        }
        arena.rects[i][0] += dx;
        arena.rects[i][1] += dy;
        let nid = arena.node_ids[i];
        if nid.index() < arena.node_rects.len() {
            arena.node_rects[nid.index()] = [0.0; 4];
        }
    }
    for i in rect_range {
        if arena.is_fixed_rect(i) {
            continue;
        }
        let nid = arena.node_ids[i];
        let r = arena.rects[i];
        arena.record_node_rect(nid, r);
    }
    let mut fixed_depth: u32 = 0;
    for cmd in &mut arena.display_list[cmd_range] {
        match cmd {
            DrawCmd::PushFixedLayer => {
                fixed_depth += 1;
            }
            DrawCmd::PopFixedLayer => {
                fixed_depth = fixed_depth.saturating_sub(1);
            }
            _ if fixed_depth == 0 => {
                translate_draw_cmd(cmd, dx, dy);
            }
            _ => {}
        }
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

    let is_replaced = ctx.dom.kind(child) == NodeKind::Element
        && (matches!(
            ctx.dom.tag(child),
            TagId::Img | TagId::Svg | TagId::Input | TagId::Textarea | TagId::Select
        ) || crate::controls::is_renderable_image_object(ctx, child));

    let explicit_border_w =
        resolve_content_width(&style, &edges, cb[2]).map(|cw| cw + edges.horizontal_pb());
    let explicit_border_h =
        resolve_definite_content_height(&style, &edges, Some(cb[3])).map(|ch| ch + edges.vertical_pb());

    let (replaced_w, replaced_h) = if is_replaced {
        let tag = ctx.dom.tag(child);
        let (iw, ih) = if tag == TagId::Img || tag == TagId::Object {
            measure_image(ctx, child, cb[2])
        } else if tag == TagId::Svg {
            measure_svg(ctx, child, cb[2])
        } else {
            measure_form_control_with_height(ctx, child, cb[2], Some(cb[3]))
        };
        (Some(explicit_border_w.unwrap_or(iw)), Some(explicit_border_h.unwrap_or(ih)))
    } else {
        (explicit_border_w, explicit_border_h)
    };

    let shrink_w = |ctx: &LayoutContext<'_>, max_avail: f32| -> f32 {
        let intr = dispatch_measure_intrinsic(ctx, child);
        let max_b = (max_avail - edges.margin_left - edges.margin_right).max(0.0);
        let raw = (intr.max_content - edges.margin_left - edges.margin_right).max(0.0);
        let min_b = (intr.min_content - edges.margin_left - edges.margin_right).max(0.0);
        raw.min(max_b).max(min_b.min(max_b))
    };

    let (border_x, abs_w) = match (left, right, replaced_w) {
        (Some(l), Some(r), Some(w)) => {
            // CSS 2.1 §10.3.7 / §10.3.8: solve auto horizontal margins when left, right, width are non-auto.
            let rem = cb[2] - l - r - w;
            let ml = if edges.margin_left_auto && edges.margin_right_auto {
                if rem >= 0.0 { rem * 0.5 } else { 0.0 }
            } else if edges.margin_left_auto {
                rem - edges.margin_right
            } else {
                edges.margin_left
            };
            (cb[0] + l + ml, w)
        }
        (Some(l), Some(r), None) => {
            let w = (cb[2] - l - r - edges.margin_left - edges.margin_right).max(0.0);
            (cb[0] + l + edges.margin_left, w)
        }
        (Some(l), None, Some(w)) => (cb[0] + l + edges.margin_left, w),
        (Some(l), None, None) => {
            let w = shrink_w(ctx, (cb[2] - l).max(0.0));
            (cb[0] + l + edges.margin_left, w)
        }
        (None, Some(r), Some(w)) => (cb[0] + cb[2] - r - edges.margin_right - w, w),
        (None, Some(r), None) => {
            let w = shrink_w(ctx, (cb[2] - r).max(0.0));
            (cb[0] + cb[2] - r - edges.margin_right - w, w)
        }
        (None, None, Some(w)) => (static_pos.0 + edges.margin_left, w),
        (None, None, None) => {
            let w = shrink_w(ctx, cb[2]);
            (static_pos.0 + edges.margin_left, w)
        }
    };
    let abs_x = border_x - edges.margin_left;

    let mt_auto = style.margin_top().is_auto();
    let mb_auto = style.margin_bottom().is_auto();

    let (abs_y, forced_h, align_bottom) = match (top, bottom, replaced_h) {
        (Some(t), Some(b), Some(h)) => {
            // CSS 2.1 §10.6.4 / §10.6.5: solve auto vertical margins when top, bottom, height are non-auto.
            let rem = cb[3] - t - b - h;
            let mt = if mt_auto && mb_auto {
                rem * 0.5
            } else if mt_auto {
                rem - edges.margin_bottom
            } else {
                edges.margin_top
            };
            (cb[1] + t + mt, Some(h), None)
        }
        (Some(t), Some(b), None) => {
            let h = (cb[3] - t - b - edges.margin_top - edges.margin_bottom).max(0.0);
            (cb[1] + t + edges.margin_top, Some(h), None)
        }
        (Some(t), None, h_opt) => (cb[1] + t + edges.margin_top, h_opt, None),
        (None, Some(b), Some(h)) => (
            cb[1] + cb[3] - b - edges.margin_bottom - h,
            Some(h),
            None,
        ),
        (None, Some(b), None) => (cb[1], None, Some(b)),
        (None, None, h_opt) => (static_pos.1 + edges.margin_top, h_opt, None),
    };

    let is_fixed_layer = style.position == Position::Fixed && ctx.fixed_cb.is_none();
    if is_fixed_layer {
        ctx.arena.display_list.push(DrawCmd::PushFixedLayer);
    }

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

    if is_fixed_layer {
        let rect_end = ctx.arena.rects.len();
        if rect_end > rect_start {
            ctx.arena.fixed_rect_ranges.push((rect_start, rect_end));
        }
        ctx.arena.display_list.push(DrawCmd::PopFixedLayer);
    }
}

pub(crate) fn layout_deferred_fixed_entry(
    ctx: &mut LayoutContext<'_>,
    entry: DeferredFixedEntry,
    slices: &mut Vec<(usize, usize, i8, i32, usize)>,
) {
    let viewport_cb = [0.0, 0.0, ctx.arena.viewport_width, ctx.arena.viewport_height];
    let saved_cb = ctx.containing_block;
    let saved_fcb = ctx.fixed_cb;
    ctx.containing_block = viewport_cb;
    ctx.fixed_cb = None;
    let cmd_start = ctx.arena.display_list.len();
    match entry.target {
        DeferredFixedTarget::Node(node) => {
            layout_abspos_child(ctx, node, viewport_cb, entry.static_pos);
        }
        DeferredFixedTarget::Pseudo(pseudo) => {
            crate::pseudo::layout_pseudo_abspos(ctx, &pseudo, viewport_cb, entry.static_pos);
        }
    }
    let cmd_end = ctx.arena.display_list.len();
    if cmd_end > cmd_start {
        slices.push((cmd_start, cmd_end, entry.layer, entry.z_index, entry.order));
    }
    ctx.containing_block = saved_cb;
    ctx.fixed_cb = saved_fcb;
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
        ctx.force_stacking_context = false;
        return LayoutOutput::default();
    }
    let rect_start = ctx.arena.rects.len();
    let cmd_start = ctx.arena.display_list.len();
    let want_hoist = std::mem::take(&mut ctx.hoist_enabled);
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
            Display::Flex | Display::InlineFlex => {
                ctx.hoist_enabled = want_hoist;
                FlexFC.layout(ctx, node, constraints)
            }
            Display::Grid | Display::InlineGrid
                if !ctx.is_grid_as_flex_fallback(node)
                    || ctx
                        .styles
                        .grid_style(node)
                        .is_some_and(|g| !g.template_columns.is_empty()) =>
            {
                ctx.hoist_enabled = want_hoist;
                GridFC.layout(ctx, node, constraints)
            }
            Display::Grid | Display::InlineGrid => FlexFC.layout(ctx, node, constraints),
            Display::Table | Display::TableRow => TableFC.layout(ctx, node, constraints),
            // A stray row group is wrapped in an anonymous table (CSS 2.1 §17.2.1).
            Display::TableRowGroup | Display::TableHeaderGroup | Display::TableFooterGroup
                if ctx.has_table_row_child(node) =>
            {
                TableFC.layout(ctx, node, constraints)
            }
            _ if ctx.is_preformatted_block(node) => PreFC.layout(ctx, node, constraints),
            _ if ctx.is_grid_as_flex_fallback(node) => FlexFC.layout(ctx, node, constraints),
            _ => {
                ctx.hoist_enabled = want_hoist;
                BlockFC.layout(ctx, node, constraints)
            }
        }
    };
    ctx.hoist_enabled = false;
    ctx.forced_border_width = None;
    ctx.forced_border_height = None;
    ctx.force_stacking_context = false;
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
        measure_form_control_with_height(ctx, node, avail_w, constraints.available_height)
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
    ctx.update_content_width(rect[0] + rect[2]);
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
        Display::Table
            | Display::TableRow
            | Display::TableRowGroup
            | Display::TableHeaderGroup
            | Display::TableFooterGroup => TableFC.measure_intrinsic(ctx, node),
        _ if ctx.is_preformatted_block(node) => PreFC.measure_intrinsic(ctx, node),
        _ if ctx.is_grid_as_flex_fallback(node) => FlexFC.measure_intrinsic(ctx, node),
        _ => BlockFC.measure_intrinsic(ctx, node),
    }
}
