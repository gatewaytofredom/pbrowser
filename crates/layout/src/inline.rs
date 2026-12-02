//! Inline Formatting Context (`InlineFC`): word wrapping with real `FontSet` glyph
//! advance widths, `inline-block`, `<img>`, form controls, `<br>`, text alignment,
//! text decorations, and inline box backgrounds/hit-testing.

use std::borrow::Cow;

use core_arena::{NodeId, NodeKind, TagId};
use css::{
    Color, Display, OverflowWrap, TextAlign, TextDecoration, TextOverflow, TextTransform,
    TextWrapStyle, VerticalAlign, Visibility, WhiteSpace, WordBreak,
};

use crate::controls::{
    is_atomic_inline_element, measure_form_control, measure_image, measure_svg, paint_form_control,
    paint_image, paint_svg,
};
use crate::display_list::DrawCmd;
use crate::fc::{
    BoxEdges, DeferredFixedEntry, DeferredFixedTarget, FlattenedItem, FormattingContext,
    IntrinsicSizes, LayoutConstraints, LayoutContext, LayoutOutput, MAX_LAYOUT_DEPTH,
    apply_opacity, dispatch_layout, dispatch_measure_intrinsic,
};
use crate::fonts::FontId;
use crate::pseudo::{
    is_pseudo_rendered, layout_pseudo_abspos, layout_pseudo_box, measure_pseudo_intrinsic,
    pseudo_stacking_key,
};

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

#[derive(Copy, Clone, Debug, Default, PartialEq)]
struct InlineBoxDecor {
    bg_color: Color,
    border_color: Color,
    border_widths: [f32; 4],
    border_styles: [css::BorderStyle; 4],
    border_radius: [u8; 4],
    outline_width: f32,
    outline_style: css::BorderStyle,
    outline_color: Color,
    outline_offset: f32,
    font_size: f32,
    /// Font content-area height (`ascent - descent`, at least `font_size`) of the inline box.
    content_h: f32,
    /// Top / bottom padding + border of the inline box. CSS 2.1 §10.6.1: these extend the
    /// painted background beyond the content area without affecting the line box height.
    pad_top: f32,
    pad_bottom: f32,
    /// Element whose `background-image` layer (sparse `StyleTable::background`) paints this box.
    bg_owner: Option<NodeId>,
}

impl InlineBoxDecor {
    #[inline]
    fn has_visible_border(&self) -> bool {
        !self.border_color.is_transparent()
            && (0..4).any(|i| self.border_styles[i].is_visible() && self.border_widths[i] > 0.0)
    }

    #[inline]
    fn has_visible_outline(&self) -> bool {
        !self.outline_color.is_transparent()
            && self.outline_style.is_visible()
            && self.outline_width > 0.0
    }

    #[inline]
    fn is_visible(&self) -> bool {
        !self.bg_color.is_transparent()
            || self.bg_owner.is_some()
            || self.has_visible_border()
            || self.has_visible_outline()
    }
}

#[derive(Clone, Debug)]
enum InlineItem {
    Text {
        node_id: NodeId,
        text: String,
        is_space: bool,
        collapsible: bool,
        font_id: FontId,
        font_size: f32,
        line_height: f32,
        color: Color,
        decoration: TextDecoration,
        decor: InlineBoxDecor,
        visible: bool,
        nowrap: bool,
        text_wrap: TextWrapStyle,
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
        margin_top: f32,
        margin_bottom: f32,
    },
    PseudoBox {
        owner: NodeId,
        is_before: bool,
        width: f32,
        margin_left: f32,
        margin_right: f32,
    },
    /// Horizontal padding/border/margin space injected at start/end of inline element.
    InlineGap {
        width: f32,
        attach_to_next: bool,
        decor: InlineBoxDecor,
    },
    /// Zero-width marker recording the inline static position of an out-of-flow element.
    AbsPosAnchor { node_id: NodeId },
    /// Zero-width marker for an out-of-flow `::before`/`::after` pseudo-element on an inline descendant.
    AbsPosPseudo { owner: NodeId, is_before: bool },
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
        Self::layout_run_with_pseudo_owners(
            ctx,
            owner,
            owner,
            nodes,
            x,
            y,
            max_width,
            text_align,
            abs_anchors,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn layout_run_with_pseudo_owners(
        ctx: &mut LayoutContext<'_>,
        before_owner: Option<NodeId>,
        after_owner: Option<NodeId>,
        nodes: &[NodeId],
        x: f32,
        y: f32,
        max_width: f32,
        text_align: TextAlign,
        abs_anchors: &mut Vec<(NodeId, f32, f32)>,
    ) -> f32 {
        let entries: Vec<FlattenedItem> = nodes.iter().copied().map(FlattenedItem::Node).collect();
        Self::layout_flattened_run_with_pseudo_owners(
            ctx,
            before_owner,
            after_owner,
            &entries,
            x,
            y,
            max_width,
            text_align,
            abs_anchors,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn layout_flattened_run_with_pseudo_owners(
        ctx: &mut LayoutContext<'_>,
        before_owner: Option<NodeId>,
        after_owner: Option<NodeId>,
        entries: &[FlattenedItem],
        x: f32,
        y: f32,
        max_width: f32,
        text_align: TextAlign,
        abs_anchors: &mut Vec<(NodeId, f32, f32)>,
    ) -> f32 {
        let max_width = max_width.max(1.0);
        // Consume the block container's first-line `text-indent` before collecting items, so
        // nested inline-block layouts can neither see nor steal it.
        let first_line_indent = std::mem::take(&mut ctx.first_line_indent);
        let owner_or_parent =
            resolve_enclosing_inline_owner(ctx, before_owner, after_owner, entries);
        let base_tw = owner_or_parent
            .map(|n| ctx.styles.text_wrap(n))
            .unwrap_or_default();
        let ellipsis_active = base_tw.text_overflow == TextOverflow::Ellipsis
            && owner_or_parent.is_some_and(|n| ctx.should_clip(n));

        let mut items = Vec::new();
        let mut prev_was_space = true; // Trim leading whitespace at start of block/line.
        if let Some(owner_id) = before_owner
            && let Some(before) = ctx.styles.before(owner_id)
        {
            emit_pseudo_inline_items(
                ctx,
                owner_id,
                true,
                before,
                max_width,
                InlineBoxDecor::default(),
                TextDecoration::None,
                base_tw,
                &mut prev_was_space,
                &mut items,
            );
        }
        for &entry in entries {
            match entry {
                FlattenedItem::Node(n) => {
                    collect_inline_items(
                        ctx,
                        n,
                        max_width,
                        InlineBoxDecor::default(),
                        TextDecoration::None,
                        base_tw,
                        &mut prev_was_space,
                        &mut items,
                        0,
                    );
                }
                FlattenedItem::PseudoBefore(owner_id) => {
                    if let Some(before) = ctx.styles.before(owner_id) {
                        emit_pseudo_inline_items(
                            ctx,
                            owner_id,
                            true,
                            before,
                            max_width,
                            InlineBoxDecor::default(),
                            TextDecoration::None,
                            base_tw,
                            &mut prev_was_space,
                            &mut items,
                        );
                    }
                }
                FlattenedItem::PseudoAfter(owner_id) => {
                    if let Some(after) = ctx.styles.after(owner_id) {
                        emit_pseudo_inline_items(
                            ctx,
                            owner_id,
                            false,
                            after,
                            max_width,
                            InlineBoxDecor::default(),
                            TextDecoration::None,
                            base_tw,
                            &mut prev_was_space,
                            &mut items,
                        );
                    }
                }
            }
        }
        if let Some(owner_id) = after_owner
            && let Some(after) = ctx.styles.after(owner_id)
        {
            emit_pseudo_inline_items(
                ctx,
                owner_id,
                false,
                after,
                max_width,
                InlineBoxDecor::default(),
                TextDecoration::None,
                base_tw,
                &mut prev_was_space,
                &mut items,
            );
        }

        // Trim trailing collapsible whitespace.
        while matches!(
            items.last(),
            Some(InlineItem::Text {
                is_space: true,
                collapsible: true,
                ..
            })
        ) {
            items.pop();
        }

        if items.is_empty() {
            return 0.0;
        }
        // `text-indent` is modelled as a leading attach-to-next gap on the first line: it shares
        // the existing line-breaking, alignment and paint paths, may be negative (pushing
        // image-replacement text left so the clip culls it), and costs nothing when zero.
        if first_line_indent != 0.0 {
            items.insert(
                0,
                InlineItem::InlineGap {
                    width: first_line_indent,
                    attach_to_next: true,
                    decor: InlineBoxDecor::default(),
                },
            );
        }

        // Fast path when no floats are active: break all lines against `max_width` once.
        // When floats ARE active (CSS 2.1 §9.5), break and paint one line at a time so each
        // line box queries the exact horizontal span available at its own vertical band!
        if !ctx.active_floats.is_empty() {
            let mut cur_y = y;
            let mut idx = 0usize;
            let mut cur_line: Vec<InlineItem> = Vec::new();

            while idx < items.len() {
                // Skip leading collapsible spaces at the start of each line.
                while idx < items.len()
                    && matches!(
                        items[idx],
                        InlineItem::Text {
                            is_space: true,
                            collapsible: true,
                            ..
                        }
                    )
                {
                    idx += 1;
                }
                if idx >= items.len() {
                    break;
                }

                let (est_h, first_min_w) = match &items[idx] {
                    InlineItem::Text {
                        line_height, width, ..
                    } => ((*line_height).max(16.0), *width),
                    InlineItem::LineBreak { line_height } => ((*line_height).max(16.0), 0.0),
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
                    } => ((*height).max(1.0), margin_left + width + margin_right),
                    InlineItem::InlineBlock {
                        node_id,
                        width,
                        margin_left,
                        margin_right,
                        ..
                    } => {
                        let ib_style = ctx.styles.box_style(*node_id);
                        let ib_edges = BoxEdges::resolve(ib_style, max_width);
                        let h = ib_style
                            .height
                            .to_px_raw()
                            .map(|h| {
                                if ib_style.box_sizing == css::BoxSizing::BorderBox {
                                    h
                                } else {
                                    h + ib_edges.vertical_pb()
                                }
                            })
                            .unwrap_or(19.2)
                            .max(1.0);
                        (h, margin_left + width + margin_right)
                    }
                    InlineItem::PseudoBox {
                        width,
                        margin_left,
                        margin_right,
                        ..
                    } => (19.2, margin_left + width + margin_right),
                    InlineItem::InlineGap { width, .. } => (16.0, *width),
                    InlineItem::AbsPosAnchor { .. } | InlineItem::AbsPosPseudo { .. } => (16.0, 0.0),
                };
                let (line_y, line_x, line_w) = float_span_for_line(
                    &ctx.active_floats,
                    x,
                    max_width,
                    cur_y,
                    est_h,
                    first_min_w,
                );
                cur_y = line_y;
                let avail_w = line_w.max(1.0);

                cur_line.clear();
                let mut cur_w = 0.0f32;
                let mut can_break_before_nowrap = false;

                while idx < items.len() {
                    // Peek ahead over any leading `InlineGap { attach_to_next: true }` so leading
                    // padding/borders stay attached to the following content item during wrapping.
                    let mut lead_end = idx;
                    let mut lead_w = 0.0f32;
                    while lead_end < items.len() {
                        if let InlineItem::InlineGap {
                            width,
                            attach_to_next: true,
                            ..
                        } = &items[lead_end]
                        {
                            lead_w += *width;
                            lead_end += 1;
                        } else {
                            break;
                        }
                    }

                    if lead_end >= items.len() {
                        for g in items[idx..lead_end].iter().cloned() {
                            cur_line.push(g);
                        }
                        idx = lead_end;
                        break;
                    }

                    let is_nowrap_text = matches!(
                        items[lead_end],
                        InlineItem::Text {
                            is_space: false,
                            nowrap: true,
                            ..
                        }
                    );
                    if is_nowrap_text {
                        let mut end = lead_end;
                        let mut run_w = lead_w;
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

                    // Measure trailing `attach_to_next: false` gaps immediately following `lead_end`.
                    let mut trail_w = 0.0f32;
                    let mut t_idx = lead_end + 1;
                    while t_idx < items.len() {
                        if let InlineItem::InlineGap {
                            width,
                            attach_to_next: false,
                            ..
                        } = &items[t_idx]
                        {
                            trail_w += *width;
                            t_idx += 1;
                        } else {
                            break;
                        }
                    }

                    match &items[lead_end] {
                        InlineItem::LineBreak { .. } => {
                            for g in items[idx..lead_end].iter().cloned() {
                                cur_line.push(g);
                            }
                            cur_line.push(items[lead_end].clone());
                            idx = lead_end + 1;
                            break;
                        }
                        InlineItem::Text {
                            text,
                            is_space: true,
                            collapsible,
                            width,
                            nowrap,
                            font_id,
                            font_size,
                            ..
                        } => {
                            if !*collapsible
                                && !*nowrap
                                && cur_w + lead_w + *width > avail_w
                            {
                                if text.chars().count() > 1 {
                                    let had_content = !cur_line.is_empty();
                                    for g in items[idx..lead_end].iter().cloned() {
                                        cur_line.push(g);
                                    }
                                    cur_w += lead_w;
                                    let rem_avail = (avail_w - cur_w).max(0.0);
                                    let item_clone = items[lead_end].clone();
                                    if let Some((head, tail)) = split_text_head_tail(
                                        ctx,
                                        item_clone,
                                        *font_id,
                                        *font_size,
                                        rem_avail,
                                        !had_content,
                                    ) {
                                        cur_line.push(head);
                                        items[lead_end] = tail;
                                        idx = lead_end;
                                        break;
                                    } else if had_content {
                                        cur_line.truncate(cur_line.len() - (lead_end - idx));
                                        break;
                                    }
                                } else if !cur_line.is_empty() {
                                    break;
                                }
                            }
                            if !cur_line.is_empty() || !*collapsible {
                                for g in items[idx..lead_end].iter().cloned() {
                                    cur_line.push(g);
                                }
                                cur_w += lead_w + *width;
                                cur_line.push(items[lead_end].clone());
                                can_break_before_nowrap = !*nowrap;
                            }
                            idx = lead_end + 1;
                        }
                        InlineItem::Text {
                            text,
                            width,
                            nowrap,
                            text_wrap,
                            font_id,
                            font_size,
                            ..
                        } => {
                            let is_break_all = text_wrap.word_break == WordBreak::BreakAll;
                            let allow_overlong_split = is_break_all
                                || text_wrap.overflow_wrap != css::OverflowWrap::Normal;
                            let can_split_overlong = !*nowrap
                                && allow_overlong_split
                                && text.chars().count() > 1
                                && (*width + lead_w > avail_w
                                    || (is_break_all && cur_w + lead_w + *width > avail_w));

                            if !*nowrap
                                && !is_break_all
                                && !cur_line.is_empty()
                                && cur_w + lead_w + *width + trail_w > avail_w
                            {
                                break;
                            }

                            if can_split_overlong {
                                let had_content = !cur_line.is_empty();
                                for g in items[idx..lead_end].iter().cloned() {
                                    cur_line.push(g);
                                }
                                cur_w += lead_w;
                                let rem_avail = (avail_w - cur_w).max(0.0);
                                let item_clone = items[lead_end].clone();
                                if let Some((head, tail)) = split_text_head_tail(
                                    ctx,
                                    item_clone,
                                    *font_id,
                                    *font_size,
                                    rem_avail,
                                    !had_content,
                                ) {
                                    cur_line.push(head);
                                    items[lead_end] = tail;
                                    idx = lead_end;
                                    break;
                                } else if had_content {
                                    // Could not fit even 1 char with leading gaps; wrap before leading gaps.
                                    cur_line.truncate(cur_line.len() - (lead_end - idx));
                                    break;
                                }
                            }

                            for g in items[idx..lead_end].iter().cloned() {
                                cur_line.push(g);
                            }
                            cur_w += lead_w + *width;
                            cur_line.push(items[lead_end].clone());
                            can_break_before_nowrap = false;
                            idx = lead_end + 1;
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
                        }
                        | InlineItem::PseudoBox {
                            width,
                            margin_left,
                            margin_right,
                            ..
                        } => {
                            let total_w = margin_left + width + margin_right;
                            if !cur_line.is_empty() && cur_w + lead_w + total_w + trail_w > avail_w
                            {
                                break;
                            }
                            for g in items[idx..lead_end].iter().cloned() {
                                cur_line.push(g);
                            }
                            cur_w += lead_w + total_w;
                            cur_line.push(items[lead_end].clone());
                            can_break_before_nowrap = true;
                            idx = lead_end + 1;
                        }
                        InlineItem::InlineGap { width, .. } => {
                            cur_w += lead_w + *width;
                            for g in items[idx..=lead_end].iter().cloned() {
                                cur_line.push(g);
                            }
                            idx = lead_end + 1;
                        }
                        InlineItem::AbsPosAnchor { .. } | InlineItem::AbsPosPseudo { .. } => {
                            for g in items[idx..=lead_end].iter().cloned() {
                                cur_line.push(g);
                            }
                            idx = lead_end + 1;
                        }
                    }
                }

                trim_line_trailing_space(&mut cur_line);
                if ellipsis_active {
                    apply_text_ellipsis(ctx, &mut cur_line, avail_w);
                }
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
            // Peek ahead over leading `InlineGap { attach_to_next: true }` so leading padding/border
            // wraps together with its adjacent content item and never leaves an orphan bar at EOL.
            let mut lead_end = idx;
            let mut lead_w = 0.0f32;
            while lead_end < items.len() {
                if let InlineItem::InlineGap {
                    width,
                    attach_to_next: true,
                    ..
                } = &items[lead_end]
                {
                    lead_w += *width;
                    lead_end += 1;
                } else {
                    break;
                }
            }

            if lead_end >= items.len() {
                for g in items[idx..lead_end].iter().cloned() {
                    cur_line.push(g);
                }
                break;
            }

            let is_nowrap_text = matches!(
                items[lead_end],
                InlineItem::Text {
                    is_space: false,
                    nowrap: true,
                    ..
                }
            );
            if is_nowrap_text {
                let mut end = lead_end;
                let mut run_w = lead_w;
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

            let mut trail_w = 0.0f32;
            let mut t_idx = lead_end + 1;
            while t_idx < items.len() {
                if let InlineItem::InlineGap {
                    width,
                    attach_to_next: false,
                    ..
                } = &items[t_idx]
                {
                    trail_w += *width;
                    t_idx += 1;
                } else {
                    break;
                }
            }

            let item = items[lead_end].clone();
            let lead_slice_start = idx;
            idx = lead_end + 1;
            match item {
                InlineItem::LineBreak { .. } => {
                    for g in items[lead_slice_start..lead_end].iter().cloned() {
                        cur_line.push(g);
                    }
                    trim_line_trailing_space(&mut cur_line);
                    lines.push(std::mem::take(&mut cur_line));
                    lines.last_mut().unwrap().push(item);
                    cur_w = 0.0;
                    can_break_before_nowrap = false;
                }
                InlineItem::Text {
                    ref text,
                    is_space: true,
                    collapsible,
                    width,
                    nowrap,
                    font_id,
                    font_size,
                    ..
                } => {
                    if cur_line.is_empty() && collapsible {
                        continue;
                    }
                    if !collapsible && !nowrap && cur_w + lead_w + width > max_width {
                        if text.chars().count() > 1 {
                            for g in items[lead_slice_start..lead_end].iter().cloned() {
                                cur_line.push(g);
                            }
                            cur_w += lead_w;
                            split_overlong_word(
                                ctx,
                                item,
                                font_id,
                                font_size,
                                max_width,
                                &mut lines,
                                &mut cur_line,
                                &mut cur_w,
                            );
                            can_break_before_nowrap = true;
                            continue;
                        } else if !cur_line.is_empty() {
                            lines.push(std::mem::take(&mut cur_line));
                            cur_w = 0.0;
                        }
                    }
                    for g in items[lead_slice_start..lead_end].iter().cloned() {
                        cur_line.push(g);
                    }
                    cur_w += lead_w + width;
                    cur_line.push(item);
                    can_break_before_nowrap = !nowrap;
                }
                InlineItem::Text {
                    ref text,
                    width,
                    nowrap,
                    text_wrap,
                    font_id,
                    font_size,
                    ..
                } => {
                    let is_break_all = text_wrap.word_break == WordBreak::BreakAll;
                    if !nowrap
                        && !is_break_all
                        && !cur_line.is_empty()
                        && cur_w + lead_w + width + trail_w > max_width
                    {
                        trim_line_trailing_space(&mut cur_line);
                        lines.push(std::mem::take(&mut cur_line));
                        cur_w = 0.0;
                    }
                    for g in items[lead_slice_start..lead_end].iter().cloned() {
                        cur_line.push(g);
                    }
                    cur_w += lead_w;

                    let allow_mid_word =
                        is_break_all || text_wrap.overflow_wrap != OverflowWrap::Normal;
                    let needs_split = allow_mid_word
                        && !nowrap
                        && text.chars().count() > 1
                        && cur_w + width > max_width;
                    if needs_split {
                        split_overlong_word(
                            ctx,
                            item,
                            font_id,
                            font_size,
                            max_width,
                            &mut lines,
                            &mut cur_line,
                            &mut cur_w,
                        );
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
                }
                | InlineItem::PseudoBox {
                    width,
                    margin_left,
                    margin_right,
                    ..
                } => {
                    let total_w = margin_left + width + margin_right;
                    if !cur_line.is_empty() && cur_w + lead_w + total_w + trail_w > max_width {
                        trim_line_trailing_space(&mut cur_line);
                        lines.push(std::mem::take(&mut cur_line));
                        cur_w = 0.0;
                    }
                    for g in items[lead_slice_start..lead_end].iter().cloned() {
                        cur_line.push(g);
                    }
                    cur_w += lead_w + total_w;
                    cur_line.push(item);
                    can_break_before_nowrap = true;
                }
                InlineItem::InlineGap { width, .. } => {
                    for g in items[lead_slice_start..lead_end].iter().cloned() {
                        cur_line.push(g);
                    }
                    cur_w += lead_w + width;
                    cur_line.push(item);
                }
                InlineItem::AbsPosAnchor { .. } | InlineItem::AbsPosPseudo { .. } => {
                    for g in items[lead_slice_start..lead_end].iter().cloned() {
                        cur_line.push(g);
                    }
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
        for mut line in lines {
            if ellipsis_active {
                apply_text_ellipsis(ctx, &mut line, max_width);
            }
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
        Self::measure_run_intrinsic_with_pseudo_owners(ctx, owner, owner, nodes)
    }

    pub(crate) fn measure_run_intrinsic_with_pseudo_owners(
        ctx: &LayoutContext<'_>,
        before_owner: Option<NodeId>,
        after_owner: Option<NodeId>,
        nodes: &[NodeId],
    ) -> IntrinsicSizes {
        let entries: Vec<FlattenedItem> = nodes.iter().copied().map(FlattenedItem::Node).collect();
        Self::measure_flattened_run_intrinsic_with_pseudo_owners(
            ctx,
            before_owner,
            after_owner,
            &entries,
        )
    }

    pub(crate) fn measure_flattened_run_intrinsic_with_pseudo_owners(
        ctx: &LayoutContext<'_>,
        before_owner: Option<NodeId>,
        after_owner: Option<NodeId>,
        entries: &[FlattenedItem],
    ) -> IntrinsicSizes {
        let owner_or_parent =
            resolve_enclosing_inline_owner(ctx, before_owner, after_owner, entries);
        let base_tw = owner_or_parent
            .map(|n| ctx.styles.text_wrap(n))
            .unwrap_or_default();
        let mut items = Vec::new();
        let mut prev_was_space = true;
        if let Some(owner_id) = before_owner
            && let Some(before) = ctx.styles.before(owner_id)
        {
            emit_pseudo_inline_items(
                ctx,
                owner_id,
                true,
                before,
                0.0,
                InlineBoxDecor::default(),
                TextDecoration::None,
                base_tw,
                &mut prev_was_space,
                &mut items,
            );
        }
        for &entry in entries {
            // Pass `max_width = 0.0` (indefinite) during intrinsic measurement so percentage
            // widths on `<input>`, `<img>`, `<svg>`, and `inline-block` do not resolve against
            // a giant sentinel width and blow up table column `min-content` widths.
            match entry {
                FlattenedItem::Node(n) => {
                    collect_inline_items(
                        ctx,
                        n,
                        0.0,
                        InlineBoxDecor::default(),
                        TextDecoration::None,
                        base_tw,
                        &mut prev_was_space,
                        &mut items,
                        0,
                    );
                }
                FlattenedItem::PseudoBefore(owner_id) => {
                    if let Some(before) = ctx.styles.before(owner_id) {
                        emit_pseudo_inline_items(
                            ctx,
                            owner_id,
                            true,
                            before,
                            0.0,
                            InlineBoxDecor::default(),
                            TextDecoration::None,
                            base_tw,
                            &mut prev_was_space,
                            &mut items,
                        );
                    }
                }
                FlattenedItem::PseudoAfter(owner_id) => {
                    if let Some(after) = ctx.styles.after(owner_id) {
                        emit_pseudo_inline_items(
                            ctx,
                            owner_id,
                            false,
                            after,
                            0.0,
                            InlineBoxDecor::default(),
                            TextDecoration::None,
                            base_tw,
                            &mut prev_was_space,
                            &mut items,
                        );
                    }
                }
            }
        }
        if let Some(owner_id) = after_owner
            && let Some(after) = ctx.styles.after(owner_id)
        {
            emit_pseudo_inline_items(
                ctx,
                owner_id,
                false,
                after,
                0.0,
                InlineBoxDecor::default(),
                TextDecoration::None,
                base_tw,
                &mut prev_was_space,
                &mut items,
            );
        }
        while matches!(
            items.last(),
            Some(InlineItem::Text {
                is_space: true,
                collapsible: true,
                ..
            })
        ) {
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
                    node_id,
                    ref text,
                    is_space,
                    font_id,
                    font_size,
                    width,
                    nowrap,
                    text_wrap,
                    ..
                } => {
                    line_w += width;
                    if nowrap {
                        nowrap_run_w += width;
                        min_w = min_w.max(nowrap_run_w);
                    } else {
                        nowrap_run_w = 0.0;
                        if !is_space {
                            if text_wrap.overflow_wrap == OverflowWrap::Anywhere
                                || text_wrap.word_break == WordBreak::BreakAll
                            {
                                let max_char_w = text
                                    .chars()
                                    .map(|ch| {
                                        ctx.fonts.char_advance_ls(
                                            font_id,
                                            ch,
                                            font_size,
                                            item_letter_spacing(ctx, node_id),
                                        )
                                    })
                                    .fold(0.0f32, f32::max);
                                min_w = min_w.max(max_char_w);
                            } else {
                                min_w = min_w.max(width);
                            }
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
                InlineItem::InlineBlock { node_id, .. } => {
                    // `dispatch_measure_intrinsic` already returns margin-box sizes.
                    let intr = dispatch_measure_intrinsic(ctx, node_id);
                    min_w = min_w.max(intr.min_content);
                    line_w += intr.max_content;
                    nowrap_run_w = 0.0;
                }
                InlineItem::PseudoBox {
                    owner: p_owner,
                    is_before,
                    margin_left,
                    margin_right,
                    ..
                } => {
                    let pseudo = if is_before {
                        ctx.styles.before(p_owner)
                    } else {
                        ctx.styles.after(p_owner)
                    };
                    if let Some(p) = pseudo {
                        let intr = measure_pseudo_intrinsic(ctx, p);
                        min_w = min_w.max(intr.min_content + margin_left + margin_right);
                        line_w += intr.max_content + margin_left + margin_right;
                    }
                    nowrap_run_w = 0.0;
                }
                InlineItem::InlineGap { width, .. } => {
                    line_w += width;
                }
                InlineItem::AbsPosAnchor { .. } | InlineItem::AbsPosPseudo { .. } => {}
            }
        }

        max_w = max_w.max(line_w);
        IntrinsicSizes {
            min_content: min_w,
            max_content: max_w.max(min_w),
        }
    }
}

#[inline]
fn merge_text_wrap(base: TextWrapStyle, own: TextWrapStyle) -> TextWrapStyle {
    TextWrapStyle {
        overflow_wrap: if own.overflow_wrap != OverflowWrap::Normal {
            own.overflow_wrap
        } else {
            base.overflow_wrap
        },
        word_break: if own.word_break != WordBreak::Normal {
            own.word_break
        } else {
            base.word_break
        },
        text_overflow: if own.text_overflow != TextOverflow::Clip {
            own.text_overflow
        } else {
            base.text_overflow
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_inline_items(
    ctx: &LayoutContext<'_>,
    node: NodeId,
    max_width: f32,
    inherited_decor: InlineBoxDecor,
    inherited_dec: TextDecoration,
    inherited_tw: TextWrapStyle,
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
            let line_height = inh.line_height;
            let color = inh.color;
            let visible = inh.visibility == Visibility::Visible;
            let preserve_ws = matches!(inh.white_space, WhiteSpace::Pre | WhiteSpace::PreWrap);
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

            let transformed = apply_text_transform(raw, inh.text_transform, *prev_was_space);
            tokenize_text_into_items(
                ctx,
                node,
                &transformed,
                font_id,
                font_size,
                line_height,
                color,
                dec,
                inherited_decor,
                visible,
                nowrap,
                preserve_ws,
                inherited_tw,
                v_align,
                prev_was_space,
                out,
            );
        }
        NodeKind::Element => {
            let tag = ctx.dom.tag(node);
            let style = ctx.styles.box_style(node);
            let inh = ctx.styles.inherited(node);
            let tw = merge_text_wrap(inherited_tw, ctx.styles.text_wrap(node));

            if ctx.is_visually_hidden_sr_only(node) || style.opacity == 0 {
                return;
            }
            if style.is_out_of_flow_positioned() {
                out.push(InlineItem::AbsPosAnchor { node_id: node });
                return;
            }

            if tag == TagId::Br {
                out.push(InlineItem::LineBreak {
                    line_height: inh.line_height,
                });
                *prev_was_space = true;
                return;
            }

            if style.is_contents() {
                if let Some(before) = ctx.styles.before(node) {
                    emit_pseudo_inline_items(
                        ctx,
                        node,
                        true,
                        before,
                        max_width,
                        inherited_decor,
                        inherited_dec,
                        tw,
                        prev_was_space,
                        out,
                    );
                }
                for child in ctx.dom.children(node) {
                    collect_inline_items(
                        ctx,
                        child,
                        max_width,
                        inherited_decor,
                        inherited_dec,
                        tw,
                        prev_was_space,
                        out,
                        depth + 1,
                    );
                }
                if let Some(after) = ctx.styles.after(node) {
                    emit_pseudo_inline_items(
                        ctx,
                        node,
                        false,
                        after,
                        max_width,
                        inherited_decor,
                        inherited_dec,
                        tw,
                        prev_was_space,
                        out,
                    );
                }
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
                    let cw = match style.box_sizing {
                        css::BoxSizing::ContentBox => explicit + edges.horizontal_pb(),
                        css::BoxSizing::BorderBox => explicit,
                    };
                    crate::fc::clamp_width(
                        (cw - edges.horizontal_pb()).max(0.0),
                        style,
                        &edges,
                        max_width.max(0.0),
                    ) + edges.horizontal_pb()
                } else {
                    let intr = dispatch_measure_intrinsic(ctx, node);
                    // `dispatch_measure_intrinsic` includes horizontal margins; subtract them so
                    // `InlineItem::InlineBlock.width` is consistently the border-box width.
                    let pref_max =
                        (intr.max_content - edges.margin_left - edges.margin_right).max(0.0);
                    let pref_min =
                        (intr.min_content - edges.margin_left - edges.margin_right).max(0.0);
                    let avail_border =
                        (max_width - edges.margin_left - edges.margin_right).max(0.0);
                    if max_width > 0.0 {
                        pref_max.min(avail_border).max(pref_min)
                    } else {
                        pref_max
                    }
                };
                out.push(InlineItem::InlineBlock {
                    node_id: node,
                    width: w,
                    margin_left: edges.margin_left,
                    margin_right: edges.margin_right,
                    margin_top: edges.margin_top,
                    margin_bottom: edges.margin_bottom,
                });
                *prev_was_space = false;
                return;
            }

            // Regular inline element (span, a, b, i, code, small, font, etc.)
            let edges = BoxEdges::resolve(style, max_width);
            let bg = if !style.background_color.is_transparent() {
                apply_opacity(style.background_color, style.opacity)
            } else {
                inherited_decor.bg_color
            };
            let outline = ctx.styles.outline(node);
            let has_outline = outline.is_visible()
                && !outline.color.is_transparent()
                && inh.visibility == Visibility::Visible;
            let has_bg_image = has_background_image(ctx, node);
            let own_has_box = !style.background_color.is_transparent()
                || has_bg_image
                || (style.has_visible_border() && !style.border_color.is_transparent())
                || has_outline;
            let decor = if own_has_box {
                InlineBoxDecor {
                    bg_color: bg,
                    border_color: if style.has_visible_border() {
                        apply_opacity(style.border_color, style.opacity)
                    } else {
                        Color::TRANSPARENT
                    },
                    border_widths: edges.border,
                    border_styles: style.border_style,
                    border_radius: [0; 4],
                    outline_width: if has_outline { outline.width } else { 0.0 },
                    outline_style: if has_outline {
                        outline.style
                    } else {
                        css::BorderStyle::None
                    },
                    outline_color: if has_outline {
                        apply_opacity(outline.color, style.opacity)
                    } else {
                        Color::TRANSPARENT
                    },
                    outline_offset: if has_outline { outline.offset } else { 0.0 },
                    font_size: inh.font_size.max(1.0),
                    content_h: content_area_height(ctx, inh),
                    pad_top: edges.padding[0] + edges.border[0],
                    pad_bottom: edges.padding[2] + edges.border[2],
                    bg_owner: has_bg_image.then_some(node),
                }
            } else {
                inherited_decor
            };
            let dec = if inh.text_decoration != TextDecoration::None {
                inh.text_decoration
            } else {
                inherited_dec
            };

            let left_pb = edges.border[3] + edges.padding[3];
            let right_pb = edges.border[1] + edges.padding[1];
            if edges.margin_left > 0.0 {
                out.push(InlineItem::InlineGap {
                    width: edges.margin_left,
                    attach_to_next: true,
                    decor: InlineBoxDecor::default(),
                });
            }
            if left_pb > 0.0 {
                out.push(InlineItem::InlineGap {
                    width: left_pb,
                    attach_to_next: true,
                    decor,
                });
            }

            if let Some(before) = ctx.styles.before(node) {
                emit_pseudo_inline_items(
                    ctx,
                    node,
                    true,
                    before,
                    max_width,
                    decor,
                    dec,
                    tw,
                    prev_was_space,
                    out,
                );
            }

            for child in ctx.dom.children(node) {
                collect_inline_items(
                    ctx,
                    child,
                    max_width,
                    decor,
                    dec,
                    tw,
                    prev_was_space,
                    out,
                    depth + 1,
                );
            }

            if let Some(after) = ctx.styles.after(node) {
                emit_pseudo_inline_items(
                    ctx,
                    node,
                    false,
                    after,
                    max_width,
                    decor,
                    dec,
                    tw,
                    prev_was_space,
                    out,
                );
            }

            if right_pb > 0.0 {
                out.push(InlineItem::InlineGap {
                    width: right_pb,
                    attach_to_next: false,
                    decor,
                });
            }
            if edges.margin_right > 0.0 {
                out.push(InlineItem::InlineGap {
                    width: edges.margin_right,
                    attach_to_next: false,
                    decor: InlineBoxDecor::default(),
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
    is_before: bool,
    pseudo: &css::PseudoElementStyle,
    max_width: f32,
    inherited_decor: InlineBoxDecor,
    inherited_dec: TextDecoration,
    inherited_tw: TextWrapStyle,
    prev_was_space: &mut bool,
    out: &mut Vec<InlineItem>,
) {
    if !is_pseudo_rendered(pseudo) || pseudo.box_style.opacity == 0 {
        return;
    }
    let style = &pseudo.box_style;
    if style.is_out_of_flow_positioned() {
        out.push(InlineItem::AbsPosPseudo {
            owner: node,
            is_before,
        });
        return;
    }
    if matches!(
        style.display,
        Display::InlineBlock | Display::InlineFlex | Display::InlineGrid
    ) {
        let edges = BoxEdges::resolve(style, max_width);
        let intr = measure_pseudo_intrinsic(ctx, pseudo);
        let raw_w = (intr.max_content - edges.margin_left - edges.margin_right).max(0.0);
        let w = if max_width > 0.0 {
            raw_w.min(max_width)
        } else {
            raw_w
        };
        out.push(InlineItem::PseudoBox {
            owner: node,
            is_before,
            width: w,
            margin_left: edges.margin_left,
            margin_right: edges.margin_right,
        });
        *prev_was_space = false;
        return;
    }

    let inh = &pseudo.inherited;
    let font_id = FontId::from_inherited(inh);
    let font_size = inh.font_size.max(1.0);
    let line_height = inh.line_height;
    let color = inh.color;
    let visible = inh.visibility == Visibility::Visible;
    let preserve_ws = matches!(inh.white_space, WhiteSpace::Pre | WhiteSpace::PreWrap);
    let nowrap = matches!(inh.white_space, WhiteSpace::NoWrap | WhiteSpace::Pre);
    let edges = BoxEdges::resolve(style, max_width);
    let bg = if !style.background_color.is_transparent() {
        apply_opacity(style.background_color, style.opacity)
    } else {
        inherited_decor.bg_color
    };
    let own_has_box = !style.background_color.is_transparent()
        || (style.has_visible_border() && !style.border_color.is_transparent());
    let decor = if own_has_box {
        InlineBoxDecor {
            bg_color: bg,
            border_color: if style.has_visible_border() {
                apply_opacity(style.border_color, style.opacity)
            } else {
                Color::TRANSPARENT
            },
            border_widths: edges.border,
            border_styles: style.border_style,
            border_radius: style.border_radius,
            font_size,
            content_h: content_area_height(ctx, inh),
            pad_top: edges.padding[0] + edges.border[0],
            pad_bottom: edges.padding[2] + edges.border[2],
            ..InlineBoxDecor::default()
        }
    } else {
        inherited_decor
    };
    let dec = if inh.text_decoration != TextDecoration::None {
        inh.text_decoration
    } else {
        inherited_dec
    };
    let left_pb = edges.border[3] + edges.padding[3];
    let right_pb = edges.border[1] + edges.padding[1];
    if edges.margin_left > 0.0 {
        out.push(InlineItem::InlineGap {
            width: edges.margin_left,
            attach_to_next: true,
            decor: InlineBoxDecor::default(),
        });
    }
    if left_pb > 0.0 {
        out.push(InlineItem::InlineGap {
            width: left_pb,
            attach_to_next: true,
            decor,
        });
    }
    if !pseudo.content.is_empty() {
        let transformed =
            apply_text_transform(&pseudo.content, inh.text_transform, *prev_was_space);
        tokenize_text_into_items(
            ctx,
            node,
            &transformed,
            font_id,
            font_size,
            line_height,
            color,
            dec,
            decor,
            visible,
            nowrap,
            preserve_ws,
            inherited_tw,
            style.vertical_align,
            prev_was_space,
            out,
        );
    }
    if right_pb > 0.0 {
        out.push(InlineItem::InlineGap {
            width: right_pb,
            attach_to_next: false,
            decor,
        });
    }
    if edges.margin_right > 0.0 {
        out.push(InlineItem::InlineGap {
            width: edges.margin_right,
            attach_to_next: false,
            decor: InlineBoxDecor::default(),
        });
    }
}

/// Font content-area height for an inline box (matches the glyph box used by `baseline_offset`).
#[inline]
fn content_area_height(ctx: &LayoutContext<'_>, inh: &css::InheritedStyle) -> f32 {
    let size = inh.font_size.max(1.0);
    let lm = ctx.fonts.line_metrics(FontId::from_inherited(inh), size);
    (lm.ascent - lm.descent).max(size)
}

/// `true` when `node` has a non-`none` `background-image` layer (sparse side-table lookup).
#[inline]
fn has_background_image(ctx: &LayoutContext<'_>, node: NodeId) -> bool {
    ctx.styles
        .background(node)
        .is_some_and(|bg| !matches!(bg.image, css::BackgroundImage::None))
}

/// Computed `letter-spacing` for the node that owns an inline text item (for `::before`/`::after`
/// content this is the owning element). Read from the style table instead of being stored on
/// every `InlineItem::Text`, so the common `0.0` case costs no per-item memory.
#[inline]
fn item_letter_spacing(ctx: &LayoutContext<'_>, node_id: NodeId) -> f32 {
    ctx.styles.inherited(node_id).letter_spacing
}

/// Applies CSS `text-transform`. Borrows `raw` unchanged (zero allocation) for `none` and when
/// the text is already in the target case; allocates only when characters actually change.
/// `at_word_start` seeds `capitalize` across text-node boundaries (`prev_was_space`).
fn apply_text_transform(raw: &str, tt: TextTransform, at_word_start: bool) -> Cow<'_, str> {
    match tt {
        TextTransform::None => Cow::Borrowed(raw),
        TextTransform::Uppercase => {
            if raw.chars().all(|c| !c.is_lowercase()) {
                Cow::Borrowed(raw)
            } else {
                Cow::Owned(raw.to_uppercase())
            }
        }
        TextTransform::Lowercase => {
            if raw.chars().all(|c| !c.is_uppercase()) {
                Cow::Borrowed(raw)
            } else {
                Cow::Owned(raw.to_lowercase())
            }
        }
        TextTransform::Capitalize => {
            let mut start = at_word_start;
            let needs_change = raw.chars().any(|c| {
                let hit = start && c.is_lowercase();
                start = c.is_whitespace();
                hit
            });
            if !needs_change {
                return Cow::Borrowed(raw);
            }
            let mut out = String::with_capacity(raw.len());
            let mut start = at_word_start;
            for c in raw.chars() {
                if start && c.is_lowercase() {
                    out.extend(c.to_uppercase());
                } else {
                    out.push(c);
                }
                start = c.is_whitespace();
            }
            Cow::Owned(out)
        }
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
    decor: InlineBoxDecor,
    visible: bool,
    nowrap: bool,
    preserve_ws: bool,
    text_wrap: TextWrapStyle,
    vertical_align: VerticalAlign,
    prev_was_space: &mut bool,
    out: &mut Vec<InlineItem>,
) {
    if font_size <= 0.1 {
        return;
    }
    let ls = item_letter_spacing(ctx, node_id);
    let mut word = String::new();

    if preserve_ws {
        let mut spaces = String::new();
        let mut col = 0usize;
        let mut chars = raw.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '\r' | '\n' => {
                    if ch == '\r' && chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    if !word.is_empty() {
                        let w = ctx.fonts.measure_text_ls(font_id, &word, font_size, ls);
                        out.push(InlineItem::Text {
                            node_id,
                            text: std::mem::take(&mut word),
                            is_space: false,
                            collapsible: false,
                            font_id,
                            font_size,
                            line_height,
                            color,
                            decoration,
                            decor,
                            visible,
                            nowrap,
                            text_wrap,
                            vertical_align,
                            width: w,
                        });
                    }
                    if !spaces.is_empty() {
                        let sw = ctx.fonts.measure_text_ls(font_id, &spaces, font_size, ls);
                        out.push(InlineItem::Text {
                            node_id,
                            text: std::mem::take(&mut spaces),
                            is_space: true,
                            collapsible: false,
                            font_id,
                            font_size,
                            line_height,
                            color,
                            decoration,
                            decor,
                            visible,
                            nowrap,
                            text_wrap,
                            vertical_align,
                            width: sw,
                        });
                    }
                    out.push(InlineItem::LineBreak { line_height });
                    col = 0;
                    *prev_was_space = false;
                }
                ' ' | '\t' => {
                    if !word.is_empty() {
                        let w = ctx.fonts.measure_text_ls(font_id, &word, font_size, ls);
                        out.push(InlineItem::Text {
                            node_id,
                            text: std::mem::take(&mut word),
                            is_space: false,
                            collapsible: false,
                            font_id,
                            font_size,
                            line_height,
                            color,
                            decoration,
                            decor,
                            visible,
                            nowrap,
                            text_wrap,
                            vertical_align,
                            width: w,
                        });
                    }
                    if ch == '\t' {
                        let n_sp = 8 - (col % 8);
                        for _ in 0..n_sp {
                            spaces.push(' ');
                        }
                        col += n_sp;
                    } else {
                        spaces.push(' ');
                        col += 1;
                    }
                    *prev_was_space = false;
                }
                _ => {
                    if !spaces.is_empty() {
                        let sw = ctx.fonts.measure_text_ls(font_id, &spaces, font_size, ls);
                        out.push(InlineItem::Text {
                            node_id,
                            text: std::mem::take(&mut spaces),
                            is_space: true,
                            collapsible: false,
                            font_id,
                            font_size,
                            line_height,
                            color,
                            decoration,
                            decor,
                            visible,
                            nowrap,
                            text_wrap,
                            vertical_align,
                            width: sw,
                        });
                    }
                    word.push(ch);
                    col += 1;
                    *prev_was_space = false;
                }
            }
        }
        if !spaces.is_empty() {
            let sw = ctx.fonts.measure_text_ls(font_id, &spaces, font_size, ls);
            out.push(InlineItem::Text {
                node_id,
                text: spaces,
                is_space: true,
                collapsible: false,
                font_id,
                font_size,
                line_height,
                color,
                decoration,
                decor,
                visible,
                nowrap,
                text_wrap,
                vertical_align,
                width: sw,
            });
        }
        if !word.is_empty() {
            let w = ctx.fonts.measure_text_ls(font_id, &word, font_size, ls);
            out.push(InlineItem::Text {
                node_id,
                text: word,
                is_space: false,
                collapsible: false,
                font_id,
                font_size,
                line_height,
                color,
                decoration,
                decor,
                visible,
                nowrap,
                text_wrap,
                vertical_align,
                width: w,
            });
        }
        return;
    }

    for ch in raw.chars() {
        let is_ws = ch == ' ' || ch == '\t' || ch == '\n' || ch == '\r' || ch == '\x0c';
        if is_ws {
            if !word.is_empty() {
                let w = ctx.fonts.measure_text_ls(font_id, &word, font_size, ls);
                out.push(InlineItem::Text {
                    node_id,
                    text: std::mem::take(&mut word),
                    is_space: false,
                    collapsible: false,
                    font_id,
                    font_size,
                    line_height,
                    color,
                    decoration,
                    decor,
                    visible,
                    nowrap,
                    text_wrap,
                    vertical_align,
                    width: w,
                });
                *prev_was_space = false;
            }
            if !*prev_was_space {
                let sp_w = ctx.fonts.char_advance_ls(font_id, ' ', font_size, ls);
                out.push(InlineItem::Text {
                    node_id,
                    text: " ".to_string(),
                    is_space: true,
                    collapsible: true,
                    font_id,
                    font_size,
                    line_height,
                    color,
                    decoration,
                    decor,
                    visible,
                    nowrap,
                    text_wrap,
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
        let w = ctx.fonts.measure_text_ls(font_id, &word, font_size, ls);
        out.push(InlineItem::Text {
            node_id,
            text: word,
            is_space: false,
            collapsible: false,
            font_id,
            font_size,
            line_height,
            color,
            decoration,
            decor,
            visible,
            nowrap,
            text_wrap,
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
        is_space,
        collapsible,
        line_height,
        color,
        decoration,
        decor,
        visible,
        text_wrap,
        vertical_align,
        ..
    } = item
    else {
        return;
    };

    let ls = item_letter_spacing(ctx, node_id);
    let mut chunk = String::new();
    let mut chunk_w = 0.0f32;
    for ch in text.chars() {
        let cw = ctx.fonts.char_advance_ls(font_id, ch, font_size, ls);
        if (!chunk.is_empty() || !cur_line.is_empty()) && *cur_w + chunk_w + cw > max_width {
            if !chunk.is_empty() {
                cur_line.push(InlineItem::Text {
                    node_id,
                    text: std::mem::take(&mut chunk),
                    is_space,
                    collapsible,
                    font_id,
                    font_size,
                    line_height,
                    color,
                    decoration,
                    decor,
                    visible,
                    nowrap: false,
                    text_wrap,
                    vertical_align,
                    width: chunk_w,
                });
            }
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
            is_space,
            collapsible,
            font_id,
            font_size,
            line_height,
            color,
            decoration,
            decor,
            visible,
            nowrap: false,
            text_wrap,
            vertical_align,
            width: chunk_w,
        });
    }
}

fn split_text_head_tail(
    ctx: &LayoutContext<'_>,
    item: InlineItem,
    font_id: FontId,
    font_size: f32,
    rem_avail: f32,
    must_take_one: bool,
) -> Option<(InlineItem, InlineItem)> {
    let InlineItem::Text {
        node_id,
        text,
        is_space,
        collapsible,
        line_height,
        color,
        decoration,
        decor,
        visible,
        nowrap,
        text_wrap,
        vertical_align,
        ..
    } = item
    else {
        return None;
    };

    let ls = item_letter_spacing(ctx, node_id);
    let mut head = String::new();
    let mut head_w = 0.0f32;
    let mut split_byte = 0usize;
    for (byte_idx, ch) in text.char_indices() {
        let cw = ctx.fonts.char_advance_ls(font_id, ch, font_size, ls);
        if !head.is_empty() && head_w + cw > rem_avail {
            break;
        }
        if head.is_empty() && !must_take_one && cw > rem_avail {
            return None;
        }
        head.push(ch);
        head_w += cw;
        split_byte = byte_idx + ch.len_utf8();
    }
    if head.is_empty() || split_byte >= text.len() {
        return None;
    }
    let tail_str = text[split_byte..].to_string();
    let tail_w = ctx.fonts.measure_text_ls(font_id, &tail_str, font_size, ls);
    Some((
        InlineItem::Text {
            node_id,
            text: head,
            is_space,
            collapsible,
            font_id,
            font_size,
            line_height,
            color,
            decoration,
            decor,
            visible,
            nowrap,
            text_wrap,
            vertical_align,
            width: head_w,
        },
        InlineItem::Text {
            node_id,
            text: tail_str,
            is_space,
            collapsible,
            font_id,
            font_size,
            line_height,
            color,
            decoration,
            decor,
            visible,
            nowrap,
            text_wrap,
            vertical_align,
            width: tail_w,
        },
    ))
}

fn apply_text_ellipsis(ctx: &LayoutContext<'_>, line: &mut Vec<InlineItem>, max_width: f32) {
    let total_w: f32 = line
        .iter()
        .map(|it| match it {
            InlineItem::Text { width, .. } | InlineItem::InlineGap { width, .. } => *width,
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
            }
            | InlineItem::PseudoBox {
                width,
                margin_left,
                margin_right,
                ..
            } => margin_left + width + margin_right,
            _ => 0.0,
        })
        .sum();
    if total_w <= max_width + 0.5 {
        return;
    }

    let mut sample_text = None;
    for it in line.iter() {
        if let InlineItem::Text {
            node_id,
            font_id,
            font_size,
            line_height,
            color,
            decoration,
            decor,
            visible,
            text_wrap,
            vertical_align,
            ..
        } = it
        {
            sample_text = Some((
                *node_id,
                *font_id,
                *font_size,
                *line_height,
                *color,
                *decoration,
                *decor,
                *visible,
                *text_wrap,
                *vertical_align,
            ));
            break;
        }
    }
    let Some((
        node_id,
        font_id,
        font_size,
        line_height,
        color,
        decoration,
        decor,
        visible,
        text_wrap,
        vertical_align,
    )) = sample_text
    else {
        return;
    };

    let ell_w = ctx
        .fonts
        .measure_text_ls(font_id, "...", font_size, item_letter_spacing(ctx, node_id));
    let budget = (max_width - ell_w).max(0.0);
    let mut new_line = Vec::with_capacity(line.len());
    let mut used = 0.0f32;
    for item in line.drain(..) {
        match item {
            InlineItem::Text { width, .. } => {
                if used + width <= budget {
                    used += width;
                    new_line.push(item);
                } else {
                    if let Some((head, _)) = split_text_head_tail(
                        ctx,
                        item,
                        font_id,
                        font_size,
                        (budget - used).max(0.0),
                        false,
                    ) {
                        new_line.push(head);
                    }
                    break;
                }
            }
            InlineItem::InlineGap { width, .. } => {
                if used + width <= budget {
                    used += width;
                    new_line.push(item);
                } else {
                    break;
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
            }
            | InlineItem::InlineBlock {
                width,
                margin_left,
                margin_right,
                ..
            }
            | InlineItem::PseudoBox {
                width,
                margin_left,
                margin_right,
                ..
            } => {
                let tw = margin_left + width + margin_right;
                if used + tw <= budget {
                    used += tw;
                    new_line.push(item);
                } else {
                    break;
                }
            }
            _ => new_line.push(item),
        }
    }
    new_line.push(InlineItem::Text {
        node_id,
        text: "...".to_string(),
        is_space: false,
        collapsible: false,
        font_id,
        font_size,
        line_height,
        color,
        decoration,
        decor,
        visible,
        nowrap: true,
        text_wrap,
        vertical_align,
        width: ell_w,
    });
    *line = new_line;
}

fn trim_line_trailing_space(line: &mut Vec<InlineItem>) {
    while matches!(
        line.last(),
        Some(InlineItem::Text {
            is_space: true,
            collapsible: true,
            ..
        })
    ) {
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
    min_needed: f32,
) -> (f32, f32, f32) {
    let min_readable = min_needed.max(0.0).min(base_w);
    let mut y = start_y;
    for _ in 0..=floats.len() {
        let mut left = base_x;
        let mut right = base_x + base_w;
        let mut next_y = f32::INFINITY;
        let mut has_overlap = false;
        let band_bottom = y + est_h;
        for af in floats {
            if af.top < band_bottom - 0.01 && af.bottom > y + 0.01 {
                has_overlap = true;
                if af.bottom > y + 0.01 {
                    next_y = next_y.min(af.bottom);
                }
                match af.side {
                    css::Float::Left => left = left.max(af.right),
                    css::Float::Right => right = right.min(af.left),
                    css::Float::None => {}
                }
            }
        }
        if !has_overlap || right - left >= min_readable - 0.01 {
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
            }
            | InlineItem::PseudoBox {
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
            InlineItem::AbsPosAnchor { .. } | InlineItem::AbsPosPseudo { .. } => {}
        }
    }

    if line_h <= 0.0 && !line.iter().any(|it| matches!(it, InlineItem::Text { .. } | InlineItem::LineBreak { .. })) {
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
    let mut painted_decor_until = 0usize;

    let mut cur_x = x + offset_x;
    let mut i = 0;
    while i < line.len() {
        // Coalesce contiguous inline-box background/border fragments (e.g. `code.inline` pills)
        // on the same line into a single FillRect + BorderRect before painting text on top.
        if i >= painted_decor_until {
            let item_decor = match &line[i] {
                InlineItem::Text {
                    decor, visible: true, ..
                }
                | InlineItem::InlineGap { decor, .. }
                    if decor.is_visible() =>
                {
                    Some(*decor)
                }
                _ => None,
            };
            if let Some(decor) = item_decor {
                let mut end = i;
                let mut span_w = 0.0f32;
                while end < line.len() {
                    match &line[end] {
                        InlineItem::Text {
                            decor: d2, width, ..
                        } if *d2 == decor => {
                            span_w += *width;
                            end += 1;
                        }
                        InlineItem::InlineGap {
                            decor: d2, width, ..
                        } if *d2 == decor => {
                            span_w += *width;
                            end += 1;
                        }
                        _ => break,
                    }
                }
                if span_w > 0.0 {
                    let has_pb = decor.pad_top > 0.0 || decor.pad_bottom > 0.0;
                    let (pill_y, pill_h) = if decor.border_radius.iter().any(|&r| r > 0)
                        || decor.has_visible_border()
                        || has_pb
                    {
                        // Content area centred in the line exactly like `baseline_offset` places
                        // the glyphs; padding/border extend it asymmetrically and may overflow the
                        // line box (painted, not laid out), e.g. tab links with `padding-bottom: 40px`.
                        let content_h = decor.content_h.max(1.0);
                        let content_top = y + (line_h - content_h).max(0.0) * 0.5;
                        (
                            content_top - decor.pad_top,
                            (decor.pad_top + content_h + decor.pad_bottom).max(1.0),
                        )
                    } else {
                        (y, line_h)
                    };
                    // Unsnapped, like block-level box painting; dotted strokes are pixel-aligned by
                    // the rasterizer itself.
                    let pill_rect = [cur_x, pill_y, span_w, pill_h];
                    let d_cmd_start = ctx.arena.display_list.len();
                    if !decor.bg_color.is_transparent() {
                        ctx.arena.display_list.push(DrawCmd::FillRect {
                            rect: pill_rect,
                            color: decor.bg_color,
                            border_radius: decor.border_radius,
                        });
                    }
                    if let Some(bg) = decor
                        .bg_owner
                        .and_then(|n| ctx.styles.background(n))
                        .filter(|bg| !bg.clip_text)
                    {
                        ctx.arena.display_list.push(DrawCmd::BackgroundImage {
                            rect: pill_rect,
                            bg: Box::new(bg.clone()),
                border_radius: [0; 4],
                        });
                    }
                    if decor.has_visible_border() {
                        ctx.arena.display_list.push(DrawCmd::BorderRect {
                            rect: pill_rect,
                            widths: decor.border_widths,
                            styles: decor.border_styles,
                            color: decor.border_color,
                            border_radius: decor.border_radius,
                        });
                    }
                    if decor.has_visible_outline() {
                        ctx.arena.display_list.push(DrawCmd::OutlineRect {
                            rect: pill_rect,
                            width: decor.outline_width,
                            style: decor.outline_style,
                            color: decor.outline_color,
                            offset: decor.outline_offset,
                            border_radius: decor.border_radius,
                        });
                    }
                    let d_cmd_end = ctx.arena.display_list.len();
                    if d_cmd_end > d_cmd_start {
                        placed_texts.push(PlacedTextRun {
                            rect_start: 0,
                            rect_end: 0,
                            cmd_start: d_cmd_start,
                            cmd_end: d_cmd_end,
                            used_line_h: line_h,
                        });
                    }
                }
                painted_decor_until = end;
            }
        }

        match &line[i] {
            InlineItem::Text {
                node_id: text_node,
                text,
                font_id,
                font_size,
                color,
                decoration,
                decor,
                visible,
                vertical_align,
                width,
                ..
            } => {
                let run_ls = item_letter_spacing(ctx, *text_node);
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
                        node_id: n2,
                        text: t2,
                        font_id: f2,
                        font_size: s2,
                        color: c2,
                        decoration: d2,
                        decor: dec2,
                        visible: v2,
                        vertical_align: va2,
                        width: w2,
                        ..
                    } = &line[j]
                        && *f2 == *font_id
                        && (*s2 - *font_size).abs() < 0.01
                        && *c2 == *color
                        && *d2 == *decoration
                        && *dec2 == *decor
                        && *v2 == *visible
                        && *va2 == *vertical_align
                        && (*n2 == *text_node || item_letter_spacing(ctx, *n2) == run_ls)
                    {
                        combined.push_str(t2);
                        total_w += *w2;
                        j += 1;
                    } else {
                        break;
                    }
                }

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
                        width: total_w,
                        letter_spacing: run_ls,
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
                margin_top,
                margin_bottom,
            } => {
                // `dispatch_layout` expects `constraints.x` at the margin-box left edge and
                // adds `edges.margin_left` internally; do not pre-offset `cur_x` by `margin_left`.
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
                        // A negative top margin shrinks the margin box (line-box height) but does
                        // not shift a baseline-aligned border box above the line's baseline.
                        y: y + margin_top.max(0.0),
                        available_width: *width + *margin_left + *margin_right,
                        available_height: None,
                    },
                );
                ctx.arena.rects[box_slot] = out.border_box;
                // CSS 2.1 §10.8: an inline-block contributes its margin box to the line box.
                let ib_h = out.border_box[3] + *margin_top + *margin_bottom;
                line_h = line_h.max(ib_h);
                placed_ibs.push(PlacedInlineBlock {
                    rect_start: ib_rect_start,
                    rect_end: ctx.arena.rects.len(),
                    cmd_start: ib_cmd_start,
                    cmd_end: ctx.arena.display_list.len(),
                    // Extent actually occupied at placement time (negative margins don't shift it).
                    border_h: out.border_box[3] + margin_top.max(0.0) + margin_bottom.max(0.0),
                    vertical_align: v_align,
                });
                cur_x += *margin_left + out.border_box[2].max(*width) + *margin_right;
                i += 1;
            }
            InlineItem::PseudoBox {
                owner,
                is_before,
                width,
                margin_left,
                margin_right,
            } => {
                let ib_cmd_start = ctx.arena.display_list.len();
                let pseudo_opt = if *is_before {
                    ctx.styles.before(*owner).cloned()
                } else {
                    ctx.styles.after(*owner).cloned()
                };
                if let Some(pseudo) = pseudo_opt {
                    let v_align = pseudo.box_style.vertical_align;
                    let out = layout_pseudo_box(
                        ctx,
                        &pseudo,
                        LayoutConstraints {
                            x: cur_x,
                            y,
                            available_width: *width + *margin_left + *margin_right,
                            available_height: None,
                        },
                    );
                    let ib_h = out.border_box[3];
                    line_h = line_h.max(ib_h);
                    placed_ibs.push(PlacedInlineBlock {
                        rect_start: 0,
                        rect_end: 0,
                        cmd_start: ib_cmd_start,
                        cmd_end: ctx.arena.display_list.len(),
                        border_h: ib_h,
                        vertical_align: v_align,
                    });
                    cur_x += *margin_left + out.border_box[2].max(*width) + *margin_right;
                } else {
                    cur_x += *margin_left + *width + *margin_right;
                }
                i += 1;
            }
            InlineItem::InlineGap { width, .. } => {
                cur_x += *width;
                i += 1;
            }
            InlineItem::AbsPosAnchor { node_id } => {
                abs_anchors.push((*node_id, cur_x, y));
                i += 1;
            }
            InlineItem::AbsPosPseudo { owner, is_before } => {
                let pseudo_opt = if *is_before {
                    ctx.styles.before(*owner).cloned()
                } else {
                    ctx.styles.after(*owner).cloned()
                };
                if let Some(pseudo) = pseudo_opt {
                    if pseudo.box_style.position == css::Position::Fixed
                        && ctx.fixed_cb.is_none()
                        && !ctx.stacking_frames.is_empty()
                    {
                        let (layer, z_index) = pseudo_stacking_key(&pseudo, false);
                        let order = ctx.alloc_stack_order();
                        ctx.push_deferred_fixed(DeferredFixedEntry {
                            target: DeferredFixedTarget::Pseudo(Box::new(pseudo)),
                            static_pos: (cur_x, y),
                            layer,
                            z_index,
                            order,
                        });
                    } else {
                        let cb = if pseudo.box_style.position == css::Position::Fixed {
                            ctx.fixed_cb.unwrap_or([
                                0.0,
                                0.0,
                                ctx.arena.viewport_width,
                                ctx.arena.viewport_height,
                            ])
                        } else {
                            ctx.containing_block
                        };
                        layout_pseudo_abspos(ctx, &pseudo, cb, (cur_x, y));
                    }
                }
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
        let disp = ctx.styles.box_style(p).display;
        if disp == Display::Contents {
            cur = ctx.dom.parent(p);
            continue;
        }
        if disp != Display::Inline {
            break;
        }
        ctx.arena.record_node_rect(p, rect);
        cur = ctx.dom.parent(p);
    }
}

fn resolve_enclosing_inline_owner(
    ctx: &LayoutContext<'_>,
    before_owner: Option<NodeId>,
    after_owner: Option<NodeId>,
    entries: &[FlattenedItem],
) -> Option<NodeId> {
    before_owner.or(after_owner).or_else(|| {
        let mut cur = entries.first().and_then(|e| match *e {
            FlattenedItem::Node(n) => ctx.dom.parent(n),
            FlattenedItem::PseudoBefore(o) | FlattenedItem::PseudoAfter(o) => ctx.dom.parent(o),
        });
        while let Some(p) = cur {
            if ctx.dom.kind(p) == NodeKind::Element && ctx.styles.box_style(p).is_contents() {
                cur = ctx.dom.parent(p);
            } else {
                break;
            }
        }
        cur
    })
}
