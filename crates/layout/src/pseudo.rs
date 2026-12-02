//! Layout and paint helpers for `::before` and `::after` `PseudoElementStyle` boxes
//! (block, inline-block, flex, grid, float, and out-of-flow positioned pseudo-elements).

use css::{
    BoxSizing, BoxStyle, Display, Overflow, Position, PseudoElementStyle, TextAlign,
    TextDecoration, Visibility, WhiteSpace,
};

use crate::display_list::DrawCmd;
use crate::fc::{
    BoxEdges, IntrinsicSizes, LayoutConstraints, LayoutContext, LayoutOutput, apply_opacity,
    apply_subtree_opacity, clamp_intrinsic_sizes, clamp_width, resolve_block_horizontal,
    resolve_content_width, resolve_definite_content_height, resolve_final_content_height,
    translate_draw_cmd,
};
use crate::fonts::FontId;

/// Returns `true` if `pseudo` produces a layout box or inline content.
#[inline]
pub(crate) fn is_pseudo_rendered(pseudo: &PseudoElementStyle) -> bool {
    let style = &pseudo.box_style;
    if style.display == Display::None {
        return false;
    }
    if !pseudo.content.is_empty() {
        return true;
    }
    if style.clear() != css::Clear::None
        || style.is_out_of_flow_positioned()
        || style.float != css::Float::None
    {
        return true;
    }
    if !matches!(style.display, Display::Inline | Display::Contents) {
        return true;
    }
    !style.width.is_auto()
        || !style.height.is_auto()
        || (!style.min_width.is_auto() && !style.min_width.is_zero())
        || (!style.min_height.is_auto() && !style.min_height.is_zero())
        || style.has_visible_border()
        || !style.background_color.is_transparent()
        || pseudo.background.is_some()
        || !style.padding_top().is_zero()
        || !style.padding_right().is_zero()
        || !style.padding_bottom().is_zero()
        || !style.padding_left().is_zero()
}

/// Returns `true` if `pseudo` establishes a block-level box in normal flow.
#[inline]
pub(crate) fn is_pseudo_block_level(pseudo: &PseudoElementStyle) -> bool {
    matches!(
        pseudo.box_style.display,
        Display::Block
            | Display::Flex
            | Display::Grid
            | Display::ListItem
            | Display::Table
            | Display::TableRow
            | Display::TableRowGroup
            | Display::TableHeaderGroup
            | Display::TableFooterGroup
    )
}

#[inline]
pub(crate) fn pseudo_stacking_key(
    pseudo: &PseudoElementStyle,
    is_flex_or_grid_item: bool,
) -> (i8, i32) {
    let style = &pseudo.box_style;
    let z_opt = pseudo.z_index;
    let has_t = pseudo.transform.is_some() || style.has_transform();
    let creates_ctx = has_t
        || style.opacity < 255
        || (style.position != Position::Static && z_opt.is_some())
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
    if style.position != Position::Static || has_t || style.opacity < 255 {
        return (1, 0);
    }
    (0, 0)
}

#[inline]
fn pseudo_should_clip(style: &BoxStyle) -> bool {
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

/// Computes intrinsic `(min_content, max_content)` outer widths for a `PseudoElementStyle`.
pub(crate) fn measure_pseudo_intrinsic(
    ctx: &LayoutContext<'_>,
    pseudo: &PseudoElementStyle,
) -> IntrinsicSizes {
    let style = &pseudo.box_style;
    if style.display == Display::None || style.is_clipped_sr_only() {
        return IntrinsicSizes::default();
    }
    let edges = BoxEdges::resolve(style, 0.0);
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

    let (min_c, max_c) = if pseudo.content.is_empty() {
        (0.0, 0.0)
    } else {
        let inh = &pseudo.inherited;
        let fid = FontId::from_inherited(inh);
        let fs = inh.font_size.max(1.0);
        let nowrap = matches!(inh.white_space, WhiteSpace::NoWrap | WhiteSpace::Pre);
        let mut min_w = 0.0f32;
        let mut max_w = 0.0f32;
        for line in pseudo.content.split('\n') {
            if nowrap {
                let lw = ctx.fonts.measure_text(fid, line, fs);
                min_w = min_w.max(lw);
                max_w = max_w.max(lw);
            } else {
                let mut lw = 0.0f32;
                let sp_w = ctx.fonts.char_advance(fid, ' ', fs);
                for (wi, word) in line.split_whitespace().enumerate() {
                    let ww = ctx.fonts.measure_text(fid, word, fs);
                    min_w = min_w.max(ww);
                    if wi > 0 {
                        lw += sp_w;
                    }
                    lw += ww;
                }
                max_w = max_w.max(lw);
            }
        }
        (min_w, max_w)
    };

    let clamped = clamp_intrinsic_sizes(min_c, max_c, style, &edges);
    let m = edges.horizontal_pb() + edges.margin_left + edges.margin_right;
    IntrinsicSizes {
        min_content: (clamped.min_content + m).max(0.0),
        max_content: (clamped.max_content + m).max(0.0),
    }
}

/// Lays out an in-flow (or pre-positioned) `PseudoElementStyle` box.
pub(crate) fn layout_pseudo_box(
    ctx: &mut LayoutContext<'_>,
    pseudo: &PseudoElementStyle,
    constraints: LayoutConstraints,
) -> LayoutOutput {
    let forced_w = ctx.forced_border_width.take();
    let forced_h = ctx.forced_border_height.take();

    let style = &pseudo.box_style;
    let inh = &pseudo.inherited;
    let edges = BoxEdges::resolve(style, constraints.available_width);

    if style.is_clipped_sr_only() {
        let (bx, _) = resolve_block_horizontal(
            style,
            &edges,
            constraints.x,
            constraints.available_width,
        );
        return LayoutOutput {
            border_box: [bx, constraints.y, 0.0, 0.0],
            margin_top: edges.margin_top,
            margin_bottom: edges.margin_bottom,
        };
    }

    let (border_x, content_w) = if let Some(fw) = forced_w {
        let cw = (fw - edges.horizontal_pb()).max(0.0);
        (constraints.x + edges.margin_left, cw)
    } else if matches!(
        style.display,
        Display::InlineBlock | Display::InlineFlex | Display::InlineGrid
    ) && style.width.is_auto()
    {
        let intr = measure_pseudo_intrinsic(ctx, pseudo);
        let avail_b = (constraints.available_width - edges.margin_left - edges.margin_right).max(0.0);
        let bw = (intr.max_content - edges.margin_left - edges.margin_right)
            .max(0.0)
            .min(avail_b)
            .max((intr.min_content - edges.margin_left - edges.margin_right).min(avail_b));
        let cw = clamp_width(
            (bw - edges.horizontal_pb()).max(0.0),
            style,
            &edges,
            constraints.available_width,
        );
        (constraints.x + edges.margin_left, cw)
    } else {
        resolve_block_horizontal(style, &edges, constraints.x, constraints.available_width)
    };

    let border_y = constraints.y;
    let content_x = border_x + edges.left_inset();
    let content_y = border_y + edges.top_inset();
    let border_w = content_w + edges.horizontal_pb();

    let cmd_start = ctx.arena.display_list.len();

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
        && let Some(bg) = &pseudo.background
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

    let avg_border =
        (edges.border[0] + edges.border[1] + edges.border[2] + edges.border[3]) * 0.25;
    let inner_r = style.border_radius.map(|r| (r as f32 - avg_border).max(0.0));
    let clip_info = if pseudo_should_clip(style) {
        let pad_x = border_x + edges.border[BoxStyle::LEFT];
        let pad_y = border_y + edges.border[BoxStyle::TOP];
        let pad_w =
            (border_w - edges.border[BoxStyle::LEFT] - edges.border[BoxStyle::RIGHT]).max(0.0);
        let idx = ctx.arena.display_list.len();
        let rounded = style.border_radius.iter().any(|&r| r > 0) && inner_r.iter().any(|&r| r > 0.0);
        if rounded {
            ctx.arena.display_list.push(DrawCmd::PushRoundedClip {
                rect: [pad_x, pad_y, pad_w, 0.0],
                radii: inner_r,
            });
        } else {
            ctx.arena.display_list.push(DrawCmd::PushClip {
                rect: [pad_x, pad_y, pad_w, 0.0],
            });
        }
        Some((idx, rounded))
    } else {
        None
    };

    // Lay out `pseudo.content` text if non-empty.
    let text_cmd_start = ctx.arena.display_list.len();
    let auto_content_h = if !pseudo.content.is_empty() {
        layout_pseudo_text(
            ctx,
            pseudo,
            content_x,
            content_y,
            content_w,
        )
    } else {
        0.0
    };
    let text_cmd_end = ctx.arena.display_list.len();

    let final_content_h = if let Some(fh) = forced_h {
        (fh - edges.vertical_pb()).max(0.0)
    } else {
        resolve_final_content_height(
            auto_content_h,
            style,
            &edges,
            constraints.available_height,
        )
    };
    let border_h = final_content_h + edges.vertical_pb();
    let mut border_box = [border_x, border_y, border_w, border_h];

    // Center flex text vertically if `display: flex | inline-flex` and `align-items: center`.
    if matches!(style.display, Display::Flex | Display::InlineFlex)
        && text_cmd_end > text_cmd_start
        && final_content_h > auto_content_h + 0.5
        && let Some(flex) = &pseudo.flex
    {
        let dy = match flex.align_items {
            css::style::AlignItems::Center => (final_content_h - auto_content_h) * 0.5,
            css::style::AlignItems::FlexEnd => final_content_h - auto_content_h,
            _ => 0.0,
        };
        if dy.abs() > 0.01 {
            for cmd in &mut ctx.arena.display_list[text_cmd_start..text_cmd_end] {
                translate_draw_cmd(cmd, 0.0, dy);
            }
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
    if let Some((idx, rounded)) = clip_info {
        let pad_h = (border_h - edges.border[BoxStyle::TOP] - edges.border[BoxStyle::BOTTOM]).max(0.0);
        if rounded {
            if let DrawCmd::PushRoundedClip { rect, .. } = &mut ctx.arena.display_list[idx] {
                rect[3] = pad_h;
            }
            ctx.arena.display_list.push(DrawCmd::PopRoundedClip);
        } else {
            if let DrawCmd::PushClip { rect } = &mut ctx.arena.display_list[idx] {
                rect[3] = pad_h;
            }
            ctx.arena.display_list.push(DrawCmd::PopClip);
        }
    }

    if style.opacity > 0 && style.opacity < 255 {
        apply_subtree_opacity(&mut ctx.arena.display_list[text_cmd_start..], style.opacity);
    }

    if style.position == Position::Relative
        && let Some(inset) = &pseudo.insets
        && !inset.is_all_auto()
    {
        let dx = inset
            .left()
            .resolve(constraints.available_width)
            .or_else(|| inset.right().resolve(constraints.available_width).map(|r| -r))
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
            for cmd in &mut ctx.arena.display_list[cmd_start..] {
                translate_draw_cmd(cmd, dx, dy);
            }
            border_box[0] += dx;
            border_box[1] += dy;
        }
    }

    if let Some(t) = pseudo.transform {
        let dx = t.translate_x.resolve_or_zero(border_box[2]);
        let dy = t.translate_y.resolve_or_zero(border_box[3]);
        if dx.abs() > 0.01 || dy.abs() > 0.01 {
            for cmd in &mut ctx.arena.display_list[cmd_start..] {
                translate_draw_cmd(cmd, dx, dy);
            }
            border_box[0] += dx;
            border_box[1] += dy;
        }
    }

    if style.opacity == 0 {
        ctx.arena.display_list.truncate(cmd_start);
    }

    ctx.update_content_width(border_box[0] + border_box[2]);

    LayoutOutput {
        border_box,
        margin_top: edges.margin_top,
        margin_bottom: edges.margin_bottom,
    }
}

fn layout_pseudo_text(
    ctx: &mut LayoutContext<'_>,
    pseudo: &PseudoElementStyle,
    x: f32,
    y: f32,
    max_width: f32,
) -> f32 {
    let inh = &pseudo.inherited;
    let fid = FontId::from_inherited(inh);
    let fs = inh.font_size.max(1.0);
    let lh = inh.line_height;
    let visible = inh.visibility == Visibility::Visible;
    let color = inh.color;
    let nowrap = matches!(inh.white_space, WhiteSpace::NoWrap | WhiteSpace::Pre);
    let avail = max_width.max(1.0);

    let align = if matches!(pseudo.box_style.display, Display::Flex | Display::InlineFlex)
        && let Some(flex) = &pseudo.flex
    {
        match flex.justify_content {
            css::style::JustifyContent::Center => TextAlign::Center,
            css::style::JustifyContent::FlexEnd => TextAlign::Right,
            _ => inh.text_align,
        }
    } else {
        inh.text_align
    };

    let mut lines: Vec<String> = Vec::new();
    for raw_line in pseudo.content.split('\n') {
        if nowrap {
            lines.push(raw_line.to_string());
            continue;
        }
        let mut cur = String::new();
        let mut cur_w = 0.0f32;
        let sp_w = ctx.fonts.char_advance(fid, ' ', fs);
        for word in raw_line.split_whitespace() {
            let ww = ctx.fonts.measure_text(fid, word, fs);
            if !cur.is_empty() && cur_w + sp_w + ww > avail {
                lines.push(std::mem::take(&mut cur));
                cur_w = 0.0;
            }
            if !cur.is_empty() {
                cur.push(' ');
                cur_w += sp_w;
            }
            cur.push_str(word);
            cur_w += ww;
        }
        if !cur.is_empty() {
            lines.push(cur);
        }
    }

    if lines.is_empty() {
        return 0.0;
    }

    let ellipsis = nowrap
        && pseudo.text_wrap.text_overflow == css::TextOverflow::Ellipsis
        && pseudo_should_clip(&pseudo.box_style);
    let mut cur_y = y;
    for line in &lines {
        let mut line_buf;
        let mut line = line;
        if ellipsis && ctx.fonts.measure_text(fid, line, fs) > avail + 0.5 {
            // css-ui-3 §text-overflow: drop trailing characters until `...` fits.
            let dots_w = ctx.fonts.measure_text(fid, "...", fs);
            let mut chars: Vec<char> = line.chars().collect();
            while !chars.is_empty() {
                let cand: String = chars.iter().collect();
                if ctx.fonts.measure_text(fid, &cand, fs) + dots_w <= avail {
                    break;
                }
                chars.pop();
            }
            line_buf = chars.iter().collect::<String>();
            line_buf.push_str("...");
            line = &line_buf;
        }
        if visible && !line.is_empty() {
            let lw = ctx.fonts.measure_text(fid, line, fs);
            let off_x = match align {
                TextAlign::Center => ((max_width - lw) * 0.5).max(0.0),
                TextAlign::Right => (max_width - lw).max(0.0),
                _ => 0.0,
            };
            let tx = x + off_x;
            let baseline = cur_y + ctx.fonts.baseline_offset(fid, fs, lh);
            ctx.arena.display_list.push(DrawCmd::DrawText {
                x: tx,
                y: cur_y,
                baseline,
                text: line.clone(),
                font_id: fid,
                font_size: fs,
                color,
                width: lw,
                letter_spacing: 0.0,
            });
            if inh.text_decoration == TextDecoration::Underline {
                let uy = baseline + (fs * 0.12).max(1.5);
                ctx.arena.display_list.push(DrawCmd::DrawLine {
                    x1: tx,
                    y1: uy,
                    x2: tx + lw,
                    y2: uy,
                    thickness: (fs / 14.0).clamp(1.0, 2.0),
                    color,
                });
            }
        }
        cur_y += lh;
    }
    cur_y - y
}

/// Lays out an out-of-flow (`position: absolute | fixed`) `PseudoElementStyle` box.
pub(crate) fn layout_pseudo_abspos(
    ctx: &mut LayoutContext<'_>,
    pseudo: &PseudoElementStyle,
    cb: [f32; 4],
    static_pos: (f32, f32),
) {
    if !is_pseudo_rendered(pseudo) {
        return;
    }
    let style = &pseudo.box_style;
    if style.is_clipped_sr_only()
        || style.opacity == 0
        || pseudo.inherited.visibility == Visibility::Hidden
    {
        return;
    }

    let edges = BoxEdges::resolve(style, cb[2]);
    let inset = pseudo.insets.unwrap_or_default();
    let left = inset.left().resolve(cb[2]);
    let right = inset.right().resolve(cb[2]);
    let top = inset.top().resolve(cb[3]);
    let bottom = inset.bottom().resolve(cb[3]);

    let explicit_border_w =
        resolve_content_width(style, &edges, cb[2]).map(|cw| cw + edges.horizontal_pb());
    let shrink_w = |ctx: &LayoutContext<'_>, max_avail: f32| -> f32 {
        let intr = measure_pseudo_intrinsic(ctx, pseudo);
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
        (None, Some(r), Some(w)) => {
            (cb[0] + cb[2] - r - edges.margin_right - w - edges.margin_left, w)
        }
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
        resolve_definite_content_height(style, &edges, Some(cb[3])).map(|ch| ch + edges.vertical_pb());
    let (abs_y, forced_h, align_bottom) = match (top, bottom, explicit_border_h) {
        (Some(t), Some(b), None) => {
            let h = (cb[3] - t - b - edges.margin_top - edges.margin_bottom).max(0.0);
            (cb[1] + t + edges.margin_top, Some(h), None)
        }
        (Some(t), _, h_opt) => (cb[1] + t + edges.margin_top, h_opt, None),
        (None, Some(b), Some(h)) => (cb[1] + cb[3] - b - edges.margin_bottom - h, Some(h), None),
        (None, Some(b), None) => (cb[1], None, Some(b)),
        (None, None, h_opt) => (static_pos.1 + edges.margin_top, h_opt, None),
    };

    let is_fixed_layer = style.position == Position::Fixed && ctx.fixed_cb.is_none();
    if is_fixed_layer {
        ctx.arena.display_list.push(DrawCmd::PushFixedLayer);
    }

    let cmd_start = ctx.arena.display_list.len();
    ctx.forced_border_width = Some(abs_w);
    ctx.forced_border_height = forced_h;
    let out = layout_pseudo_box(
        ctx,
        pseudo,
        LayoutConstraints {
            x: abs_x,
            y: abs_y,
            available_width: abs_w + edges.margin_left + edges.margin_right,
            available_height: Some(cb[3]),
        },
    );

    if let Some(b) = align_bottom {
        let target_y = cb[1] + cb[3] - b - edges.margin_bottom - out.border_box[3];
        let dy = target_y - out.border_box[1];
        if dy.abs() > 0.01 {
            for cmd in &mut ctx.arena.display_list[cmd_start..] {
                translate_draw_cmd(cmd, 0.0, dy);
            }
        }
    }

    if is_fixed_layer {
        ctx.arena.display_list.push(DrawCmd::PopFixedLayer);
    }
}
