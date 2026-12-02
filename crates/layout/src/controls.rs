//! Replaced elements (`<img>`, `<hr>`) and HTML form controls
//! (`<input>`, `<button>`, `<textarea>`, `<select>`).

use core_arena::{DomArena, NodeId, NodeKind, TagId};
use css::{Color, Visibility};

use crate::display_list::DrawCmd;
use crate::fc::{LayoutContext, apply_opacity};
use crate::fonts::FontId;

const CONTROL_BORDER_COLOR: Color = Color::rgb(118, 118, 118);
const CONTROL_BG_WHITE: Color = Color::WHITE;
const PLACEHOLDER_COLOR: Color = Color::rgb(130, 130, 130);

/// Returns `true` if `node` is an atomic replaced element or form control in inline flow.
#[inline]
pub fn is_atomic_inline_element(dom: &DomArena, node: NodeId) -> bool {
    if dom.kind(node) != NodeKind::Element {
        return false;
    }
    matches!(
        dom.tag(node),
        TagId::Img | TagId::Svg | TagId::Input | TagId::Button | TagId::Textarea | TagId::Select
    )
}

/// Returns `true` if `node` is an `<object>` whose `data` attribute resolved to a decoded image.
#[inline]
pub fn is_renderable_image_object(ctx: &LayoutContext<'_>, node: NodeId) -> bool {
    ctx.dom.kind(node) == NodeKind::Element
        && ctx.dom.tag(node) == TagId::Object
        && ctx
            .dom
            .attr(node, "data")
            .is_some_and(|d| ctx.images.get(d).is_some())
}

/// Measures an `<img>` or image `<object>` element's `(width, height)` in CSS pixels.
pub fn measure_image(ctx: &LayoutContext<'_>, node: NodeId, max_width: f32) -> (f32, f32) {
    let style = ctx.styles.box_style(node);
    let src = if ctx.dom.tag(node) == TagId::Object {
        ctx.dom.attr(node, "data").unwrap_or("")
    } else {
        ctx.images
            .selected_src(node)
            .or_else(|| ctx.dom.attr_src(node))
            .unwrap_or("")
    };
    let intrinsic = ctx.images.get(src).map(|(w, h)| (w as f32, h as f32));

    let attr_w = ctx.dom.attr_width(node).and_then(parse_html_dim);
    let attr_h = ctx.dom.attr_height(node).and_then(parse_html_dim);

    let css_w = if max_width > 0.0 {
        style.width.resolve(max_width)
    } else {
        style.width.to_px_raw()
    };
    let css_h = style.height.to_px_raw();

    let spec_w = css_w.or(attr_w);
    let spec_h = css_h.or(attr_h);

    let (mut w, mut h) = match (spec_w, spec_h, intrinsic) {
        (Some(w), Some(h), _) => (w, h),
        (Some(w), None, Some((iw, ih))) if iw > 0.0 => (w, w * (ih / iw)),
        (None, Some(h), Some((iw, ih))) if ih > 0.0 => (h * (iw / ih), h),
        (Some(w), None, _) => (w, (w * 0.75).clamp(16.0, 200.0)),
        (None, Some(h), _) => ((h * 1.33).clamp(16.0, 300.0), h),
        (None, None, Some((iw, ih))) => (iw, ih),
        (None, None, None) => {
            let alt = ctx.dom.attr_alt(node).unwrap_or("").trim();
            if !alt.is_empty() {
                let inh = ctx.styles.inherited(node);
                let fid = FontId::from_inherited(inh);
                let tw = ctx.fonts.measure_text(fid, alt, inh.font_size.min(13.0));
                ((tw + 12.0).min(max_width.max(40.0)), 22.0)
            } else {
                // Spacer or unloaded decorative image without dimensions.
                (0.0, 0.0)
            }
        }
    };

    // Respect max-width / min-width (only resolve percentage max-width when max_width is definite).
    let max_w_resolved = if max_width > 0.0 {
        style.max_width.resolve(max_width)
    } else {
        style.max_width.to_px_raw()
    };
    if let Some(max_w) = max_w_resolved
        && w > max_w
        && w > 0.0
    {
        let ratio = max_w / w;
        w = max_w;
        if spec_h.is_none() {
            h *= ratio;
        }
    }
    if max_width > 0.0 && w > max_width && style.width.is_auto() {
        let ratio = max_width / w;
        w = max_width;
        if spec_h.is_none() {
            h *= ratio;
        }
    }

    (w.max(0.0), h.max(0.0))
}

/// Measures an inline `<svg>` element's `(width, height)` in CSS pixels.
pub fn measure_svg(ctx: &LayoutContext<'_>, node: NodeId, max_width: f32) -> (f32, f32) {
    let style = ctx.styles.box_style(node);
    let css_w = if max_width > 0.0 {
        style.width.resolve(max_width)
    } else {
        style.width.to_px_raw()
    };
    let css_h = style.height.to_px_raw();
    let attr_w = ctx.dom.attr_width(node).and_then(parse_html_dim);
    let attr_h = ctx.dom.attr_height(node).and_then(parse_html_dim);
    let vb = ctx.dom.attr(node, "viewbox").and_then(parse_svg_viewbox_size);

    let spec_w = css_w.or(attr_w);
    let spec_h = css_h.or(attr_h);

    let (mut w, mut h) = match (spec_w, spec_h, vb) {
        (Some(w), Some(h), _) => (w, h),
        (Some(w), None, Some((vw, vh))) if vw > 0.0 => {
            (w, (w as f64 * vh as f64 / vw as f64) as f32)
        }
        (None, Some(h), Some((vw, vh))) if vh > 0.0 => {
            ((h as f64 * vw as f64 / vh as f64) as f32, h)
        }
        (Some(w), None, _) => (w, w),
        (None, Some(h), _) => (h, h),
        (None, None, Some((vw, vh))) => (vw, vh),
        (None, None, None) => (16.0, 16.0),
    };

    let max_w_resolved = if max_width > 0.0 {
        style.max_width.resolve(max_width)
    } else {
        style.max_width.to_px_raw()
    };
    if let Some(max_w) = max_w_resolved
        && w > max_w
        && w > 0.0
    {
        if spec_h.is_none() {
            h = (h as f64 * max_w as f64 / w as f64) as f32;
        }
        w = max_w;
    }
    if max_width > 0.0 && w > max_width && spec_w.is_none() && w > 0.0 {
        if spec_h.is_none() {
            h = (h as f64 * max_width as f64 / w as f64) as f32;
        }
        w = max_width;
    }
    let min_w_resolved = if max_width > 0.0 {
        style.min_width.resolve(max_width)
    } else {
        style.min_width.to_px_raw()
    };
    if let Some(min_w) = min_w_resolved
        && !style.min_width.is_zero()
        && w < min_w
    {
        if spec_h.is_none() && w > 0.0 {
            h = (h as f64 * min_w as f64 / w as f64) as f32;
        }
        w = min_w;
    }
    if let Some(max_h) = style.max_height.to_px_raw()
        && h > max_h
        && h > 0.0
    {
        if spec_w.is_none() {
            w = (w as f64 * max_h as f64 / h as f64) as f32;
        }
        h = max_h;
    }
    if let Some(min_h) = style.min_height.to_px_raw()
        && !style.min_height.is_zero()
        && h < min_h
    {
        if spec_w.is_none() && h > 0.0 {
            w = (w as f64 * min_h as f64 / h as f64) as f32;
        }
        h = min_h;
    }
    (w.max(0.0), h.max(0.0))
}

fn parse_svg_viewbox_size(vb: &str) -> Option<(f32, f32)> {
    let mut nums = vb
        .split(|c: char| c.is_ascii_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse::<f32>().ok());
    let _x = nums.next()?;
    let _y = nums.next()?;
    let w = nums.next()?;
    let h = nums.next()?;
    if w > 0.0 && h > 0.0 {
        Some((w, h))
    } else {
        None
    }
}

/// Serializes an inline `<svg>` DOM subtree back to XML for `paint::svg::rasterize_svg`.
pub fn serialize_svg_subtree(dom: &DomArena, root: NodeId) -> String {
    let mut out = String::with_capacity(256);
    serialize_svg_rec(dom, root, &mut out, 0);
    out
}

fn serialize_svg_rec(dom: &DomArena, node: NodeId, out: &mut String, depth: u32) {
    if depth > 32 {
        return;
    }
    match dom.kind(node) {
        NodeKind::Element => {
            let tag = dom.tag_name(node);
            out.push('<');
            out.push_str(tag);
            for attr in dom.attrs(node) {
                let name = dom.atoms.resolve(attr.name);
                let val = dom.text_slice(attr.value);
                out.push(' ');
                out.push_str(name);
                out.push_str("=\"");
                for ch in val.chars() {
                    match ch {
                        '"' => out.push_str("&quot;"),
                        '&' => out.push_str("&amp;"),
                        '<' => out.push_str("&lt;"),
                        '>' => out.push_str("&gt;"),
                        _ => out.push(ch),
                    }
                }
                out.push('"');
            }
            let has_children = dom.children(node).next().is_some();
            if !has_children {
                out.push_str("/>");
            } else {
                out.push('>');
                for child in dom.children(node) {
                    serialize_svg_rec(dom, child, out, depth + 1);
                }
                out.push_str("</");
                out.push_str(tag);
                out.push('>');
            }
        }
        NodeKind::Text => {
            for ch in dom.text(node).chars() {
                match ch {
                    '&' => out.push_str("&amp;"),
                    '<' => out.push_str("&lt;"),
                    '>' => out.push_str("&gt;"),
                    _ => out.push(ch),
                }
            }
        }
        NodeKind::Document | NodeKind::Comment => {}
    }
}

/// Emits display list commands for an inline `<svg>` at `rect = [x, y, w, h]`.
pub fn paint_svg(ctx: &mut LayoutContext<'_>, node: NodeId, rect: [f32; 4]) {
    ctx.arena.push_box(node, rect);
    let style = ctx.styles.box_style(node);
    let inh = ctx.styles.inherited(node);
    if inh.visibility == Visibility::Hidden || style.opacity == 0 {
        return;
    }
    if rect[2] <= 0.0 || rect[3] <= 0.0 {
        return;
    }
    ctx.emit_box_decoration(node, rect);
    let xml = serialize_svg_subtree(ctx.dom, node);
    ctx.arena.display_list.push(DrawCmd::DrawSvg {
        rect,
        xml,
        current_color: apply_opacity(inh.color, style.opacity),
    });
    ctx.emit_outline(node, rect);
}

/// Emits display list commands for an `<img>` at `rect = [x, y, w, h]`.
pub fn paint_image(ctx: &mut LayoutContext<'_>, node: NodeId, rect: [f32; 4]) {
    ctx.arena.push_box(node, rect);
    if ctx.styles.inherited(node).visibility == Visibility::Hidden {
        return;
    }
    if rect[2] <= 0.0 || rect[3] <= 0.0 {
        return;
    }
    ctx.emit_box_decoration(node, rect);
    let src = if ctx.dom.tag(node) == TagId::Object {
        ctx.dom.attr(node, "data").unwrap_or("").to_string()
    } else {
        ctx.images
            .selected_src(node)
            .or_else(|| ctx.dom.attr_src(node))
            .unwrap_or("")
            .to_string()
    };
    let alt = ctx.dom.attr_alt(node).unwrap_or("").to_string();
    ctx.arena.display_list.push(DrawCmd::DrawImage {
        rect,
        src,
        alt,
        node_id: node,
    });
    ctx.emit_outline(node, rect);
}

/// Measures a form control (`<input>`, `<button>`, `<textarea>`, `<select>`) -> `(width, height)`.
pub fn measure_form_control(ctx: &LayoutContext<'_>, node: NodeId, max_width: f32) -> (f32, f32) {
    measure_form_control_with_height(ctx, node, max_width, None)
}

/// Measures a form control with an optional containing block height for percentage heights.
pub fn measure_form_control_with_height(
    ctx: &LayoutContext<'_>,
    node: NodeId,
    max_width: f32,
    avail_height: Option<f32>,
) -> (f32, f32) {
    let tag = ctx.dom.tag(node);
    let style = ctx.styles.box_style(node);
    let inh = ctx.styles.inherited(node);
    let font_size = inh.font_size.clamp(10.0, 28.0);
    let fid = FontId::from_inherited(inh);
    let edges = crate::fc::BoxEdges::resolve(style, max_width.max(0.0));

    let (default_w, default_h) = match tag {
        TagId::Input => {
            let ty = ctx.dom.attr_type(node).unwrap_or("text");
            if ty.eq_ignore_ascii_case("hidden") {
                return (0.0, 0.0);
            } else if ty.eq_ignore_ascii_case("checkbox") || ty.eq_ignore_ascii_case("radio") {
                (14.0, 14.0)
            } else if ty.eq_ignore_ascii_case("submit")
                || ty.eq_ignore_ascii_case("button")
                || ty.eq_ignore_ascii_case("reset")
            {
                let label = match ctx.form_value(node) {
                    Some(v) => v,
                    None if ty.eq_ignore_ascii_case("reset") => "Reset",
                    None if ty.eq_ignore_ascii_case("button") => "",
                    None => "Submit",
                };
                let tw = ctx.fonts.measure_text(fid, label, font_size);
                if label.is_empty() {
                    (
                        26.0f32.max(edges.horizontal_pb()),
                        (font_size + edges.vertical_pb().max(12.0)).max(26.0),
                    )
                } else {
                    (
                        (tw + edges.horizontal_pb().max(20.0)).max(56.0),
                        (font_size + edges.vertical_pb().max(12.0)).max(26.0),
                    )
                }
            } else {
                // Text/search/email/url/password input.
                let size_chars = ctx
                    .dom
                    .attr(node, "size")
                    .and_then(|s| s.trim().parse::<f32>().ok())
                    .unwrap_or(20.0)
                    .clamp(4.0, 80.0);
                let char_w = ctx.fonts.char_advance(fid, '0', font_size).max(7.0);
                let w = (size_chars * char_w + edges.horizontal_pb().max(14.0)).clamp(80.0, 480.0);
                (w, (font_size + edges.vertical_pb().max(12.0)).max(26.0))
            }
        }
        TagId::Button => {
            let label = collect_text_content(ctx.dom, node);
            let h_pb = edges.horizontal_pb();
            let v_pb = edges.vertical_pb();
            if label.is_empty() {
                (h_pb, v_pb)
            } else {
                let tw = ctx.fonts.measure_text(fid, &label, font_size);
                ((tw + h_pb.max(12.0)).max(24.0), (font_size + v_pb.max(8.0)).max(24.0))
            }
        }
        TagId::Textarea => {
            let cols = ctx
                .dom
                .attr(node, "cols")
                .and_then(|s| s.trim().parse::<f32>().ok())
                .unwrap_or(30.0)
                .clamp(10.0, 100.0);
            let rows = ctx
                .dom
                .attr(node, "rows")
                .and_then(|s| s.trim().parse::<f32>().ok())
                .unwrap_or(4.0)
                .clamp(2.0, 30.0);
            let char_w = ctx.fonts.char_advance(FontId::MonoRegular, '0', font_size).max(7.0);
            (
                (cols * char_w + edges.horizontal_pb().max(12.0)).clamp(120.0, 560.0),
                (rows * (font_size * 1.3) + edges.vertical_pb().max(10.0)).max(48.0),
            )
        }
        TagId::Select => {
            let label = first_option_text(ctx.dom, node);
            let tw = ctx.fonts.measure_text(fid, &label, font_size);
            (
                (tw + edges.horizontal_pb().max(30.0)).max(90.0),
                (font_size + edges.vertical_pb().max(12.0)).max(26.0),
            )
        }
        _ => (0.0, 0.0),
    };

    let spec_w = if max_width > 0.0 {
        style.width.resolve(max_width)
    } else {
        style.width.to_px_raw()
    };
    let mut w = match spec_w {
        Some(raw) => match style.box_sizing {
            css::BoxSizing::ContentBox => raw + edges.horizontal_pb(),
            css::BoxSizing::BorderBox => raw,
        },
        None => default_w,
    };

    let h_spec = crate::fc::resolve_height_length(style.height, avail_height);
    let mut h = match h_spec {
        Some(raw) => match style.box_sizing {
            css::BoxSizing::ContentBox => raw + edges.vertical_pb(),
            css::BoxSizing::BorderBox => raw,
        },
        None => default_h,
    };

    let resolve_w_bound = |len: css::CompactLength| -> Option<f32> {
        let raw = if max_width > 0.0 {
            len.resolve(max_width)
        } else {
            len.to_px_raw()
        }?;
        Some(match style.box_sizing {
            css::BoxSizing::ContentBox => raw + edges.horizontal_pb(),
            css::BoxSizing::BorderBox => raw,
        })
    };
    if let Some(max_w) = resolve_w_bound(style.max_width) {
        w = w.min(max_w.max(0.0));
    }
    if !style.min_width.is_zero()
        && let Some(min_w) = resolve_w_bound(style.min_width)
    {
        w = w.max(min_w.max(0.0));
    }
    if max_width > 0.0 && style.width.is_percent() {
        w = w.min(max_width);
    } else if max_width > 0.0 && spec_w.is_none() {
        w = w.min(max_width);
    }

    if let Some(max_h) = crate::fc::resolve_height_length(style.max_height, avail_height) {
        let mh = match style.box_sizing {
            css::BoxSizing::ContentBox => max_h + edges.vertical_pb(),
            css::BoxSizing::BorderBox => max_h,
        };
        h = h.min(mh.max(0.0));
    }
    if !style.min_height.is_zero()
        && let Some(min_h) = crate::fc::resolve_height_length(style.min_height, avail_height)
    {
        let mh = match style.box_sizing {
            css::BoxSizing::ContentBox => min_h + edges.vertical_pb(),
            css::BoxSizing::BorderBox => min_h,
        };
        h = h.max(mh.max(0.0));
    }

    (w.max(0.0), h.max(0.0))
}

/// Emits display list commands for a form control at `rect = [x, y, w, h]`.
pub fn paint_form_control(ctx: &mut LayoutContext<'_>, node: NodeId, rect: [f32; 4]) {
    ctx.arena.push_box(node, rect);
    let inh = *ctx.styles.inherited(node);
    let style = *ctx.styles.box_style(node);
    if inh.visibility == Visibility::Hidden
        || style.opacity == 0
        || rect[2] <= 0.0
        || rect[3] <= 0.0
    {
        return;
    }

    let tag = ctx.dom.tag(node);
    let font_size = inh.font_size.clamp(10.0, 28.0);
    let fid = FontId::from_inherited(&inh);
    let text_base_color = apply_opacity(inh.color, style.opacity);

    match tag {
        TagId::Input => {
            let ty = ctx.dom.attr_type(node).unwrap_or("text");
            if ty.eq_ignore_ascii_case("hidden") {
                return;
            }
            if ty.eq_ignore_ascii_case("checkbox") || ty.eq_ignore_ascii_case("radio") {
                let radius = if ty.eq_ignore_ascii_case("radio") {
                    [(rect[2].min(rect[3]) * 0.5) as u8; 4]
                } else {
                    [2; 4]
                };
                ctx.arena.display_list.push(DrawCmd::FillRect {
                    rect,
                    color: apply_opacity(CONTROL_BG_WHITE, style.opacity),
                    border_radius: radius,
                });
                ctx.arena.display_list.push(DrawCmd::BorderRect {
                    rect,
                    widths: [1.0; 4],
                    styles: [css::BorderStyle::Solid; 4],
                    color: apply_opacity(CONTROL_BORDER_COLOR, style.opacity),
                    border_radius: radius,
                });
                if ctx.dom.attr(node, "checked").is_some() {
                    let inset = 3.0;
                    ctx.arena.display_list.push(DrawCmd::FillRect {
                        rect: [
                            rect[0] + inset,
                            rect[1] + inset,
                            (rect[2] - inset * 2.0).max(2.0),
                            (rect[3] - inset * 2.0).max(2.0),
                        ],
                        color: apply_opacity(Color::rgb(0, 102, 204), style.opacity),
                        border_radius: radius,
                    });
                }
                ctx.emit_outline(node, rect);
                return;
            }

            if ty.eq_ignore_ascii_case("submit")
                || ty.eq_ignore_ascii_case("button")
                || ty.eq_ignore_ascii_case("reset")
            {
                let bg = apply_opacity(style.background_color, style.opacity);
                let label = match ctx.form_value(node) {
                    Some(v) => v,
                    None if ty.eq_ignore_ascii_case("reset") => "Reset",
                    None if ty.eq_ignore_ascii_case("button") => "",
                    None => "Submit",
                }
                .to_string();
                paint_button_box(ctx, node, rect, bg, &style, &label, fid, font_size, text_base_color);
                ctx.emit_outline(node, rect);
                return;
            }

            // Text / search / password input.
            let bg = apply_opacity(style.background_color, style.opacity);
            if !bg.is_transparent() {
                ctx.arena.display_list.push(DrawCmd::FillRect {
                    rect,
                    color: bg,
                    border_radius: style.border_radius,
                });
            }
            if let Some(bg_img) = ctx.styles.background(node) {
                ctx.arena.display_list.push(DrawCmd::BackgroundImage {
                    rect,
                    bg: Box::new(bg_img.clone()),
                border_radius: style.border_radius,
                });
            }
            if style.has_visible_border() && !style.border_color.is_transparent() {
                ctx.arena.display_list.push(DrawCmd::BorderRect {
                    rect,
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
            }

            let val = ctx.form_value(node).unwrap_or("");
            let (display_text, text_color) = if !val.is_empty() {
                if ty.eq_ignore_ascii_case("password") {
                    ("*".repeat(val.chars().count()), text_base_color)
                } else {
                    (val.to_string(), text_base_color)
                }
            } else if let Some(ph) = ctx.dom.attr_placeholder(node) {
                (ph.to_string(), apply_opacity(PLACEHOLDER_COLOR, style.opacity))
            } else {
                (String::new(), text_base_color)
            };

            if !display_text.is_empty() {
                let left_pad =
                    (style.border_left_px() + style.padding_left().resolve_or_zero(rect[2])).max(6.0);
                let right_pad =
                    (style.border_right_px() + style.padding_right().resolve_or_zero(rect[2])).max(4.0);
                let top_pad = style.border_top_px().max(1.0);
                let bot_pad = style.border_bottom_px().max(1.0);
                ctx.arena.display_list.push(DrawCmd::PushClip {
                    rect: [
                        rect[0] + left_pad - 2.0,
                        rect[1] + top_pad,
                        (rect[2] - (left_pad - 2.0) - right_pad).max(0.0),
                        (rect[3] - top_pad - bot_pad).max(0.0),
                    ],
                });
                let baseline = rect[1] + ctx.fonts.baseline_offset(fid, font_size, rect[3]);
                ctx.arena.display_list.push(DrawCmd::DrawText {
                    x: rect[0] + left_pad,
                    y: rect[1],
                    baseline,
                    text: display_text,
                    font_id: fid,
                    font_size,
                    color: text_color,
                                    width: f32::INFINITY,
                    letter_spacing: 0.0,
                });
                ctx.arena.display_list.push(DrawCmd::PopClip);
            }
        }
        TagId::Button => {
            let bg = apply_opacity(style.background_color, style.opacity);
            let label = collect_text_content(ctx.dom, node);
            paint_button_box(ctx, node, rect, bg, &style, &label, fid, font_size, text_base_color);
        }
        TagId::Textarea => {
            let bg = if style.background_color.is_transparent() {
                CONTROL_BG_WHITE
            } else {
                apply_opacity(style.background_color, style.opacity)
            };
            ctx.arena.display_list.push(DrawCmd::FillRect {
                rect,
                color: bg,
                border_radius: style.border_radius.map(|r| r.max(2)),
            });
            ctx.arena.display_list.push(DrawCmd::BorderRect {
                rect,
                widths: [1.0; 4],
                styles: [css::BorderStyle::Solid; 4],
                color: CONTROL_BORDER_COLOR,
                border_radius: style.border_radius.map(|r| r.max(2)),
            });

            let text = ctx
                .form_values
                .and_then(|m| m.get(&node).cloned())
                .unwrap_or_else(|| collect_raw_text_content(ctx.dom, node));
            let (display_text, color) = if !text.is_empty() {
                (text, inh.color)
            } else if let Some(ph) = ctx.dom.attr_placeholder(node) {
                (ph.to_string(), PLACEHOLDER_COLOR)
            } else {
                (String::new(), inh.color)
            };

            if !display_text.is_empty() {
                let left_pad =
                    (style.border_left_px() + style.padding_left().resolve_or_zero(rect[2])).max(6.0);
                let right_pad =
                    (style.border_right_px() + style.padding_right().resolve_or_zero(rect[2])).max(4.0);
                let top_pad = (style.border_top_px() + style.padding_top().resolve_or_zero(rect[2])).max(4.0);
                ctx.arena.display_list.push(DrawCmd::PushClip {
                    rect: [
                        rect[0] + (left_pad - 4.0).max(2.0),
                        rect[1] + 2.0,
                        (rect[2] - (left_pad - 4.0).max(2.0) - right_pad).max(0.0),
                        (rect[3] - 4.0).max(0.0),
                    ],
                });
                let lh = (font_size * 1.3).max(16.0);
                let mut cur_y = rect[1] + top_pad;
                for line in display_text.split('\n') {
                    let baseline = cur_y + ctx.fonts.baseline_offset(FontId::MonoRegular, font_size, lh);
                    ctx.arena.display_list.push(DrawCmd::DrawText {
                        x: rect[0] + left_pad,
                        y: cur_y,
                        baseline,
                        text: line.to_string(),
                        font_id: FontId::MonoRegular,
                        font_size,
                        color,
                                            width: f32::INFINITY,
                        letter_spacing: 0.0,
                    });
                    cur_y += lh;
                }
                ctx.arena.display_list.push(DrawCmd::PopClip);
            }
        }
        TagId::Select => {
            let bg = if style.background_color.is_transparent() {
                CONTROL_BG_WHITE
            } else {
                apply_opacity(style.background_color, style.opacity)
            };
            ctx.arena.display_list.push(DrawCmd::FillRect {
                rect,
                color: bg,
                border_radius: style.border_radius.map(|r| r.max(2)),
            });
            ctx.arena.display_list.push(DrawCmd::BorderRect {
                rect,
                widths: [1.0; 4],
                styles: [css::BorderStyle::Solid; 4],
                color: CONTROL_BORDER_COLOR,
                border_radius: style.border_radius.map(|r| r.max(2)),
            });
            let label = first_option_text(ctx.dom, node);
            let baseline = rect[1] + ctx.fonts.baseline_offset(fid, font_size, rect[3]);
            let left_pad =
                (style.border_left_px() + style.padding_left().resolve_or_zero(rect[2])).max(6.0);
            ctx.arena.display_list.push(DrawCmd::PushClip {
                rect: [
                    rect[0] + (left_pad - 4.0).max(2.0),
                    rect[1] + 1.0,
                    (rect[2] - (left_pad - 4.0).max(2.0) - 2.0).max(0.0),
                    (rect[3] - 2.0).max(0.0),
                ],
            });
            if !label.is_empty() {
                ctx.arena.display_list.push(DrawCmd::DrawText {
                    x: rect[0] + left_pad,
                    y: rect[1],
                    baseline,
                    text: label,
                    font_id: fid,
                    font_size,
                    color: inh.color,
                                    width: f32::INFINITY,
                    letter_spacing: 0.0,
                });
            }
            ctx.arena.display_list.push(DrawCmd::DrawText {
                x: (rect[0] + rect[2] - 16.0).max(rect[0] + 4.0),
                y: rect[1],
                baseline,
                text: "v".to_string(),
                font_id: fid,
                font_size: (font_size * 0.85).max(10.0),
                color: Color::DARK_GRAY,
                            width: f32::INFINITY,
                letter_spacing: 0.0,
            });
            ctx.arena.display_list.push(DrawCmd::PopClip);
        }
        _ => {}
    }
    ctx.emit_outline(node, rect);
}

#[allow(clippy::too_many_arguments)]
fn paint_button_box(
    ctx: &mut LayoutContext<'_>,
    node: NodeId,
    rect: [f32; 4],
    bg: Color,
    style: &css::BoxStyle,
    label: &str,
    fid: FontId,
    font_size: f32,
    text_color: Color,
) {
    if !bg.is_transparent() {
        ctx.arena.display_list.push(DrawCmd::FillRect {
            rect,
            color: bg,
            border_radius: style.border_radius,
        });
    }
    if let Some(bg_img) = ctx.styles.background(node) {
        ctx.arena.display_list.push(DrawCmd::BackgroundImage {
            rect,
            bg: Box::new(bg_img.clone()),
                border_radius: style.border_radius,
        });
    }
    if style.has_visible_border() && !style.border_color.is_transparent() {
        ctx.arena.display_list.push(DrawCmd::BorderRect {
            rect,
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
    }
    if !label.is_empty() {
        let tw = ctx.fonts.measure_text(fid, label, font_size);
        let tx = rect[0] + ((rect[2] - tw) * 0.5).max(2.0);
        let baseline = rect[1] + ctx.fonts.baseline_offset(fid, font_size, rect[3]);
        ctx.arena.display_list.push(DrawCmd::PushClip { rect });
        ctx.arena.display_list.push(DrawCmd::DrawText {
            x: tx,
            y: rect[1],
            baseline,
            text: label.to_string(),
            font_id: fid,
            font_size,
            color: text_color,
                    width: tw,
            letter_spacing: 0.0,
        });
        ctx.arena.display_list.push(DrawCmd::PopClip);
    }
    if let Some(after) = ctx.styles.after(node)
        && !after.content.is_empty()
    {
        let a_fid = FontId::from_inherited(&after.inherited);
        let a_size = after.inherited.font_size.max(1.0);
        let a_tw = ctx.fonts.measure_text(a_fid, &after.content, a_size);
        let ax = rect[0] + rect[2] - style.border_right_px() - 10.0 - a_tw;
        let ay = rect[1] + style.border_top_px() + style.padding_top().to_px_raw().unwrap_or(0.0);
        let baseline = ay + ctx.fonts.baseline_offset(a_fid, a_size, a_size * 1.2);
        ctx.arena.display_list.push(DrawCmd::DrawText {
            x: ax,
            y: ay,
            baseline,
            text: after.content.clone(),
            font_id: a_fid,
            font_size: a_size,
            color: after.inherited.color,
                    width: a_tw,
            letter_spacing: 0.0,
        });
    }
}

fn collect_text_content(dom: &DomArena, node: NodeId) -> String {
    let mut out = String::new();
    for desc in dom.descendants(node) {
        if dom.kind(desc) == NodeKind::Text {
            let t = dom.text(desc).trim();
            if !t.is_empty() {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(t);
            }
        }
    }
    out
}

fn collect_raw_text_content(dom: &DomArena, node: NodeId) -> String {
    let mut out = String::new();
    for desc in dom.descendants(node) {
        if dom.kind(desc) == NodeKind::Text {
            out.push_str(dom.text(desc));
        }
    }
    out
}

fn first_option_text(dom: &DomArena, select: NodeId) -> String {
    let mut fallback = String::new();
    for desc in dom.descendants(select) {
        if dom.kind(desc) == NodeKind::Element && dom.tag(desc) == TagId::Option {
            let t = collect_text_content(dom, desc);
            if dom.attr(desc, "selected").is_some() {
                return t;
            }
            if fallback.is_empty() {
                fallback = t;
            }
        }
    }
    fallback
}

fn parse_html_dim(raw: &str) -> Option<f32> {
    let trimmed = raw.trim();
    if trimmed.ends_with('%') {
        return None;
    }
    let num = trimmed.strip_suffix("px").unwrap_or(trimmed).trim();
    num.parse::<f32>().ok().filter(|v| v.is_finite() && *v >= 0.0)
}
