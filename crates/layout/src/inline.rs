//! Inline Formatting Context (`InlineFC`): word wrapping with real `FontSet` glyph
//! advance widths, `inline-block`, `<img>`, form controls, `<br>`, text alignment,
//! text decorations, and inline box backgrounds/hit-testing.

use std::borrow::Cow;

use core_arena::{NodeId, NodeKind, TagId};
use css::{
    Color, Display, Float, OverflowWrap, TextAlign, TextDecoration, TextOverflow, TextTransform,
    TextWrapStyle, VerticalAlign, Visibility, WhiteSpace, WordBreak,
};

use crate::controls::{
    is_atomic_inline_element, measure_form_control, measure_image, measure_svg, paint_form_control,
    paint_image, paint_svg,
};
use crate::display_list::DrawCmd;
use crate::fc::{
    ActiveFloat, BoxEdges, DeferredFixedEntry, DeferredFixedTarget, FlattenedItem, FormattingContext,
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
    /// Floated `::first-letter` text. It is removed from the line flow and placed beside the run's
    /// lines by `place_first_letter_float`.
    FloatLetter {
        owner: NodeId,
        inherited: css::InheritedStyle,
        text: String,
    },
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
        let mut fl = FirstLetterState::for_run(ctx, before_owner, entries);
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
                &mut fl,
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
                        &mut fl,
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
                            &mut fl,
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
                            &mut fl,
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
                &mut fl,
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

        // Floated `::first-letter` boxes leave the inline flow and sit beside the lines below.
        items.retain(|item| match item {
            InlineItem::FloatLetter {
                owner,
                inherited,
                text,
                ..
            } => {
                place_first_letter_float(ctx, *owner, *inherited, text.clone(), x, y, max_width);
                false
            }
            _ => true,
        });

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
                    InlineItem::AbsPosAnchor { .. } | InlineItem::AbsPosPseudo { .. } | InlineItem::FloatLetter { .. } => (16.0, 0.0),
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
                        InlineItem::AbsPosAnchor { .. } | InlineItem::AbsPosPseudo { .. } | InlineItem::FloatLetter { .. } => {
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
                InlineItem::AbsPosAnchor { .. } | InlineItem::AbsPosPseudo { .. } | InlineItem::FloatLetter { .. } => {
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
        let mut fl = FirstLetterState::for_run(ctx, before_owner, entries);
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
                &mut fl,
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
                        &mut fl,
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
                            &mut fl,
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
                            &mut fl,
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
                &mut fl,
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
                InlineItem::AbsPosAnchor { .. }
                | InlineItem::AbsPosPseudo { .. }
                | InlineItem::FloatLetter { .. } => {}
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
/// Tracks the `::first-letter` split for one inline run (CSS 2.1 §5.12.2, css-pseudo-4).
///
/// `owner` is the block container whose `::first-letter` style applies. `pending` stays true
/// until that first letter has been styled, or until content that ends the first line's text
/// (an image, control, inline-block, `<br>`, ...) comes first, which disables first-letter.
#[derive(Copy, Clone, Debug, Default)]
struct FirstLetterState {
    owner: Option<NodeId>,
    pending: bool,
}

impl FirstLetterState {
    /// Builds the state for a run of `entries`, optionally preceded by `before_owner`'s inline
    /// `::before`. The run must start the first formatted line of a block container, either
    /// directly or through a chain of first in-flow children up to an ancestor that has a
    /// `::first-letter` rule.
    fn for_run(
        ctx: &LayoutContext<'_>,
        before_owner: Option<NodeId>,
        entries: &[FlattenedItem],
    ) -> Self {
        if !ctx.styles.has_first_letters() {
            return Self::default();
        }
        let block = match before_owner {
            Some(owner) => Some(owner),
            None => match entries.first() {
                Some(&FlattenedItem::Node(n)) => ctx
                    .dom
                    .parent(n)
                    .filter(|&p| is_first_significant_child(ctx, p, n)),
                Some(&FlattenedItem::PseudoBefore(owner)) => Some(owner),
                _ => None,
            },
        };
        let owner = block.and_then(|b| first_letter_owner(ctx, b));
        Self {
            owner,
            pending: owner.is_some(),
        }
    }

    /// Ends first-letter eligibility: later text on this line is not styled.
    #[inline]
    fn block(&mut self) {
        self.pending = false;
    }

    /// Finds the first letter in `raw`. Returns `(owner, start, end)` where `raw[start..end]` is
    /// the first letter with its surrounding punctuation, and `raw[..start]` is the skipped leading
    /// collapsible white space. Punctuation-only text keeps the state pending so the letter may come
    /// from a following text node.
    fn take_split(&mut self, raw: &str) -> Option<(NodeId, usize, usize)> {
        let owner = self.owner?;
        if !self.pending {
            return None;
        }
        let mut start = None;
        let mut end = raw.len();
        let mut letter_seen = false;
        for (idx, ch) in raw.char_indices() {
            if start.is_none() {
                if is_css_collapsible_space(ch) {
                    continue;
                }
                if !(is_letter_unit(ch) || is_leading_punctuation(ch)) {
                    self.pending = false;
                    return None;
                }
                start = Some(idx);
            }
            if letter_seen {
                if is_trailing_punctuation(ch) || is_combining_mark(ch) {
                    continue;
                }
                end = idx;
                break;
            }
            if is_letter_unit(ch) {
                letter_seen = true;
            } else if !(is_leading_punctuation(ch) || is_combining_mark(ch)) {
                // Leading punctuation followed by a space, symbol or other non-letter: no letter.
                self.pending = false;
                return None;
            }
        }
        let start = start?;
        if letter_seen {
            self.pending = false;
        }
        Some((owner, start, end))
    }
}

/// Block containers that `::first-letter` can style (CSS 2.1 §5.12.2).
#[inline]
fn is_first_letter_container(display: Display) -> bool {
    matches!(
        display,
        Display::Block | Display::ListItem | Display::InlineBlock | Display::TableCell
    )
}

/// Returns the innermost block container at or above `start` whose `::first-letter` style applies
/// to the first line of `start`. Only in-flow block boxes pass their first line to their parent,
/// so atomic inlines (inline-block, table cells) stop the search.
fn first_letter_owner(ctx: &LayoutContext<'_>, start: NodeId) -> Option<NodeId> {
    let mut cur = start;
    loop {
        if ctx.dom.kind(cur) != NodeKind::Element {
            return None;
        }
        let display = ctx.styles.box_style(cur).display;
        if !is_first_letter_container(display) {
            return None;
        }
        if ctx.styles.first_letter(cur).is_some() {
            return Some(cur);
        }
        if !matches!(display, Display::Block | Display::ListItem) {
            return None;
        }
        let parent = ctx.dom.parent(cur)?;
        if ctx.dom.kind(parent) != NodeKind::Element
            || !is_first_significant_child(ctx, parent, cur)
        {
            return None;
        }
        cur = parent;
    }
}

/// `true` when `child` is the first child of `parent` that contributes to the first formatted
/// line: every earlier sibling is whitespace, hidden, floated, out-of-flow or otherwise empty.
fn is_first_significant_child(ctx: &LayoutContext<'_>, parent: NodeId, child: NodeId) -> bool {
    for c in ctx.dom.children(parent) {
        if c == child {
            return true;
        }
        if contributes_to_first_line(ctx, c) {
            return false;
        }
    }
    false
}

fn contributes_to_first_line(ctx: &LayoutContext<'_>, node: NodeId) -> bool {
    match ctx.dom.kind(node) {
        NodeKind::Text => ctx.dom.text(node).chars().any(|c| !is_css_collapsible_space(c)),
        NodeKind::Element => {
            if ctx.is_not_rendered(node) {
                return false;
            }
            let style = ctx.styles.box_style(node);
            if style.is_out_of_flow_positioned() || style.float != Float::None {
                return false;
            }
            let empty = ctx.dom.children(node).next().is_none();
            let empty_inline = empty
                && style.display == Display::Inline
                && ctx.dom.tag(node) != TagId::Br
                && !is_atomic_inline_element(ctx.dom, node);
            !empty_inline
        }
        _ => false,
    }
}

/// CSS collapsible white space (CSS Text 3 §4.1.1): the only characters `::first-letter` skips.
/// `char::is_whitespace` is deliberately not used: `&nbsp;`, `&ensp;`, `&emsp;` and `&thinsp;`
/// are content and end the first letter search.
#[inline]
fn is_css_collapsible_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{0C}')
}

/// Combining marks (general category M, approximated by the main combining blocks). They attach to
/// the preceding character, so they never end a first letter.
#[inline]
fn is_combining_mark(c: char) -> bool {
    matches!(
        c,
        '\u{0300}'..='\u{036F}'
            | '\u{1AB0}'..='\u{1AFF}'
            | '\u{1DC0}'..='\u{1DFF}'
            | '\u{20D0}'..='\u{20FF}'
            | '\u{FE20}'..='\u{FE2F}'
    )
}

/// Typographic letter units start a first letter: letters and numbers.
#[inline]
fn is_letter_unit(c: char) -> bool {
    c.is_alphabetic() || c.is_numeric()
}

/// `true` when `c` lies in one of the sorted, non-overlapping inclusive `ranges`.
#[inline]
fn in_ranges(ranges: &[(char, char)], c: char) -> bool {
    ranges
        .binary_search_by(|&(lo, hi)| {
            if hi < c {
                std::cmp::Ordering::Less
            } else if lo > c {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

/// Punctuation that `::first-letter` absorbs before the letter: Ps, Pe, Pi, Pf, Po and Pd.
#[inline]
fn is_leading_punctuation(c: char) -> bool {
    in_ranges(PUNCT_RANGES, c) || in_ranges(PD_RANGES, c)
}

/// Punctuation that `::first-letter` absorbs after the letter: Pe, Pi, Pf and Po. Opening (Ps) and
/// dash (Pd) punctuation ends the trailing run.
#[inline]
fn is_trailing_punctuation(c: char) -> bool {
    in_ranges(PUNCT_RANGES, c) && !in_ranges(PS_RANGES, c)
}

/// Places a floated `::first-letter` box (`text` in the letter's style, inheriting from
/// `inherited`) at the start of a run. Its margin box sits at `(x, y)` on its float side of
/// `max_width`, and the run's lines flow beside it through `ctx.active_floats`.
#[allow(clippy::too_many_arguments)]
fn place_first_letter_float(
    ctx: &mut LayoutContext<'_>,
    owner: NodeId,
    inherited: css::InheritedStyle,
    text: String,
    x: f32,
    y: f32,
    max_width: f32,
) {
    let Some(mut pseudo) = ctx.styles.first_letter(owner).cloned() else {
        return;
    };
    pseudo.inherited = inherited;
    pseudo.content = text;
    let side = pseudo.box_style.float;
    let edges = BoxEdges::resolve(&pseudo.box_style, max_width);
    let intr = measure_pseudo_intrinsic(ctx, &pseudo);
    let outer_w = intr.max_content.min(max_width).max(intr.min_content);
    let border_w = (outer_w - edges.margin_left - edges.margin_right).max(0.0);
    let fx = if matches!(side, css::Float::Right) {
        (x + max_width - outer_w).max(x)
    } else {
        x
    };
    ctx.forced_border_width = Some(border_w);
    let saved = std::mem::take(&mut ctx.active_floats);
    let out = layout_pseudo_box(
        ctx,
        &pseudo,
        LayoutConstraints {
            x: fx,
            y,
            available_width: outer_w,
            available_height: None,
        },
    );
    ctx.active_floats = saved;
    ctx.active_floats.push(ActiveFloat {
        side,
        left: out.border_box[0] - edges.margin_left,
        right: out.border_box[0] + out.border_box[2] + edges.margin_right,
        top: out.border_box[1] - edges.margin_top,
        bottom: out.border_box[1] + out.border_box[3] + out.margin_bottom,
    });
}

/// Emits `raw` as ordinary text styled by `inh`, with the given decoration and wrapping.
#[allow(clippy::too_many_arguments)]
fn tokenize_styled_text(
    ctx: &LayoutContext<'_>,
    node: NodeId,
    raw: &str,
    inh: &css::InheritedStyle,
    decor: InlineBoxDecor,
    dec: TextDecoration,
    tw: TextWrapStyle,
    v_align: VerticalAlign,
    prev_was_space: &mut bool,
    out: &mut Vec<InlineItem>,
) {
    let transformed = apply_text_transform(raw, inh.text_transform, *prev_was_space);
    tokenize_text_into_items(
        ctx,
        node,
        &transformed,
        FontId::from_inherited(inh),
        inh.font_size.max(1.0),
        inh.line_height,
        inh.color,
        dec,
        decor,
        inh.visibility == Visibility::Visible,
        matches!(inh.white_space, WhiteSpace::NoWrap | WhiteSpace::Pre),
        matches!(inh.white_space, WhiteSpace::Pre | WhiteSpace::PreWrap),
        tw,
        v_align,
        prev_was_space,
        out,
    );
}

/// Emits text whose style is `inh`, splitting off the first letter as a `::first-letter` box
/// when `fl` still has one pending.
#[allow(clippy::too_many_arguments)]
fn tokenize_with_first_letter(
    ctx: &LayoutContext<'_>,
    node: NodeId,
    raw: &str,
    inh: &css::InheritedStyle,
    decor: InlineBoxDecor,
    dec: TextDecoration,
    tw: TextWrapStyle,
    v_align: VerticalAlign,
    max_width: f32,
    prev_was_space: &mut bool,
    out: &mut Vec<InlineItem>,
    fl: Option<&mut FirstLetterState>,
) {
    let Some((owner, start, end)) = fl.and_then(|state| state.take_split(raw)) else {
        tokenize_styled_text(ctx, node, raw, inh, decor, dec, tw, v_align, prev_was_space, out);
        return;
    };
    if start > 0 {
        tokenize_styled_text(
            ctx,
            node,
            &raw[..start],
            inh,
            decor,
            dec,
            tw,
            v_align,
            prev_was_space,
            out,
        );
    }
    match ctx.styles.first_letter(owner) {
        Some(style) if style.box_style.float != css::Float::None => {
            out.push(InlineItem::FloatLetter {
                owner,
                inherited: ctx.styles.first_letter_inherited(owner, inh).unwrap_or(*inh),
                text: raw[start..end].to_string(),
            });
        }
        Some(style) => {
            // The letter inherits from the element that contains it (`inh`), not the block.
            let mut letter = style.clone();
            if let Some(inherited) = ctx.styles.first_letter_inherited(owner, inh) {
                letter.inherited = inherited;
            }
            emit_inline_box(
                ctx,
                node,
                &letter,
                &raw[start..end],
                max_width,
                decor,
                dec,
                tw,
                prev_was_space,
                out,
                None,
            );
        }
        None => tokenize_styled_text(
            ctx,
            node,
            &raw[start..end],
            inh,
            decor,
            dec,
            tw,
            v_align,
            prev_was_space,
            out,
        ),
    }
    if end < raw.len() {
        tokenize_styled_text(
            ctx,
            node,
            &raw[end..],
            inh,
            decor,
            dec,
            tw,
            v_align,
            prev_was_space,
            out,
        );
    }
}

fn collect_inline_items(
    ctx: &LayoutContext<'_>,
    node: NodeId,
    max_width: f32,
    inherited_decor: InlineBoxDecor,
    inherited_dec: TextDecoration,
    inherited_tw: TextWrapStyle,
    prev_was_space: &mut bool,
    out: &mut Vec<InlineItem>,
    fl: &mut FirstLetterState,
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
            tokenize_with_first_letter(
                ctx,
                node,
                raw,
                inh,
                inherited_decor,
                dec,
                inherited_tw,
                v_align,
                max_width,
                prev_was_space,
                out,
                Some(&mut *fl),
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
                fl.block();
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
                        fl,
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
                        fl,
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
                        fl,
                    );
                }
                return;
            }

            if crate::controls::is_renderable_image_object(ctx, node) {
                fl.block();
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
                fl.block();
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
                fl.block();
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
                    fl,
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
                    fl,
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
                    fl,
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
    fl: &mut FirstLetterState,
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
        fl.block();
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
    emit_inline_box(
        ctx,
        node,
        pseudo,
        &pseudo.content,
        max_width,
        inherited_decor,
        inherited_dec,
        inherited_tw,
        prev_was_space,
        out,
        Some(fl),
    );
}

/// Emits an inline-level box for `pseudo` (margin/padding/border gaps around its text `content`).
/// `fl` is `Some` when the content may contain the first letter of the line.
#[allow(clippy::too_many_arguments)]
fn emit_inline_box(
    ctx: &LayoutContext<'_>,
    node: NodeId,
    pseudo: &css::PseudoElementStyle,
    content: &str,
    max_width: f32,
    inherited_decor: InlineBoxDecor,
    inherited_dec: TextDecoration,
    inherited_tw: TextWrapStyle,
    prev_was_space: &mut bool,
    out: &mut Vec<InlineItem>,
    fl: Option<&mut FirstLetterState>,
) {
    let style = &pseudo.box_style;
    let inh = &pseudo.inherited;
    let font_size = inh.font_size.max(1.0);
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
    if !content.is_empty() {
        tokenize_with_first_letter(
            ctx,
            node,
            content,
            inh,
            decor,
            dec,
            inherited_tw,
            style.vertical_align,
            max_width,
            prev_was_space,
            out,
            fl,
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
            InlineItem::AbsPosAnchor { .. } | InlineItem::AbsPosPseudo { .. } | InlineItem::FloatLetter { .. } => {}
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
            InlineItem::FloatLetter { .. } => {
                // Floated letters are placed before line breaking and never reach a line.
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

/// Unicode 15.0.0 general categories Ps, Pe, Pi, Pf, Po (sorted, inclusive ranges).
const PUNCT_RANGES: &[(char, char)] = &[
    ('\u{0021}', '\u{0023}'),
    ('\u{0025}', '\u{002A}'),
    ('\u{002C}', '\u{002C}'),
    ('\u{002E}', '\u{002F}'),
    ('\u{003A}', '\u{003B}'),
    ('\u{003F}', '\u{0040}'),
    ('\u{005B}', '\u{005D}'),
    ('\u{007B}', '\u{007B}'),
    ('\u{007D}', '\u{007D}'),
    ('\u{00A1}', '\u{00A1}'),
    ('\u{00A7}', '\u{00A7}'),
    ('\u{00AB}', '\u{00AB}'),
    ('\u{00B6}', '\u{00B7}'),
    ('\u{00BB}', '\u{00BB}'),
    ('\u{00BF}', '\u{00BF}'),
    ('\u{037E}', '\u{037E}'),
    ('\u{0387}', '\u{0387}'),
    ('\u{055A}', '\u{055F}'),
    ('\u{0589}', '\u{0589}'),
    ('\u{05C0}', '\u{05C0}'),
    ('\u{05C3}', '\u{05C3}'),
    ('\u{05C6}', '\u{05C6}'),
    ('\u{05F3}', '\u{05F4}'),
    ('\u{0609}', '\u{060A}'),
    ('\u{060C}', '\u{060D}'),
    ('\u{061B}', '\u{061B}'),
    ('\u{061D}', '\u{061F}'),
    ('\u{066A}', '\u{066D}'),
    ('\u{06D4}', '\u{06D4}'),
    ('\u{0700}', '\u{070D}'),
    ('\u{07F7}', '\u{07F9}'),
    ('\u{0830}', '\u{083E}'),
    ('\u{085E}', '\u{085E}'),
    ('\u{0964}', '\u{0965}'),
    ('\u{0970}', '\u{0970}'),
    ('\u{09FD}', '\u{09FD}'),
    ('\u{0A76}', '\u{0A76}'),
    ('\u{0AF0}', '\u{0AF0}'),
    ('\u{0C77}', '\u{0C77}'),
    ('\u{0C84}', '\u{0C84}'),
    ('\u{0DF4}', '\u{0DF4}'),
    ('\u{0E4F}', '\u{0E4F}'),
    ('\u{0E5A}', '\u{0E5B}'),
    ('\u{0F04}', '\u{0F12}'),
    ('\u{0F14}', '\u{0F14}'),
    ('\u{0F3A}', '\u{0F3D}'),
    ('\u{0F85}', '\u{0F85}'),
    ('\u{0FD0}', '\u{0FD4}'),
    ('\u{0FD9}', '\u{0FDA}'),
    ('\u{104A}', '\u{104F}'),
    ('\u{10FB}', '\u{10FB}'),
    ('\u{1360}', '\u{1368}'),
    ('\u{166E}', '\u{166E}'),
    ('\u{169B}', '\u{169C}'),
    ('\u{16EB}', '\u{16ED}'),
    ('\u{1735}', '\u{1736}'),
    ('\u{17D4}', '\u{17D6}'),
    ('\u{17D8}', '\u{17DA}'),
    ('\u{1800}', '\u{1805}'),
    ('\u{1807}', '\u{180A}'),
    ('\u{1944}', '\u{1945}'),
    ('\u{1A1E}', '\u{1A1F}'),
    ('\u{1AA0}', '\u{1AA6}'),
    ('\u{1AA8}', '\u{1AAD}'),
    ('\u{1B5A}', '\u{1B60}'),
    ('\u{1B7D}', '\u{1B7E}'),
    ('\u{1BFC}', '\u{1BFF}'),
    ('\u{1C3B}', '\u{1C3F}'),
    ('\u{1C7E}', '\u{1C7F}'),
    ('\u{1CC0}', '\u{1CC7}'),
    ('\u{1CD3}', '\u{1CD3}'),
    ('\u{2016}', '\u{2027}'),
    ('\u{2030}', '\u{203E}'),
    ('\u{2041}', '\u{2043}'),
    ('\u{2045}', '\u{2051}'),
    ('\u{2053}', '\u{2053}'),
    ('\u{2055}', '\u{205E}'),
    ('\u{207D}', '\u{207E}'),
    ('\u{208D}', '\u{208E}'),
    ('\u{2308}', '\u{230B}'),
    ('\u{2329}', '\u{232A}'),
    ('\u{2768}', '\u{2775}'),
    ('\u{27C5}', '\u{27C6}'),
    ('\u{27E6}', '\u{27EF}'),
    ('\u{2983}', '\u{2998}'),
    ('\u{29D8}', '\u{29DB}'),
    ('\u{29FC}', '\u{29FD}'),
    ('\u{2CF9}', '\u{2CFC}'),
    ('\u{2CFE}', '\u{2CFF}'),
    ('\u{2D70}', '\u{2D70}'),
    ('\u{2E00}', '\u{2E16}'),
    ('\u{2E18}', '\u{2E19}'),
    ('\u{2E1B}', '\u{2E2E}'),
    ('\u{2E30}', '\u{2E39}'),
    ('\u{2E3C}', '\u{2E3F}'),
    ('\u{2E41}', '\u{2E4F}'),
    ('\u{2E52}', '\u{2E5C}'),
    ('\u{3001}', '\u{3003}'),
    ('\u{3008}', '\u{3011}'),
    ('\u{3014}', '\u{301B}'),
    ('\u{301D}', '\u{301F}'),
    ('\u{303D}', '\u{303D}'),
    ('\u{30FB}', '\u{30FB}'),
    ('\u{A4FE}', '\u{A4FF}'),
    ('\u{A60D}', '\u{A60F}'),
    ('\u{A673}', '\u{A673}'),
    ('\u{A67E}', '\u{A67E}'),
    ('\u{A6F2}', '\u{A6F7}'),
    ('\u{A874}', '\u{A877}'),
    ('\u{A8CE}', '\u{A8CF}'),
    ('\u{A8F8}', '\u{A8FA}'),
    ('\u{A8FC}', '\u{A8FC}'),
    ('\u{A92E}', '\u{A92F}'),
    ('\u{A95F}', '\u{A95F}'),
    ('\u{A9C1}', '\u{A9CD}'),
    ('\u{A9DE}', '\u{A9DF}'),
    ('\u{AA5C}', '\u{AA5F}'),
    ('\u{AADE}', '\u{AADF}'),
    ('\u{AAF0}', '\u{AAF1}'),
    ('\u{ABEB}', '\u{ABEB}'),
    ('\u{FD3E}', '\u{FD3F}'),
    ('\u{FE10}', '\u{FE19}'),
    ('\u{FE30}', '\u{FE30}'),
    ('\u{FE35}', '\u{FE4C}'),
    ('\u{FE50}', '\u{FE52}'),
    ('\u{FE54}', '\u{FE57}'),
    ('\u{FE59}', '\u{FE61}'),
    ('\u{FE68}', '\u{FE68}'),
    ('\u{FE6A}', '\u{FE6B}'),
    ('\u{FF01}', '\u{FF03}'),
    ('\u{FF05}', '\u{FF0A}'),
    ('\u{FF0C}', '\u{FF0C}'),
    ('\u{FF0E}', '\u{FF0F}'),
    ('\u{FF1A}', '\u{FF1B}'),
    ('\u{FF1F}', '\u{FF20}'),
    ('\u{FF3B}', '\u{FF3D}'),
    ('\u{FF5B}', '\u{FF5B}'),
    ('\u{FF5D}', '\u{FF5D}'),
    ('\u{FF5F}', '\u{FF65}'),
    ('\u{10100}', '\u{10102}'),
    ('\u{1039F}', '\u{1039F}'),
    ('\u{103D0}', '\u{103D0}'),
    ('\u{1056F}', '\u{1056F}'),
    ('\u{10857}', '\u{10857}'),
    ('\u{1091F}', '\u{1091F}'),
    ('\u{1093F}', '\u{1093F}'),
    ('\u{10A50}', '\u{10A58}'),
    ('\u{10A7F}', '\u{10A7F}'),
    ('\u{10AF0}', '\u{10AF6}'),
    ('\u{10B39}', '\u{10B3F}'),
    ('\u{10B99}', '\u{10B9C}'),
    ('\u{10F55}', '\u{10F59}'),
    ('\u{10F86}', '\u{10F89}'),
    ('\u{11047}', '\u{1104D}'),
    ('\u{110BB}', '\u{110BC}'),
    ('\u{110BE}', '\u{110C1}'),
    ('\u{11140}', '\u{11143}'),
    ('\u{11174}', '\u{11175}'),
    ('\u{111C5}', '\u{111C8}'),
    ('\u{111CD}', '\u{111CD}'),
    ('\u{111DB}', '\u{111DB}'),
    ('\u{111DD}', '\u{111DF}'),
    ('\u{11238}', '\u{1123D}'),
    ('\u{112A9}', '\u{112A9}'),
    ('\u{1144B}', '\u{1144F}'),
    ('\u{1145A}', '\u{1145B}'),
    ('\u{1145D}', '\u{1145D}'),
    ('\u{114C6}', '\u{114C6}'),
    ('\u{115C1}', '\u{115D7}'),
    ('\u{11641}', '\u{11643}'),
    ('\u{11660}', '\u{1166C}'),
    ('\u{116B9}', '\u{116B9}'),
    ('\u{1173C}', '\u{1173E}'),
    ('\u{1183B}', '\u{1183B}'),
    ('\u{11944}', '\u{11946}'),
    ('\u{119E2}', '\u{119E2}'),
    ('\u{11A3F}', '\u{11A46}'),
    ('\u{11A9A}', '\u{11A9C}'),
    ('\u{11A9E}', '\u{11AA2}'),
    ('\u{11B00}', '\u{11B09}'),
    ('\u{11C41}', '\u{11C45}'),
    ('\u{11C70}', '\u{11C71}'),
    ('\u{11EF7}', '\u{11EF8}'),
    ('\u{11F43}', '\u{11F4F}'),
    ('\u{11FFF}', '\u{11FFF}'),
    ('\u{12470}', '\u{12474}'),
    ('\u{12FF1}', '\u{12FF2}'),
    ('\u{16A6E}', '\u{16A6F}'),
    ('\u{16AF5}', '\u{16AF5}'),
    ('\u{16B37}', '\u{16B3B}'),
    ('\u{16B44}', '\u{16B44}'),
    ('\u{16E97}', '\u{16E9A}'),
    ('\u{16FE2}', '\u{16FE2}'),
    ('\u{1BC9F}', '\u{1BC9F}'),
    ('\u{1DA87}', '\u{1DA8B}'),
    ('\u{1E95E}', '\u{1E95F}'),
];

/// Unicode 15.0.0 general category Ps (sorted, inclusive ranges).
const PS_RANGES: &[(char, char)] = &[
    ('\u{0028}', '\u{0028}'),
    ('\u{005B}', '\u{005B}'),
    ('\u{007B}', '\u{007B}'),
    ('\u{0F3A}', '\u{0F3A}'),
    ('\u{0F3C}', '\u{0F3C}'),
    ('\u{169B}', '\u{169B}'),
    ('\u{201A}', '\u{201A}'),
    ('\u{201E}', '\u{201E}'),
    ('\u{2045}', '\u{2045}'),
    ('\u{207D}', '\u{207D}'),
    ('\u{208D}', '\u{208D}'),
    ('\u{2308}', '\u{2308}'),
    ('\u{230A}', '\u{230A}'),
    ('\u{2329}', '\u{2329}'),
    ('\u{2768}', '\u{2768}'),
    ('\u{276A}', '\u{276A}'),
    ('\u{276C}', '\u{276C}'),
    ('\u{276E}', '\u{276E}'),
    ('\u{2770}', '\u{2770}'),
    ('\u{2772}', '\u{2772}'),
    ('\u{2774}', '\u{2774}'),
    ('\u{27C5}', '\u{27C5}'),
    ('\u{27E6}', '\u{27E6}'),
    ('\u{27E8}', '\u{27E8}'),
    ('\u{27EA}', '\u{27EA}'),
    ('\u{27EC}', '\u{27EC}'),
    ('\u{27EE}', '\u{27EE}'),
    ('\u{2983}', '\u{2983}'),
    ('\u{2985}', '\u{2985}'),
    ('\u{2987}', '\u{2987}'),
    ('\u{2989}', '\u{2989}'),
    ('\u{298B}', '\u{298B}'),
    ('\u{298D}', '\u{298D}'),
    ('\u{298F}', '\u{298F}'),
    ('\u{2991}', '\u{2991}'),
    ('\u{2993}', '\u{2993}'),
    ('\u{2995}', '\u{2995}'),
    ('\u{2997}', '\u{2997}'),
    ('\u{29D8}', '\u{29D8}'),
    ('\u{29DA}', '\u{29DA}'),
    ('\u{29FC}', '\u{29FC}'),
    ('\u{2E22}', '\u{2E22}'),
    ('\u{2E24}', '\u{2E24}'),
    ('\u{2E26}', '\u{2E26}'),
    ('\u{2E28}', '\u{2E28}'),
    ('\u{2E42}', '\u{2E42}'),
    ('\u{2E55}', '\u{2E55}'),
    ('\u{2E57}', '\u{2E57}'),
    ('\u{2E59}', '\u{2E59}'),
    ('\u{2E5B}', '\u{2E5B}'),
    ('\u{3008}', '\u{3008}'),
    ('\u{300A}', '\u{300A}'),
    ('\u{300C}', '\u{300C}'),
    ('\u{300E}', '\u{300E}'),
    ('\u{3010}', '\u{3010}'),
    ('\u{3014}', '\u{3014}'),
    ('\u{3016}', '\u{3016}'),
    ('\u{3018}', '\u{3018}'),
    ('\u{301A}', '\u{301A}'),
    ('\u{301D}', '\u{301D}'),
    ('\u{FD3F}', '\u{FD3F}'),
    ('\u{FE17}', '\u{FE17}'),
    ('\u{FE35}', '\u{FE35}'),
    ('\u{FE37}', '\u{FE37}'),
    ('\u{FE39}', '\u{FE39}'),
    ('\u{FE3B}', '\u{FE3B}'),
    ('\u{FE3D}', '\u{FE3D}'),
    ('\u{FE3F}', '\u{FE3F}'),
    ('\u{FE41}', '\u{FE41}'),
    ('\u{FE43}', '\u{FE43}'),
    ('\u{FE47}', '\u{FE47}'),
    ('\u{FE59}', '\u{FE59}'),
    ('\u{FE5B}', '\u{FE5B}'),
    ('\u{FE5D}', '\u{FE5D}'),
    ('\u{FF08}', '\u{FF08}'),
    ('\u{FF3B}', '\u{FF3B}'),
    ('\u{FF5B}', '\u{FF5B}'),
    ('\u{FF5F}', '\u{FF5F}'),
    ('\u{FF62}', '\u{FF62}'),
];
/// Unicode 15.0.0 general category Pd (sorted, inclusive ranges).
const PD_RANGES: &[(char, char)] = &[
    ('\u{002D}', '\u{002D}'),
    ('\u{058A}', '\u{058A}'),
    ('\u{05BE}', '\u{05BE}'),
    ('\u{1400}', '\u{1400}'),
    ('\u{1806}', '\u{1806}'),
    ('\u{2010}', '\u{2015}'),
    ('\u{2E17}', '\u{2E17}'),
    ('\u{2E1A}', '\u{2E1A}'),
    ('\u{2E3A}', '\u{2E3B}'),
    ('\u{2E40}', '\u{2E40}'),
    ('\u{2E5D}', '\u{2E5D}'),
    ('\u{301C}', '\u{301C}'),
    ('\u{3030}', '\u{3030}'),
    ('\u{30A0}', '\u{30A0}'),
    ('\u{FE31}', '\u{FE32}'),
    ('\u{FE58}', '\u{FE58}'),
    ('\u{FE63}', '\u{FE63}'),
    ('\u{FF0D}', '\u{FF0D}'),
    ('\u{10EAD}', '\u{10EAD}'),
];
