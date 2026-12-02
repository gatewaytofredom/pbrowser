//! Pluggable layout engine for `pbrowser`.
//!
//! Organizes layout around the [`FormattingContext`] trait with independent modules:
//! - [`block::BlockFC`] (block boxes, centering, margin collapsing, lists, floats)
//! - [`inline::InlineFC`] (word wrapping with real `fontdue` metrics, `inline-block`, `<img>`, controls)
//! - [`pre::PreFC`] (`<pre>` / `white-space: pre | pre-wrap`)
//! - [`table::TableFC`] (tables with intrinsic column sizing, `colspan`, `rowspan`, `valign`)

pub mod block;
pub mod controls;
pub mod display_list;
pub mod fc;
pub mod flex;
pub mod fonts;
pub mod grid;
pub mod inline;
pub mod pre;
pub(crate) mod pseudo;
pub mod table;

use core_arena::{DomArena, NodeId, NodeKind, TagId};
use css::{Color, StyleTable, Viewport};

pub use block::BlockFC;
pub use display_list::{
    DisplayList, DrawCmd, FormValues, HitKind, HitResult, ImageSizes, LayoutArena, PAINT_CHUNK_LEN,
    PaintChunk, build_paint_chunks,
};
pub use fc::{
    BoxEdges, FormattingContext, IntrinsicSizes, LayoutConstraints, LayoutContext, LayoutOutput,
    dispatch_layout, dispatch_measure_intrinsic,
};
pub use flex::FlexFC;
pub use fonts::{DEJAVU_FONT_DIR, FontId, FontMetrics, FontSet};
pub use grid::GridFC;
pub use inline::InlineFC;
pub use pre::PreFC;
pub use table::TableFC;

/// Lays out a styled `DomArena` into a flat `LayoutArena` + `DisplayList`.
pub fn layout_document(
    dom: &DomArena,
    styles: &StyleTable,
    viewport: Viewport,
    fonts: &FontSet,
    images: &ImageSizes,
) -> LayoutArena {
    layout_document_with_forms(dom, styles, viewport, fonts, images, None)
}

/// Lays out a styled `DomArena` with optional live interactive `FormValues`.
pub fn layout_document_with_forms(
    dom: &DomArena,
    styles: &StyleTable,
    viewport: Viewport,
    fonts: &FontSet,
    images: &ImageSizes,
    form_values: Option<&FormValues>,
) -> LayoutArena {
    let mut ctx = LayoutContext::new(
        dom,
        styles,
        fonts,
        images,
        form_values,
        viewport.width,
        viewport.height,
    );

    if dom.is_empty() {
        return ctx.arena;
    }

    // Determine page canvas background from `body` or `html` (CSS 2.1 §14.2).
    let (root_target, page_bg, root_has_definite_h) = find_layout_root_and_bg(dom, styles);
    ctx.arena.page_background = page_bg;

    let Some(root) = root_target else {
        return ctx.arena;
    };

    // The root box's top margin collapses with its first in-flow descendants' (CSS 2.1 §8.3.1).
    let root_margin_top = block::effective_top_margin(&ctx, root, viewport.width).max(0.0);

    let constraints = LayoutConstraints {
        x: 0.0,
        y: root_margin_top,
        available_width: viewport.width.max(1.0),
        available_height: if root_has_definite_h {
            Some(viewport.height.max(1.0))
        } else {
            None
        },
    };

    let out = if styles.box_style(root).position == css::Position::Absolute {
        let cb = [0.0, 0.0, viewport.width.max(1.0), viewport.height.max(1.0)];
        fc::layout_abspos_child(&mut ctx, root, cb, (0.0, 0.0));
        let r = ctx.arena.rect_of(root);
        LayoutOutput {
            border_box: r,
            margin_top: root_margin_top,
            margin_bottom: BoxEdges::resolve(styles.box_style(root), viewport.width)
                .margin_bottom
                .max(0.0),
        }
    } else {
        dispatch_layout(&mut ctx, root, constraints)
    };
    let mut max_bottom = (out.border_box[1] + out.border_box[3] + out.margin_bottom)
        .max(viewport.height);
    for r in &ctx.arena.rects {
        if r[2] > 0.0 || r[3] > 0.0 {
            max_bottom = max_bottom.max(r[1] + r[3]);
        }
    }
    ctx.arena.content_height = max_bottom;
    ctx.arena
}

fn find_layout_root_and_bg(dom: &DomArena, styles: &StyleTable) -> (Option<NodeId>, Color, bool) {
    let Some(doc) = dom.root() else {
        return (None, Color::WHITE, true);
    };

    let mut html_node = None;
    let mut body_node = None;

    for id in dom.descendants(doc) {
        if dom.kind(id) == NodeKind::Element {
            match dom.tag(id) {
                TagId::Html if html_node.is_none() => html_node = Some(id),
                TagId::Body if body_node.is_none() => {
                    body_node = Some(id);
                    break;
                }
                _ => {}
            }
        }
    }

    let html_bg = html_node
        .map(|id| styles.box_style(id).background_color)
        .filter(|c| !c.is_transparent());
    let body_bg = body_node
        .map(|id| styles.box_style(id).background_color)
        .filter(|c| !c.is_transparent());

    // CSS 2.1 §14.2: `html`'s background paints the canvas when non-transparent;
    // only fall back to `body`'s background when `html` is transparent.
    let page_bg = html_bg.or(body_bg).unwrap_or(Color::WHITE);
    // Per CSS 2.1 §10.5, `body { height: 100% }` only resolves to a definite height when `html`
    // itself has a non-auto height (e.g. `html { height: 100% }`).
    let root_has_definite_h = match (html_node, body_node) {
        (Some(h), Some(_)) => !styles.box_style(h).height.is_auto(),
        _ => true,
    };
    let root = body_node.or(html_node).or(Some(doc));
    (root, page_bg, root_has_definite_h)
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_arena::DomArena;
    use css::{InteractionState, Viewport, compute_styles_from_css};

    fn test_fonts() -> &'static FontSet {
        FontSet::global()
    }

    #[test]
    fn block_centering_margin_auto_and_box_sizing() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let card = dom.push_element(body, "div", &[("class", "card")]);
        dom.push_text(card, "Centered box");
        let sibling = dom.push_element(body, "div", &[("class", "sib")]);
        dom.push_text(sibling, "Second box");
        dom.finalize_tree();

        let css = r#"
            body { margin: 0; padding: 0; }
            .card {
                width: 600px;
                padding: 20px;
                box-sizing: border-box;
                margin: 20px auto 30px auto;
            }
            .sib {
                width: 600px;
                margin-top: 15px;
            }
        "#;
        let vp = Viewport {
            width: 1000.0,
            height: 800.0,
        };
        let styles = compute_styles_from_css(&dom, &[css], vp, InteractionState::default());
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let card_rect = layout.rect_of(card);
        // 1000px viewport, 600px border-box -> x = 200px, w = 600px.
        assert!(
            (card_rect[0] - 200.0).abs() < 1.0,
            "expected centered x=200, got {}",
            card_rect[0]
        );
        assert!(
            (card_rect[2] - 600.0).abs() < 1.0,
            "expected border-box w=600, got {}",
            card_rect[2]
        );

        // Vertical margin collapsing: card margin-bottom=30 collapses with sib margin-top=15 -> 30.
        let sib_rect = layout.rect_of(sibling);
        let gap = sib_rect[1] - (card_rect[1] + card_rect[3]);
        assert!(
            (gap - 30.0).abs() < 1.0,
            "expected collapsed margin gap 30px, got {gap}"
        );
    }

    #[test]
    fn inline_word_wrapping_with_real_font_metrics() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let p = dom.push_element(body, "p", &[]);
        dom.push_text(
            p,
            "The quick brown fox jumps over the lazy dog and keeps running across multiple wrapped lines.",
        );
        dom.finalize_tree();

        let css = "body { margin: 0; } p { width: 180px; font-size: 16px; line-height: 20px; }";
        let vp = Viewport {
            width: 800.0,
            height: 600.0,
        };
        let styles = compute_styles_from_css(&dom, &[css], vp, InteractionState::default());
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let text_cmds: Vec<_> = layout
            .display_list
            .iter()
            .filter(|c| matches!(c, DrawCmd::DrawText { .. }))
            .collect();
        assert!(
            text_cmds.len() >= 3,
            "expected text to wrap onto >=3 lines, got {} DrawText cmds",
            text_cmds.len()
        );
        let p_rect = layout.rect_of(p);
        assert!(
            p_rect[3] >= 60.0,
            "expected wrapped paragraph height >= 60px, got {}",
            p_rect[3]
        );
    }

    #[test]
    fn preformatted_whitespace_tabs_and_newlines() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let pre = dom.push_element(body, "pre", &[]);
        dom.push_text(pre, "a\tb\n  indented\nline3");
        dom.finalize_tree();

        let vp = Viewport {
            width: 800.0,
            height: 600.0,
        };
        let styles = compute_styles_from_css(&dom, &[], vp, InteractionState::default());
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let lines: Vec<&str> = layout
            .display_list
            .iter()
            .filter_map(|c| match c {
                DrawCmd::DrawText { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(lines.len(), 3, "expected 3 pre lines, got {lines:?}");
        // 'a' at col 0, '\t' expands to 7 spaces to reach col 8, then 'b'.
        assert_eq!(lines[0], "a       b");
        assert_eq!(lines[1], "  indented");
        assert_eq!(lines[2], "line3");
    }

    #[test]
    fn list_markers_ul_and_ol() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let ul = dom.push_element(body, "ul", &[]);
        let li1 = dom.push_element(ul, "li", &[]);
        dom.push_text(li1, "Alpha");
        let ol = dom.push_element(body, "ol", &[]);
        let oli1 = dom.push_element(ol, "li", &[]);
        dom.push_text(oli1, "First");
        let oli2 = dom.push_element(ol, "li", &[]);
        dom.push_text(oli2, "Second");
        dom.finalize_tree();

        let vp = Viewport::default();
        let styles = compute_styles_from_css(&dom, &[], vp, InteractionState::default());
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let texts: Vec<&str> = layout
            .display_list
            .iter()
            .filter_map(|c| match c {
                DrawCmd::DrawText { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(texts.contains(&"\u{2022}"), "missing bullet marker in {texts:?}");
        assert!(texts.contains(&"1."), "missing '1.' marker in {texts:?}");
        assert!(texts.contains(&"2."), "missing '2.' marker in {texts:?}");
    }

    #[test]
    fn table_column_layout_colspan_and_centering() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let table = dom.push_element(
            body,
            "table",
            &[("width", "600"), ("align", "center"), ("cellspacing", "0"), ("cellpadding", "4")],
        );
        let tr1 = dom.push_element(table, "tr", &[]);
        let td_span = dom.push_element(tr1, "td", &[("colspan", "2")]);
        dom.push_text(td_span, "Header Banner");
        let tr2 = dom.push_element(table, "tr", &[]);
        let td_l = dom.push_element(tr2, "td", &[]);
        dom.push_text(td_l, "1.");
        let td_r = dom.push_element(tr2, "td", &[]);
        dom.push_text(td_r, "Hacker News Story Title");
        dom.finalize_tree();

        let css = "body { margin: 0; }";
        let vp = Viewport {
            width: 1000.0,
            height: 800.0,
        };
        let styles = compute_styles_from_css(&dom, &[css], vp, InteractionState::default());
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let t_rect = layout.rect_of(table);
        assert!(
            (t_rect[0] - 200.0).abs() < 2.0,
            "expected centered table at x=200, got {}",
            t_rect[0]
        );
        assert!(
            (t_rect[2] - 600.0).abs() < 2.0,
            "expected table width 600, got {}",
            t_rect[2]
        );

        let span_rect = layout.rect_of(td_span);
        let l_rect = layout.rect_of(td_l);
        let r_rect = layout.rect_of(td_r);
        assert!(
            (span_rect[2] - (l_rect[2] + r_rect[2])).abs() < 2.0,
            "colspan=2 width {} should equal col0 {} + col1 {}",
            span_rect[2],
            l_rect[2],
            r_rect[2]
        );
        assert!(r_rect[0] >= l_rect[0] + l_rect[2] - 0.5);
        assert!(r_rect[2] > l_rect[2], "wider content column should get more width");
    }

    #[test]
    fn hit_testing_links_and_form_controls() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let p = dom.push_element(body, "p", &[]);
        let a = dom.push_element(p, "a", &[("href", "https://laindex.net/")]);
        dom.push_text(a, "Visit Laindex");
        let form = dom.push_element(body, "form", &[]);
        let input = dom.push_element(form, "input", &[("type", "search"), ("placeholder", "Search...")]);
        let btn = dom.push_element(form, "input", &[("type", "submit"), ("value", "Go")]);
        dom.finalize_tree();

        let css = "body { margin: 10px; }";
        let vp = Viewport::default();
        let styles = compute_styles_from_css(&dom, &[css], vp, InteractionState::default());
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let a_rect = layout.rect_of(a);
        let hit_a = layout
            .hit_test(&dom, a_rect[0] + 5.0, a_rect[1] + 5.0)
            .expect("should hit link");
        assert_eq!(hit_a.link_node, Some(a));
        assert_eq!(hit_a.link_href.as_deref(), Some("https://laindex.net/"));
        assert!(matches!(hit_a.kind, HitKind::Link { .. }));

        let inp_rect = layout.rect_of(input);
        let hit_inp = layout
            .hit_test(&dom, inp_rect[0] + 5.0, inp_rect[1] + 5.0)
            .expect("should hit input");
        assert_eq!(hit_inp.control_node, Some(input));
        assert_eq!(hit_inp.kind, HitKind::TextInput { node_id: input });

        let btn_rect = layout.rect_of(btn);
        let hit_btn = layout
            .hit_test(&dom, btn_rect[0] + 5.0, btn_rect[1] + 5.0)
            .expect("should hit submit button");
        assert_eq!(hit_btn.control_node, Some(btn));
        assert_eq!(hit_btn.kind, HitKind::SubmitButton { node_id: btn });
    }

    #[test]
    fn regression_content_height_opacity_zero_and_center_table() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let cb = dom.push_element(body, "input", &[("type", "checkbox"), ("class", "hidden-cb")]);
        let center = dom.push_element(body, "center", &[]);
        let table = dom.push_element(center, "table", &[("width", "50%")]);
        let tr = dom.push_element(table, "tr", &[]);
        let td = dom.push_element(tr, "td", &[]);
        dom.push_text(td, "Centered Table");
        let tall = dom.push_element(body, "div", &[("class", "tall")]);
        dom.push_text(tall, "Tall content");
        dom.finalize_tree();

        let css = r#"
            html, body { height: 100%; margin: 0; }
            .hidden-cb { opacity: 0; width: 100%; }
            .tall { height: 1500px; }
        "#;
        let vp = Viewport {
            width: 1000.0,
            height: 600.0,
        };
        let styles = compute_styles_from_css(&dom, &[css], vp, InteractionState::default());
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        // 1. content_height reflects full tall child, not clamped by body { height: 100% }.
        assert!(
            layout.content_height >= 1500.0,
            "expected content_height >= 1500, got {}",
            layout.content_height
        );

        // 2. opacity: 0 checkbox emits no BorderRect / FillRect.
        let cb_rect = layout.rect_of(cb);
        let has_cb_border = layout.display_list.iter().any(|cmd| {
            matches!(cmd, DrawCmd::BorderRect { rect, .. } if (rect[0] - cb_rect[0]).abs() < 0.5 && (rect[2] - cb_rect[2]).abs() < 0.5)
        });
        assert!(!has_cb_border, "opacity: 0 checkbox must not draw a border box");

        // 3. <center><table width="50%"> is horizontally centered at x=250 in 1000px viewport.
        let t_rect = layout.rect_of(table);
        assert!(
            (t_rect[0] - 250.0).abs() < 2.0,
            "expected <center><table> at x=250, got {}",
            t_rect[0]
        );
    }

    #[test]
    fn flex_row_grow_shrink_basis_and_gap() {
        use css::style::{FlexDirection, FlexStyle};
        use css::{CompactLength, Display};

        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let row = dom.push_element(body, "div", &[]);
        let a = dom.push_element(row, "div", &[]);
        dom.push_text(a, "A");
        let b = dom.push_element(row, "div", &[]);
        dom.push_text(b, "B");
        let c = dom.push_element(row, "div", &[]);
        dom.push_text(c, "C");
        dom.finalize_tree();

        let vp = Viewport {
            width: 600.0,
            height: 400.0,
        };
        let mut styles = compute_styles_from_css(&dom, &["body { margin: 0; }"], vp, InteractionState::default());

        // Row container: 520px wide, 10px column-gap (2 gaps = 20px, leaving 500px for items).
        styles.box_style_mut(row).display = Display::Flex;
        styles.box_style_mut(row).width = CompactLength::px(520.0);
        styles.set_flex_style(
            row,
            FlexStyle {
                direction: FlexDirection::Row,
                column_gap: CompactLength::px(10.0),
                ..FlexStyle::default()
            },
        );
        // a: basis 100px, grow 0 -> 100px
        // b: basis 0px, grow 1 -> 100px
        // c: basis 0px, grow 3 -> 300px
        styles.set_flex_style(
            a,
            FlexStyle {
                flex_basis: CompactLength::px(100.0),
                flex_grow: 0.0,
                ..FlexStyle::default()
            },
        );
        styles.set_flex_style(
            b,
            FlexStyle {
                flex_basis: CompactLength::ZERO,
                flex_grow: 1.0,
                ..FlexStyle::default()
            },
        );
        styles.set_flex_style(
            c,
            FlexStyle {
                flex_basis: CompactLength::ZERO,
                flex_grow: 3.0,
                ..FlexStyle::default()
            },
        );

        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
        let ra = layout.rect_of(a);
        let rb = layout.rect_of(b);
        let rc = layout.rect_of(c);

        assert!((ra[0] - 0.0).abs() < 1.0 && (ra[2] - 100.0).abs() < 1.0, "ra={ra:?}");
        assert!((rb[0] - 110.0).abs() < 1.0 && (rb[2] - 100.0).abs() < 1.0, "rb={rb:?}");
        assert!((rc[0] - 220.0).abs() < 1.0 && (rc[2] - 300.0).abs() < 1.0, "rc={rc:?}");

        // Now test flex-shrink: 2 items with basis 300px each in a 300px container (shrink 1 vs 2).
        styles.box_style_mut(row).width = CompactLength::px(300.0);
        styles.set_flex_style(row, FlexStyle::default());
        styles.box_style_mut(c).display = Display::None;
        styles.set_flex_style(
            a,
            FlexStyle {
                flex_basis: CompactLength::px(300.0),
                flex_shrink: 1.0,
                ..FlexStyle::default()
            },
        );
        styles.set_flex_style(
            b,
            FlexStyle {
                flex_basis: CompactLength::px(300.0),
                flex_shrink: 2.0,
                ..FlexStyle::default()
            },
        );
        let layout2 = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
        let ra2 = layout2.rect_of(a);
        let rb2 = layout2.rect_of(b);
        // Overflow = 300px; a shrinks 100 -> 200px, b shrinks 200 -> 100px.
        assert!((ra2[2] - 200.0).abs() < 1.0, "ra2={ra2:?}");
        assert!((rb2[2] - 100.0).abs() < 1.0, "rb2={rb2:?}");
        assert!((rb2[0] - 200.0).abs() < 1.0, "rb2={rb2:?}");
    }

    #[test]
    fn flex_wrap_justify_content_and_align_items() {
        use css::style::{AlignItems, FlexDirection, FlexStyle, FlexWrap, JustifyContent};
        use css::{CompactLength, Display};

        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let flex = dom.push_element(body, "div", &[]);
        let i1 = dom.push_element(flex, "div", &[]);
        let i2 = dom.push_element(flex, "div", &[]);
        let i3 = dom.push_element(flex, "div", &[]);
        dom.finalize_tree();

        let vp = Viewport {
            width: 500.0,
            height: 400.0,
        };
        let mut styles = compute_styles_from_css(&dom, &["body { margin: 0; }"], vp, InteractionState::default());

        // Container 300px wide, wrap, space-between, align-items: center, row-gap 10px.
        styles.box_style_mut(flex).display = Display::Flex;
        styles.box_style_mut(flex).width = CompactLength::px(300.0);
        styles.set_flex_style(
            flex,
            FlexStyle {
                direction: FlexDirection::Row,
                wrap: FlexWrap::Wrap,
                justify_content: JustifyContent::SpaceBetween,
                align_items: AlignItems::Center,
                row_gap: CompactLength::px(10.0),
                ..FlexStyle::default()
            },
        );
        // i1 (100x20) + i2 (100x60) fit on line 1 (200 <= 300); i3 (150x30) wraps to line 2.
        for (node, w, h) in [(i1, 100.0, 20.0), (i2, 100.0, 60.0), (i3, 150.0, 30.0)] {
            styles.box_style_mut(node).width = CompactLength::px(w);
            styles.box_style_mut(node).height = CompactLength::px(h);
        }

        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
        let r1 = layout.rect_of(i1);
        let r2 = layout.rect_of(i2);
        let r3 = layout.rect_of(i3);

        // SpaceBetween on line 1: i1 at x=0, i2 at x=200.
        assert!((r1[0] - 0.0).abs() < 1.0, "r1={r1:?}");
        assert!((r2[0] - 200.0).abs() < 1.0, "r2={r2:?}");
        // AlignItems::Center on line 1 (height 60): i1 (h=20) centered at y=20.
        assert!((r1[1] - 20.0).abs() < 1.0, "r1={r1:?}");
        assert!((r2[1] - 0.0).abs() < 1.0, "r2={r2:?}");
        // Line 2 starts at y = 60 + 10 (row_gap) = 70.
        assert!((r3[1] - 70.0).abs() < 1.0, "r3={r3:?}");
    }

    #[test]
    fn flex_column_direction_and_gap() {
        use css::style::{AlignItems, FlexDirection, FlexStyle, JustifyContent};
        use css::{CompactLength, Display};

        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let col = dom.push_element(body, "div", &[]);
        let a = dom.push_element(col, "div", &[]);
        let b = dom.push_element(col, "div", &[]);
        dom.finalize_tree();

        let vp = Viewport {
            width: 400.0,
            height: 400.0,
        };
        let mut styles = compute_styles_from_css(&dom, &["body { margin: 0; }"], vp, InteractionState::default());
        styles.box_style_mut(col).display = Display::Flex;
        styles.box_style_mut(col).width = CompactLength::px(200.0);
        styles.box_style_mut(col).height = CompactLength::px(200.0);
        styles.set_flex_style(
            col,
            FlexStyle {
                direction: FlexDirection::Column,
                justify_content: JustifyContent::Center,
                align_items: AlignItems::Center,
                row_gap: CompactLength::px(20.0),
                ..FlexStyle::default()
            },
        );
        for node in [a, b] {
            styles.box_style_mut(node).width = CompactLength::px(80.0);
            styles.box_style_mut(node).height = CompactLength::px(40.0);
        }

        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
        let ra = layout.rect_of(a);
        let rb = layout.rect_of(b);
        // Total items height = 40 + 20 + 40 = 100 in 200px container -> centered at y=50 and y=110.
        // Cross centered: 80px in 200px -> x=60.
        assert!((ra[0] - 60.0).abs() < 1.0 && (ra[1] - 50.0).abs() < 1.0, "ra={ra:?}");
        assert!((rb[0] - 60.0).abs() < 1.0 && (rb[1] - 110.0).abs() < 1.0, "rb={rb:?}");
    }

    #[test]
    fn position_absolute_inset_and_sr_only_clipping() {
        use css::style::InsetStyle;
        use css::{BoxStyle, CompactLength, Overflow, Position};

        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let rel = dom.push_element(body, "div", &[]);
        let flow1 = dom.push_element(rel, "div", &[]);
        dom.push_text(flow1, "Visible line");
        let abs = dom.push_element(rel, "div", &[]);
        dom.push_text(abs, "Badge");
        let sr = dom.push_element(rel, "span", &[]);
        dom.push_text(sr, "Screen reader only hidden label");
        let flow2 = dom.push_element(rel, "div", &[]);
        dom.push_text(flow2, "Second visible line");
        dom.finalize_tree();

        let vp = Viewport {
            width: 800.0,
            height: 600.0,
        };
        let mut styles = compute_styles_from_css(&dom, &["body { margin: 0; }"], vp, InteractionState::default());

        // Containing block: position: relative at (0,0), 400x200.
        styles.box_style_mut(rel).position = Position::Relative;
        styles.box_style_mut(rel).width = CompactLength::px(400.0);
        styles.box_style_mut(rel).height = CompactLength::px(200.0);

        styles.box_style_mut(flow1).height = CompactLength::px(30.0);
        styles.box_style_mut(flow2).height = CompactLength::px(30.0);

        // Out-of-flow abspos badge at right: 10px, bottom: 15px, 80x25.
        styles.box_style_mut(abs).position = Position::Absolute;
        styles.box_style_mut(abs).width = CompactLength::px(80.0);
        styles.box_style_mut(abs).height = CompactLength::px(25.0);
        let mut abs_inset = InsetStyle::default();
        abs_inset.offsets[BoxStyle::RIGHT] = CompactLength::px(10.0);
        abs_inset.offsets[BoxStyle::BOTTOM] = CompactLength::px(15.0);
        styles.set_inset_style(abs, abs_inset);

        // Visually-hidden sr-only control: position: absolute, 1px x 1px, overflow: hidden, clip.
        styles.box_style_mut(sr).position = Position::Absolute;
        styles.box_style_mut(sr).width = CompactLength::px(1.0);
        styles.box_style_mut(sr).height = CompactLength::px(1.0);
        styles.box_style_mut(sr).overflow = Overflow::Hidden;
        styles.box_style_mut(sr).set_clipped_sr_only(true);

        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
        let rf1 = layout.rect_of(flow1);
        let rf2 = layout.rect_of(flow2);
        let rabs = layout.rect_of(abs);
        let rsr = layout.rect_of(sr);

        // Out-of-flow abs and sr must NOT push flow2 down: flow2 sits right below flow1 at y=30.
        assert!((rf1[1] - 0.0).abs() < 1.0, "rf1={rf1:?}");
        assert!((rf2[1] - 30.0).abs() < 1.0, "rf2={rf2:?}");

        // Abspos box at right=10, bottom=15 inside 400x200 -> x=310, y=160.
        assert!((rabs[0] - 310.0).abs() < 1.0, "rabs={rabs:?}");
        assert!((rabs[1] - 160.0).abs() < 1.0, "rabs={rabs:?}");

        // sr-only collapsed to 0x0 and emits NO DrawText for its hidden label.
        assert_eq!(rsr[2], 0.0, "sr-only width should be 0, got {rsr:?}");
        assert_eq!(rsr[3], 0.0, "sr-only height should be 0, got {rsr:?}");
        let painted_sr = layout.display_list.iter().any(|cmd| {
            matches!(cmd, DrawCmd::DrawText { text, .. } if text.contains("Screen"))
        });
        assert!(!painted_sr, "sr-only clipped text must not be painted");
    }

    #[test]
    fn css_end_to_end_flex_abspos_inset_and_clip_sr_only() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let nav = dom.push_element(body, "div", &[("class", "nav")]);
        let brand = dom.push_element(nav, "div", &[("class", "brand")]);
        dom.push_text(brand, "Brand");
        let spacer = dom.push_element(nav, "div", &[("class", "spacer")]);
        let cta = dom.push_element(nav, "div", &[("class", "cta")]);
        dom.push_text(cta, "Go");
        let sr = dom.push_element(nav, "span", &[("class", "sr-only")]);
        dom.push_text(sr, "Skip to content");
        let badge = dom.push_element(nav, "div", &[("class", "badge")]);
        dom.push_text(badge, "NEW");
        dom.finalize_tree();

        let css = r#"
            body { margin: 0; }
            .nav {
                position: relative;
                display: flex;
                flex-flow: row nowrap;
                align-items: center;
                gap: 10px;
                width: 500px;
                height: 60px;
            }
            .brand { width: 100px; height: 20px; }
            .spacer { flex: 1; height: 20px; }
            .cta { width: 80px; height: 20px; }
            .sr-only {
                position: absolute;
                width: 1px;
                height: 1px;
                overflow: hidden;
                clip: rect(0, 0, 0, 0);
            }
            .badge {
                position: absolute;
                inset: 5px 10px auto auto;
                width: 40px;
                height: 20px;
            }
        "#;
        let vp = Viewport {
            width: 800.0,
            height: 600.0,
        };
        let styles = compute_styles_from_css(&dom, &[css], vp, InteractionState::default());
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let r_brand = layout.rect_of(brand);
        let r_spacer = layout.rect_of(spacer);
        let r_cta = layout.rect_of(cta);
        let r_badge = layout.rect_of(badge);
        let r_sr = layout.rect_of(sr);

        // 500px nav - 100px brand - 80px cta - 2*10px gap = 300px spacer.
        assert!((r_brand[0] - 0.0).abs() < 1.0 && (r_brand[2] - 100.0).abs() < 1.0, "r_brand={r_brand:?}");
        assert!((r_spacer[0] - 110.0).abs() < 1.0 && (r_spacer[2] - 300.0).abs() < 1.0, "r_spacer={r_spacer:?}");
        assert!((r_cta[0] - 420.0).abs() < 1.0 && (r_cta[2] - 80.0).abs() < 1.0, "r_cta={r_cta:?}");
        // align-items: center on 60px nav -> 20px items centered at y=20.
        assert!((r_brand[1] - 20.0).abs() < 1.0, "r_brand={r_brand:?}");

        // badge: inset: 5px 10px auto auto -> top=5, right=10 in 500x60 -> x=450, y=5.
        assert!((r_badge[0] - 450.0).abs() < 1.0 && (r_badge[1] - 5.0).abs() < 1.0, "r_badge={r_badge:?}");

        // sr-only: collapsed to 0x0 and never painted.
        assert_eq!(r_sr[2], 0.0);
        assert_eq!(r_sr[3], 0.0);
        let painted_sr = layout.display_list.iter().any(|cmd| {
            matches!(cmd, DrawCmd::DrawText { text, .. } if text.contains("Skip"))
        });
        assert!(!painted_sr, "CSS clip: rect(0,0,0,0) sr-only text must not paint");
    }

    #[test]
    fn hit_testing_links_inside_pre_element() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let pre = dom.push_element(body, "pre", &[]);
        dom.push_text(pre, "Header line\n");
        let link = dom.push_element(pre, "a", &[("href", "/games/")]);
        let link_text = dom.push_text(link, "games/");
        dom.push_text(pre, "   Games\n");
        dom.finalize_tree();

        let vp = Viewport {
            width: 800.0,
            height: 600.0,
        };
        let styles = compute_styles_from_css(&dom, &[], vp, InteractionState::default());
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let r = layout.rect_of(link_text);
        assert!(r[2] > 0.0 && r[3] > 0.0, "link text rect should be non-empty: {r:?}");
        let hit = layout
            .hit_test(&dom, r[0] + r[2] * 0.5, r[1] + r[3] * 0.5)
            .expect("should hit link inside <pre>");
        assert_eq!(hit.link_href.as_deref(), Some("/games/"));
        assert!(matches!(hit.kind, HitKind::Link { .. }));
    }

    #[test]
    fn flex_auto_margin_pushes_item_to_far_right() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let ul = dom.push_element(body, "ul", &[("class", "nav")]);
        let li1 = dom.push_element(ul, "li", &[]);
        dom.push_text(li1, "Active");
        let li2 = dom.push_element(ul, "li", &[("class", "push-right")]);
        dom.push_text(li2, "Login");
        dom.finalize_tree();

        let css = r#"
            body { margin: 0; }
            .nav { display: flex; width: 600px; padding: 0; margin: 0; list-style: none; }
            .nav li { width: 80px; }
            .push-right { margin-left: auto; }
        "#;
        let vp = Viewport {
            width: 800.0,
            height: 600.0,
        };
        let styles = compute_styles_from_css(&dom, &[css], vp, InteractionState::default());
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let r1 = layout.rect_of(li1);
        let r2 = layout.rect_of(li2);
        assert!((r1[0] - 0.0).abs() < 1.0, "first item should stay at x=0, got {r1:?}");
        assert!(
            (r2[0] - 520.0).abs() < 1.0,
            "margin-left: auto item should be pushed to x=520, got {r2:?}"
        );
    }

    #[test]
    fn input_placeholder_inside_flex_and_transparent_empty_button() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let row = dom.push_element(body, "div", &[("class", "row")]);
        let input = dom.push_element(
            row,
            "input",
            &[("type", "search"), ("placeholder", "Search Wikipedia")],
        );
        let btn_trans = dom.push_element(body, "button", &[("class", "nav-btn")]);
        dom.push_text(btn_trans, "Products");
        let btn_empty = dom.push_element(body, "button", &[("class", "icon-btn")]);
        dom.finalize_tree();

        let css = r#"
            body { margin: 0; }
            .row { display: flex; width: 400px; }
            .nav-btn { background-color: transparent; border: none; color: #ffffff; }
            .icon-btn { background-color: transparent; border: none; width: 24px; height: 24px; }
        "#;
        let vp = Viewport {
            width: 800.0,
            height: 600.0,
        };
        let styles = compute_styles_from_css(&dom, &[css], vp, InteractionState::default());
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        // 1. Flex child `<input placeholder="Search Wikipedia">` renders placeholder text.
        let r_inp = layout.rect_of(input);
        assert!(r_inp[2] > 20.0 && r_inp[3] >= 20.0, "input rect={r_inp:?}");
        let has_placeholder = layout.display_list.iter().any(|cmd| {
            matches!(cmd, DrawCmd::DrawText { text, .. } if text == "Search Wikipedia")
        });
        assert!(has_placeholder, "flex-child input must paint its placeholder text");

        // 2. Transparent, borderless `<button>` emits neither FillRect nor BorderRect for its box.
        let r_trans = layout.rect_of(btn_trans);
        let has_trans_fill = layout.display_list.iter().any(|cmd| {
            matches!(cmd, DrawCmd::FillRect { rect, .. } if (rect[0] - r_trans[0]).abs() < 0.5 && (rect[1] - r_trans[1]).abs() < 0.5)
        });
        assert!(!has_trans_fill, "transparent button must not paint opaque FillRect");

        // 3. Icon-only empty `<button>` does NOT inject fake "Button" text.
        let _ = btn_empty;
        let has_fake_label = layout.display_list.iter().any(|cmd| {
            matches!(cmd, DrawCmd::DrawText { text, .. } if text == "Button")
        });
        assert!(!has_fake_label, "empty <button> must not paint literal 'Button'");
    }

    #[test]
    fn float_protrudes_across_non_bfc_sibling_sections() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let sec0 = dom.push_element(body, "section", &[]);
        let infobox = dom.push_element(sec0, "div", &[("class", "infobox")]);
        dom.push_text(infobox, "Infobox");
        let lead = dom.push_element(sec0, "p", &[]);
        dom.push_text(lead, "Short lead paragraph.");
        let sec1 = dom.push_element(body, "section", &[]);
        let plot_h = dom.push_element(sec1, "h2", &[]);
        dom.push_text(plot_h, "Plot");
        dom.finalize_tree();

        let css = r#"
            body { margin: 0; width: 800px; }
            .infobox { float: right; width: 250px; height: 400px; }
            p, h2 { margin: 0; }
        "#;
        let vp = Viewport {
            width: 800.0,
            height: 900.0,
        };
        let styles = compute_styles_from_css(&dom, &[css], vp, InteractionState::default());
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let r_info = layout.rect_of(infobox);
        let r_plot = layout.rect_of(plot_h);
        // Plot heading should start well above the bottom of the 400px infobox, and be narrowed beside it.
        assert!(
            r_plot[1] < 100.0,
            "Plot heading should flow beside infobox, not clear below 400px: r_plot={r_plot:?}, r_info={r_info:?}"
        );
        // CSS 2.1 §9.5: a non-BFC block keeps its full width; only its line boxes are shortened.
        // The heading text must therefore not paint under the float.
        let plot_text_right = layout
            .display_list
            .iter()
            .find_map(|cmd| match cmd {
                DrawCmd::DrawText { text, x, width, .. } if text == "Plot" => Some(x + width),
                _ => None,
            })
            .expect("Plot heading text is painted");
        assert!(
            plot_text_right <= r_info[0],
            "Plot heading text should not overlap right-floated infobox: right={plot_text_right}, r_info={r_info:?}"
        );
    }

    #[test]
    fn body_percent_height_ignored_when_html_height_auto() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let wrapper = dom.push_element(body, "div", &[("id", "lite_wrapper")]);
        dom.push_text(wrapper, "DuckDuckGo");
        dom.finalize_tree();

        let css = r#"
            body { height: 100%; margin: 0; }
            #lite_wrapper { position: relative; top: 25%; }
        "#;
        let vp = Viewport {
            width: 1280.0,
            height: 900.0,
        };
        let styles = compute_styles_from_css(&dom, &[css], vp, InteractionState::default());
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let r_wrap = layout.rect_of(wrapper);
        assert!(
            r_wrap[1] < 10.0,
            "top: 25% inside body{{height:100%}} with html{{height:auto}} should stay near y=0, got {r_wrap:?}"
        );
    }

    #[test]
    fn table_centering_hnmain_ancestor_center_and_align_attr() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);

        // Case 1: HN `<center><table id="hnmain" width="85%">`
        let center1 = dom.push_element(body, "center", &[]);
        let hnmain = dom.push_element(center1, "table", &[("id", "hnmain"), ("width", "85%")]);
        let tr1 = dom.push_element(hnmain, "tr", &[]);
        let td1 = dom.push_element(tr1, "td", &[]);
        dom.push_text(td1, "Hacker News");

        // Case 2: Nested `<center><div><table width="50%">` (ancestor <center>, not direct parent)
        let center2 = dom.push_element(body, "center", &[]);
        let wrap = dom.push_element(center2, "div", &[]);
        let nested_tbl = dom.push_element(wrap, "table", &[("width", "50%")]);
        let tr2 = dom.push_element(nested_tbl, "tr", &[]);
        let td2 = dom.push_element(tr2, "td", &[]);
        dom.push_text(td2, "Nested");

        // Case 3: `<table align="center" width="60%">` without `<center>`
        let align_tbl = dom.push_element(body, "table", &[("align", "center"), ("width", "60%")]);
        let tr3 = dom.push_element(align_tbl, "tr", &[]);
        let td3 = dom.push_element(tr3, "td", &[]);
        dom.push_text(td3, "Aligned");

        dom.finalize_tree();

        let css = "#hnmain { min-width: 796px; }";
        let vp = Viewport {
            width: 1280.0,
            height: 900.0,
        };
        let styles = compute_styles_from_css(&dom, &[css], vp, InteractionState::default());
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        // body has UA margin: 8px -> available width = 1264px.
        // 85% of 1264 = 1074.4 -> remaining = 189.6 -> x = 8 + 94.8 = 102.8px.
        let r_hn = layout.rect_of(hnmain);
        assert!(
            (r_hn[0] - 102.8).abs() < 2.0,
            "expected #hnmain centered at x≈102.8, got {r_hn:?}"
        );

        // 50% of 1264 = 632 -> remaining = 632 -> x = 8 + 316 = 324px.
        let r_nested = layout.rect_of(nested_tbl);
        assert!(
            (r_nested[0] - 324.0).abs() < 2.0,
            "expected ancestor <center> table centered at x≈324, got {r_nested:?}"
        );

        // 60% of 1264 = 758.4 -> remaining = 505.6 -> x = 8 + 252.8 = 260.8px.
        let r_align = layout.rect_of(align_tbl);
        assert!(
            (r_align[0] - 260.8).abs() < 2.0,
            "expected align=center table centered at x≈260.8, got {r_align:?}"
        );
    }

    #[test]
    fn github_code_button_grid_content_horizontally_laid_out_and_vertically_centered() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let bar = dom.push_element(body, "div", &[("class", "bar")]);
        let btn = dom.push_element(bar, "button", &[("class", "prc-btn")]);
        let content = dom.push_element(btn, "span", &[("class", "prc-content")]);
        let lead = dom.push_element(content, "span", &[("class", "prc-visual")]);
        dom.push_element(lead, "svg", &[("width", "16"), ("height", "16")]);
        let label = dom.push_element(content, "span", &[("class", "prc-label")]);
        dom.push_text(label, "Code");
        let trail = dom.push_element(content, "span", &[("class", "prc-visual")]);
        dom.push_element(trail, "svg", &[("width", "16"), ("height", "16")]);
        dom.finalize_tree();

        let css = r#"
            body { margin: 0; }
            .bar { display: flex; }
            .prc-btn {
                display: flex;
                align-items: center;
                height: 32px;
                padding: 0 12px;
                background-color: #1f883d;
                color: #ffffff;
                font-size: 14px;
            }
            .prc-content {
                display: grid;
                align-items: center;
                justify-content: center;
                flex: 1 0 auto;
            }
            .prc-visual { display: flex; }
            .prc-label { line-height: 20px; white-space: nowrap; }
        "#;
        let vp = Viewport {
            width: 800.0,
            height: 600.0,
        };
        let styles = compute_styles_from_css(&dom, &[css], vp, InteractionState::default());
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let r_btn = layout.rect_of(btn);
        assert!(
            (r_btn[3] - 32.0).abs() < 1.0,
            "expected button height 32px, got {r_btn:?}"
        );

        let code_cmd = layout.display_list.iter().find_map(|cmd| match cmd {
            DrawCmd::DrawText { y, baseline, text, .. } if text == "Code" => Some((*y, *baseline)),
            _ => None,
        });
        let (text_y, baseline) = code_cmd.expect("expected 'Code' DrawText command");
        // Button is [y=0..32]; text (line-height ~20px) should be centered around y≈6 and baseline≈20,
        // NOT pushed down below the 16px leading visual to y>=16 and clipped at y=32!
        assert!(
            text_y >= r_btn[1] + 2.0 && text_y <= r_btn[1] + 10.0,
            "expected 'Code' text vertically centered in 32px button, got text_y={text_y}, btn={r_btn:?}"
        );
        assert!(
            baseline < r_btn[1] + r_btn[3] - 4.0,
            "expected 'Code' baseline well above button bottom edge, got baseline={baseline}, btn={r_btn:?}"
        );
    }

    #[test]
    fn lobsters_tag_pill_vertical_alignment_and_1x1_overflow_hidden_clipping() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let details = dom.push_element(body, "div", &[("class", "details")]);
        let h2 = dom.push_element(details, "h2", &[("class", "link")]);
        dom.push_text(h2, "Knuth: Moratorium on Bug Reports");
        let tags = dom.push_element(details, "ul", &[("class", "tags")]);
        let tag_li = dom.push_element(tags, "li", &[]);
        let tag_a = dom.push_element(tag_li, "a", &[("class", "tag")]);
        dom.push_text(tag_a, "art");

        // Visually-hidden 1x1 overflow:hidden elements across block, pre, and table
        let sr_block = dom.push_element(body, "div", &[("class", "sr1x1")]);
        dom.push_text(sr_block, "HiddenBlockText");
        let sr_pre = dom.push_element(body, "pre", &[("class", "sr1x1")]);
        dom.push_text(sr_pre, "HiddenPreText");
        let sr_max = dom.push_element(body, "span", &[("class", "sr-max1x1")]);
        dom.push_text(sr_max, "HiddenMaxText");

        dom.finalize_tree();

        let css = r#"
            body { margin: 0; }
            .link { display: inline-block; margin: 0; font-size: 20px; line-height: 26px; vertical-align: middle; }
            .tags { display: inline-block; margin: 0; padding: 0; list-style: none; vertical-align: middle; }
            .tags li { display: inline-block; }
            a.tag { font-size: 11px; line-height: 14px; padding: 0 4px; background-color: #fffcd7; }
            .sr1x1 { width: 1px; height: 1px; overflow: hidden; }
            .sr-max1x1 { max-width: 1px; max-height: 1px; overflow: hidden; }
        "#;
        let vp = Viewport {
            width: 800.0,
            height: 600.0,
        };
        let styles = compute_styles_from_css(&dom, &[css], vp, InteractionState::default());
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let r_h2 = layout.rect_of(h2);
        let r_tags = layout.rect_of(tags);
        let h2_mid_y = r_h2[1] + r_h2[3] * 0.5;
        let tags_mid_y = r_tags[1] + r_tags[3] * 0.5;
        // `.tags` has `vertical-align: middle` and is shorter than `.link`, so it must be shifted down
        // to align with `.link`'s vertical center rather than sitting flush at y=0.
        assert!(
            r_tags[1] > r_h2[1] + 2.0,
            "expected tag pill shifted down from top edge: r_tags={r_tags:?}, r_h2={r_h2:?}"
        );
        assert!(
            (tags_mid_y - h2_mid_y).abs() < 2.0,
            "expected tag pill vertical center ({tags_mid_y}) aligned with title center ({h2_mid_y})"
        );

        // None of the 1x1 overflow:hidden sr-only texts may bleed into the display list.
        let leaked = layout.display_list.iter().any(|cmd| {
            matches!(
                cmd,
                DrawCmd::DrawText { text, .. }
                    if text.contains("HiddenBlockText")
                        || text.contains("HiddenPreText")
                        || text.contains("HiddenMaxText")
            )
        });
        assert!(!leaked, "1x1 overflow:hidden sr-only text must not paint");
    }

    #[test]
    fn python_org_meta_nav_floated_percent_width_horizontal_row() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let top_bar = dom.push_element(body, "div", &[("class", "top-bar")]);
        let nav = dom.push_element(top_bar, "nav", &[("class", "meta-navigation container")]);
        let ul = dom.push_element(nav, "ul", &[("class", "menu")]);
        let labels = ["Python", "PSF", "Docs", "PyPI", "Jobs", "Community"];
        let mut lis = Vec::new();
        for label in labels {
            let li = dom.push_element(ul, "li", &[]);
            let a = dom.push_element(li, "a", &[("href", "/")]);
            dom.push_text(a, label);
            lis.push(li);
        }
        let header = dom.push_element(body, "header", &[("class", "main-header")]);
        dom.push_text(header, "Header");
        dom.finalize_tree();

        let css = r#"
            * { box-sizing: border-box; }
            body { margin: 0; }
            .top-bar { background-color: #1e2933; }
            .container { max-width: 1200px; width: 100%; margin: 0 auto; padding: 0; }
            .meta-navigation ul { margin: 0; padding: 0; list-style: none; }
            .meta-navigation li {
                float: left;
                width: 16.6666667%;
                border-left: 1px solid #273643;
                border-right: 1px solid #11171d;
            }
            .top-bar a {
                display: block;
                padding: 8px 12px;
                line-height: 24px;
            }
        "#;
        let vp = Viewport {
            width: 1200.0,
            height: 800.0,
        };
        let styles = compute_styles_from_css(&dom, &[css], vp, InteractionState::default());
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let first_y = layout.rect_of(lis[0])[1];
        let mut prev_right = 0.0f32;
        for (i, &li) in lis.iter().enumerate() {
            let r = layout.rect_of(li);
            assert!(
                (r[1] - first_y).abs() < 1.0,
                "li[{i}] should sit on the same horizontal row as li[0]: r={r:?}, first_y={first_y}"
            );
            assert!(
                r[2] >= 180.0 && r[2] <= 210.0,
                "li[{i}] should be ~200px wide (16.67% of 1200), not double-resolved narrow column: r={r:?}"
            );
            assert!(
                r[0] >= prev_right - 1.0,
                "li[{i}] should be to the right of li[{}]: r={r:?}, prev_right={prev_right}",
                i.saturating_sub(1)
            );
            assert!(
                r[3] <= 60.0,
                "li[{i}] should be single-line height, not vertically wrapped letters: r={r:?}"
            );
            prev_right = r[0] + r[2];
        }

        let r_top = layout.rect_of(top_bar);
        let r_hdr = layout.rect_of(header);
        assert!(
            r_top[3] >= 35.0,
            "top-bar should expand to contain floated nav row: r_top={r_top:?}"
        );
        assert!(
            r_hdr[1] >= r_top[1] + r_top[3] - 1.0,
            "main-header should start below top-bar: r_hdr={r_hdr:?}, r_top={r_top:?}"
        );
    }

    #[test]
    fn sqlite_org_mainmenu_auto_width_floats_horizontal_row() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let menu = dom.push_element(body, "div", &[("class", "menu mainmenu")]);
        let ul = dom.push_element(menu, "ul", &[]);
        let left_labels = [
            "Home",
            "About",
            "Documentation",
            "Download",
            "License",
            "Support",
            "Purchase",
        ];
        let mut left_lis = Vec::new();
        for label in left_labels {
            let li = dom.push_element(ul, "li", &[]);
            let a = dom.push_element(li, "a", &[("href", "/")]);
            dom.push_text(a, label);
            left_lis.push(li);
        }
        let search_li = dom.push_element(ul, "li", &[("class", "search")]);
        let search_a = dom.push_element(search_li, "a", &[("href", "#")]);
        dom.push_text(search_a, "Search");
        dom.finalize_tree();

        let css = r#"
            body { margin: 0; }
            .menu ul { margin: 0; padding: 0; list-style: none; overflow: hidden; }
            .mainmenu ul { background-color: #044a64; border-radius: 8px; }
            .menu ul li a { display: block; color: white; padding: 6px 12px; }
            .mainmenu ul li { float: left; }
            .mainmenu ul li.search { float: right; }
        "#;
        let vp = Viewport {
            width: 1000.0,
            height: 600.0,
        };
        let styles = compute_styles_from_css(&dom, &[css], vp, InteractionState::default());
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let first_y = layout.rect_of(left_lis[0])[1];
        let mut prev_right = 0.0f32;
        for (i, &li) in left_lis.iter().enumerate() {
            let r = layout.rect_of(li);
            assert!(
                (r[1] - first_y).abs() < 1.0,
                "sqlite nav item[{i}] should sit horizontally on row 0: r={r:?}, first_y={first_y}"
            );
            assert!(
                r[0] >= prev_right - 0.5,
                "sqlite nav item[{i}] should not overlap previous item: r={r:?}, prev_right={prev_right}"
            );
            prev_right = r[0] + r[2];
        }
        // "Home" shrink-to-fit width should be compact (< 100px), not inflated to 120px.
        let r_home = layout.rect_of(left_lis[0]);
        assert!(
            r_home[2] < 100.0,
            "auto-width float 'Home' should shrink-to-fit (<100px), got {r_home:?}"
        );
        // "Search" floats right on the same row.
        let r_search = layout.rect_of(search_li);
        assert!(
            (r_search[1] - first_y).abs() < 1.0,
            "Search item should sit on the same row: r_search={r_search:?}, first_y={first_y}"
        );
        assert!(
            r_search[0] > prev_right && (r_search[0] + r_search[2] - 1000.0).abs() < 2.0,
            "Search item should align to the right edge of 1000px bar: r_search={r_search:?}"
        );
    }

    #[test]
    fn arxiv_org_leftcolumn_and_extra_services_side_by_side() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let content = dom.push_element(body, "div", &[("id", "content")]);
        let abs_outer = dom.push_element(content, "div", &[("id", "abs-outer")]);
        let left_col = dom.push_element(abs_outer, "div", &[("class", "leftcolumn")]);
        let h1 = dom.push_element(left_col, "h1", &[]);
        dom.push_text(h1, "Attention Is All You Need");
        let p = dom.push_element(left_col, "p", &[]);
        dom.push_text(
            p,
            "The dominant sequence transduction models are based on complex recurrent or convolutional neural networks.",
        );
        let extra = dom.push_element(abs_outer, "div", &[("class", "extra-services")]);
        let h2 = dom.push_element(extra, "h2", &[]);
        dom.push_text(h2, "Access Paper:");
        let footer = dom.push_element(body, "footer", &[]);
        dom.push_text(footer, "Footer");
        dom.finalize_tree();

        let css = r#"
            body { margin: 0; padding: 0; font-size: 16px; }
            #content { margin: 10px; }
            #abs-outer { margin: -10px; }
            #abs-outer .leftcolumn {
                margin: 0 0 16px 0;
                padding: 0;
                width: calc(100% - 18em);
                float: left;
                height: 400px;
            }
            #abs-outer .extra-services {
                float: right;
                margin: 0;
                width: 18em;
                height: 200px;
            }
        "#;
        let vp = Viewport {
            width: 1280.0,
            height: 900.0,
        };
        let styles = compute_styles_from_css(&dom, &[css], vp, InteractionState::default());
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let r_left = layout.rect_of(left_col);
        let r_extra = layout.rect_of(extra);
        let r_footer = layout.rect_of(footer);

        // `.extra-services` must sit at top-right alongside `.leftcolumn`, NOT dropped below 400px!
        assert!(
            (r_extra[1] - r_left[1]).abs() < 2.0,
            "extra-services should align at top-right with leftcolumn: r_extra={r_extra:?}, r_left={r_left:?}"
        );
        assert!(
            r_extra[0] >= r_left[0] + r_left[2] - 2.0,
            "extra-services should sit to the right of leftcolumn without overlapping: r_extra={r_extra:?}, r_left={r_left:?}"
        );
        assert!(
            r_footer[1] >= r_left[1] + r_left[3] - 2.0,
            "footer should clear below abs-outer columns: r_footer={r_footer:?}, r_left={r_left:?}"
        );
    }

    #[test]
    fn css_table_row_and_table_cell_on_non_table_elements() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);

        // Case 1: explicit display:table -> display:table-row -> display:table-cell on <div>s
        let tbl1 = dom.push_element(body, "div", &[("class", "tbl")]);
        let row1 = dom.push_element(tbl1, "div", &[("class", "row")]);
        let c1a = dom.push_element(row1, "div", &[("class", "cell")]);
        dom.push_text(c1a, "Cell A");
        let c1b = dom.push_element(row1, "div", &[("class", "cell")]);
        dom.push_text(c1b, "Cell B");

        // Case 2: anonymous row (display:table with direct display:table-cell <li> children)
        let ul = dom.push_element(body, "ul", &[("class", "tbl-ul")]);
        let li1 = dom.push_element(ul, "li", &[("class", "cell")]);
        dom.push_text(li1, "One");
        let li2 = dom.push_element(ul, "li", &[("class", "cell")]);
        dom.push_text(li2, "Two");
        let li3 = dom.push_element(ul, "li", &[("class", "cell")]);
        dom.push_text(li3, "Three");

        dom.finalize_tree();

        let css = r#"
            body { margin: 0; }
            .tbl, .tbl-ul { display: table; width: 600px; padding: 0; margin: 0; }
            .row { display: table-row; }
            .cell { display: table-cell; }
        "#;
        let vp = Viewport {
            width: 800.0,
            height: 600.0,
        };
        let styles = compute_styles_from_css(&dom, &[css], vp, InteractionState::default());
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let r_1a = layout.rect_of(c1a);
        let r_1b = layout.rect_of(c1b);
        assert!(
            (r_1a[1] - r_1b[1]).abs() < 1.0 && r_1b[0] >= r_1a[0] + r_1a[2] - 0.5,
            "div table-cell siblings should sit side-by-side: r_1a={r_1a:?}, r_1b={r_1b:?}"
        );

        let r_li1 = layout.rect_of(li1);
        let r_li2 = layout.rect_of(li2);
        let r_li3 = layout.rect_of(li3);
        assert!(
            (r_li1[1] - r_li2[1]).abs() < 1.0 && (r_li2[1] - r_li3[1]).abs() < 1.0,
            "direct table-cell <li> children should form an anonymous row: {r_li1:?}, {r_li2:?}, {r_li3:?}"
        );
        assert!(
            r_li2[0] >= r_li1[0] + r_li1[2] - 0.5 && r_li3[0] >= r_li2[0] + r_li2[2] - 0.5,
            "anonymous-row table-cell <li>s should advance left-to-right: {r_li1:?}, {r_li2:?}, {r_li3:?}"
        );
    }

    #[test]
    fn disabled_button_empty_size_honors_borders() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let btn = dom.push_element(body, "button", &[("disabled", "")]);
        dom.finalize_tree();

        let css = "button { padding: 0; border: 50px solid green; }";
        let vp = Viewport {
            width: 800.0,
            height: 600.0,
        };
        let styles = compute_styles_from_css(&dom, &[css], vp, InteractionState::default());
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let btn_rect = layout.rect_of(btn);
        assert_eq!(btn_rect[2], 100.0, "expected 100px width for 50px borders on empty button");
        assert_eq!(btn_rect[3], 100.0, "expected 100px height for 50px borders on empty button");
    }

    #[test]
    fn float_negative_margin_beside_formatting_context() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let container = dom.push_element(body, "div", &[("class", "container")]);
        let fl = dom.push_element(container, "div", &[("class", "float"), ("style", "margin-left: -50px")]);
        let beside = dom.push_element(container, "div", &[("class", "beside"), ("style", "display: flow-root")]);
        dom.finalize_tree();

        let css = r#"
            body { margin: 0; padding-left: 200px; }
            .container { display: flow-root; width: 300px; }
            .float { float: left; width: 125px; height: 60px; background: blue; }
            .beside { display: flow-root; height: 40px; background: green; }
        "#;
        let vp = Viewport {
            width: 800.0,
            height: 600.0,
        };
        let styles = compute_styles_from_css(&dom, &[css], vp, InteractionState::default());
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let fl_rect = layout.rect_of(fl);
        let beside_rect = layout.rect_of(beside);
        assert_eq!(fl_rect[0], 150.0, "float border box x should be 200 - 50 = 150");
        assert_eq!(fl_rect[2], 125.0, "float width should be 125");
        assert_eq!(beside_rect[0], 275.0, "beside box x should be at float right margin 275");
        assert_eq!(beside_rect[2], 225.0, "beside box width should be 300 - 75 = 225");
    }

    #[test]
    fn table_collapsed_borders_colgroup_resolution() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let tbl = dom.push_element(body, "table", &[]);
        let cg1 = dom.push_element(tbl, "colgroup", &[("class", "left-pair")]);
        let _ = dom.push_element(cg1, "col", &[]);
        let _ = dom.push_element(cg1, "col", &[]);
        let cg2 = dom.push_element(tbl, "colgroup", &[("class", "right-single")]);
        let _ = dom.push_element(cg2, "col", &[]);
        let tr = dom.push_element(tbl, "tr", &[]);
        let _td1 = dom.push_element(tr, "td", &[]);
        let _td2 = dom.push_element(tr, "td", &[]);
        let _td3 = dom.push_element(tr, "td", &[]);
        dom.finalize_tree();

        let css = r#"
            table { border-collapse: collapse; width: 300px; }
            td { height: 40px; padding: 0; }
            colgroup.left-pair { border: 4px solid #4B0082; }
            colgroup.right-single { border: 6px solid #FFA500; }
        "#;
        let vp = Viewport {
            width: 800.0,
            height: 600.0,
        };
        let styles = compute_styles_from_css(&dom, &[css], vp, InteractionState::default());
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let border_cmds: Vec<_> = layout
            .display_list
            .iter()
            .filter_map(|c| match c {
                DrawCmd::BorderRect { rect, widths, styles, color, .. } => {
                    Some((*rect, *widths, *styles, *color))
                }
                _ => None,
            })
            .collect();
        assert!(!border_cmds.is_empty(), "expected border commands generated from colgroup");
    }

    #[test]
    fn pre_flex_code_block_with_block_line_divs_and_br_wraps_onto_multiple_lines() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let pre = dom.push_element(body, "pre", &[("style", "display: flex; width: 300px;")]);
        let code = dom.push_element(pre, "code", &[]);
        let line1 = dom.push_element(code, "div", &[("class", "cm-line")]);
        let sp1 = dom.push_element(line1, "span", &[]);
        dom.push_text(sp1, "function Video() {");
        dom.push_element(line1, "br", &[]);
        let line2 = dom.push_element(code, "div", &[("class", "cm-line")]);
        let sp2 = dom.push_element(line2, "span", &[]);
        dom.push_text(sp2, "  return null;");
        dom.push_element(line2, "br", &[]);
        let line3 = dom.push_element(code, "div", &[("class", "cm-line")]);
        dom.push_text(line3, "}");
        dom.finalize_tree();

        let css = "body { margin: 0; } pre { white-space: pre; }";
        let vp = Viewport {
            width: 800.0,
            height: 600.0,
        };
        let styles = compute_styles_from_css(&dom, &[css], vp, InteractionState::default());
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let text_cmds: Vec<(f32, f32, &str)> = layout
            .display_list
            .iter()
            .filter_map(|c| match c {
                DrawCmd::DrawText { x, y, text, .. } => Some((*x, *y, text.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(text_cmds.len(), 3, "expected exactly 3 lines, got {text_cmds:?}");
        assert!(text_cmds[1].1 > text_cmds[0].1, "line2 y must be below line1: {text_cmds:?}");
        assert!(text_cmds[2].1 > text_cmds[1].1, "line3 y must be below line2: {text_cmds:?}");
        let code_r = layout.rect_of(code);
        assert!(code_r[2] <= 300.5, "code width should fit inside 300px pre, got {code_r:?}");
    }

    #[test]
    fn inline_white_space_pre_and_text_wrap_break_all_anywhere() {
        use css::{Overflow, OverflowWrap, TextOverflow, TextWrapStyle, WhiteSpace, WordBreak};

        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        // 1. InlineFC white-space: pre inside a container with a block sibling (routed to InlineFC).
        let p_pre = dom.push_element(body, "div", &[]);
        let sp_pre = dom.push_element(p_pre, "span", &[]);
        dom.push_text(sp_pre, "A  B\n  C");
        // 2. WordBreak::BreakAll in a narrow 60px box.
        let p_ba = dom.push_element(body, "div", &[]);
        dom.push_text(p_ba, "hi superlongword");
        // 3. OverflowWrap::Anywhere shrinks min_content.
        let p_aw = dom.push_element(body, "div", &[]);
        dom.push_text(p_aw, "abcdefghijklmnop");
        // 4. TextOverflow::Ellipsis with nowrap + overflow: hidden.
        let p_ell = dom.push_element(body, "div", &[]);
        dom.push_text(p_ell, "This text is way too long for 60px");
        dom.finalize_tree();

        let vp = Viewport {
            width: 400.0,
            height: 600.0,
        };
        let mut styles = compute_styles_from_css(&dom, &["body { margin: 0; }"], vp, InteractionState::default());
        styles.inherited[sp_pre.index()].white_space = WhiteSpace::Pre;
        for desc in dom.descendants(sp_pre) {
            styles.inherited[desc.index()].white_space = WhiteSpace::Pre;
        }
        styles.box_style_mut(p_ba).width = css::CompactLength::px(60.0);
        styles.set_text_wrap(
            p_ba,
            TextWrapStyle {
                word_break: WordBreak::BreakAll,
                ..Default::default()
            },
        );
        styles.set_text_wrap(
            p_aw,
            TextWrapStyle {
                overflow_wrap: OverflowWrap::Anywhere,
                ..Default::default()
            },
        );
        styles.box_style_mut(p_ell).width = css::CompactLength::px(60.0);
        styles.box_style_mut(p_ell).overflow = Overflow::Hidden;
        styles.inherited[p_ell.index()].white_space = WhiteSpace::NoWrap;
        for desc in dom.descendants(p_ell) {
            styles.inherited[desc.index()].white_space = WhiteSpace::NoWrap;
        }
        styles.set_text_wrap(
            p_ell,
            TextWrapStyle {
                text_overflow: TextOverflow::Ellipsis,
                ..Default::default()
            },
        );

        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
        let pre_texts: Vec<(f32, &str)> = layout
            .display_list
            .iter()
            .filter_map(|c| match c {
                DrawCmd::DrawText { y, text, .. } if text.contains("B") || text.contains("C") => {
                    Some((*y, text.as_str()))
                }
                _ => None,
            })
            .collect();
        assert!(
            pre_texts.len() >= 2 && pre_texts.iter().any(|(_, t)| t.contains("A  B")) && pre_texts.iter().any(|(_, t)| t.contains("  C")),
            "InlineFC must preserve spaces and newlines for white-space: pre: {pre_texts:?}"
        );

        let r_ba = layout.rect_of(p_ba);
        assert!(r_ba[3] >= 36.0, "WordBreak::BreakAll should wrap onto >=2 lines, rect={r_ba:?}");

        let empty_imgs = ImageSizes::new();
        let ctx_ro = LayoutContext::new(&dom, &styles, test_fonts(), &empty_imgs, None, vp.width, vp.height);
        let intr_aw = dispatch_measure_intrinsic(&ctx_ro, p_aw);
        assert!(
            intr_aw.min_content < 30.0,
            "OverflowWrap::Anywhere must have single-char min_content, got {}",
            intr_aw.min_content
        );

        let has_ellipsis = layout
            .display_list
            .iter()
            .any(|c| matches!(c, DrawCmd::DrawText { text, .. } if text.ends_with("...") && text.len() < "This text is way too long for 60px".len()));
        assert!(has_ellipsis, "expected truncated '...' DrawText for TextOverflow::Ellipsis");
    }

    #[test]
    fn flex_shrink_freeze_redistribute_overflow_x_auto_and_align_self() {
        use css::style::{AlignContent, AlignItems, AlignSelf, BoxAlignmentStyle, FlexDirection, FlexStyle, FlexWrap};
        use css::{BoxSizing, CompactLength, Display, Overflow};

        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        // 1. Freeze-and-redistribute: container 300px, item A (basis 200, shrink 1, min-width 150 -> freezes at 150),
        // item B (basis 200, shrink 1, min-width 0 -> absorbs remaining -50 -> shrinks to 150).
        let flex1 = dom.push_element(body, "div", &[]);
        let fa = dom.push_element(flex1, "div", &[]);
        let fb = dom.push_element(flex1, "div", &[]);
        // 2. overflow-x: auto allows item to shrink past content min_content.
        let flex2 = dom.push_element(body, "div", &[]);
        let fc = dom.push_element(flex2, "div", &[]);
        dom.push_text(fc, "VeryLongUnbreakableWordThatExceeds80Px");
        // 3. game.html .stat-box min-width intrinsic clamping inside auto-width flex container.
        let stats = dom.push_element(body, "div", &[]);
        let s1 = dom.push_element(stats, "div", &[]);
        dom.push_text(s1, "W");
        let s2 = dom.push_element(stats, "div", &[]);
        dom.push_text(s2, "L");
        // 4. align-self: center & align-content: center on wrapped lines.
        let flex3 = dom.push_element(body, "div", &[]);
        let al1 = dom.push_element(flex3, "div", &[]);
        let al2 = dom.push_element(flex3, "div", &[]);
        dom.finalize_tree();

        let vp = Viewport {
            width: 800.0,
            height: 800.0,
        };
        let mut styles = compute_styles_from_css(&dom, &["body { margin: 0; }"], vp, InteractionState::default());

        // Case 1
        styles.box_style_mut(flex1).display = Display::Flex;
        styles.box_style_mut(flex1).width = CompactLength::px(300.0);
        styles.box_style_mut(fa).min_width = CompactLength::px(180.0);
        styles.set_flex_style(fa, FlexStyle { flex_basis: CompactLength::px(200.0), flex_shrink: 1.0, ..Default::default() });
        styles.set_flex_style(fb, FlexStyle { flex_basis: CompactLength::px(200.0), flex_shrink: 1.0, ..Default::default() });

        // Case 2
        styles.box_style_mut(flex2).display = Display::Flex;
        styles.box_style_mut(flex2).width = CompactLength::px(80.0);
        styles.box_style_mut(fc).width = CompactLength::px(80.0);
        styles.box_style_mut(fc).set_overflow_x(Overflow::Auto);

        // Case 3: stats is inline-flex (shrink-to-fit) with two 64px min-width border-box children
        styles.box_style_mut(stats).display = Display::InlineFlex;
        styles.set_flex_style(stats, FlexStyle { column_gap: CompactLength::px(10.0), ..Default::default() });
        for s in [s1, s2] {
            let bs = styles.box_style_mut(s);
            bs.min_width = CompactLength::px(64.0);
            bs.box_sizing = BoxSizing::BorderBox;
        }

        // Case 4: flex3 wrapped 200px tall with align-content: center, al1 align-self: center
        styles.box_style_mut(flex3).display = Display::Flex;
        styles.box_style_mut(flex3).width = CompactLength::px(100.0);
        styles.box_style_mut(flex3).height = CompactLength::px(200.0);
        styles.set_flex_style(
            flex3,
            FlexStyle {
                direction: FlexDirection::Row,
                wrap: FlexWrap::Wrap,
                align_items: AlignItems::FlexStart,
                ..Default::default()
            },
        );
        styles.set_box_alignment(
            flex3,
            BoxAlignmentStyle {
                align_content: AlignContent::Center,
                ..Default::default()
            },
        );
        styles.box_style_mut(al1).width = CompactLength::px(80.0);
        styles.box_style_mut(al1).height = CompactLength::px(20.0);
        styles.set_box_alignment(
            al1,
            BoxAlignmentStyle {
                align_self: AlignSelf::Center,
                ..Default::default()
            },
        );
        styles.box_style_mut(al2).width = CompactLength::px(80.0);
        styles.box_style_mut(al2).height = CompactLength::px(40.0);

        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
        let rfa = layout.rect_of(fa);
        let rfb = layout.rect_of(fb);
        assert!((rfa[2] - 180.0).abs() < 0.5, "fa frozen at min-width 180: {rfa:?}");
        assert!((rfb[2] - 120.0).abs() < 0.5, "fb must absorb remaining deficit to 120: {rfb:?}");

        let rfc = layout.rect_of(fc);
        assert!((rfc[2] - 80.0).abs() < 0.5, "overflow-x: auto item should shrink to 80px: {rfc:?}");

        let rstats = layout.rect_of(stats);
        assert!(
            (rstats[2] - 138.0).abs() < 0.5,
            "stats inline-flex must measure min-width children (64+10+64=138), got {rstats:?}"
        );

        let rflex3 = layout.rect_of(flex3);
        let ral1 = layout.rect_of(al1);
        let ral2 = layout.rect_of(al2);
        // Lines total height = 20 + 40 = 60 in 200px container -> align-content: center starts at y + 70.
        assert!(
            (ral1[1] - (rflex3[1] + 70.0)).abs() < 1.0 && (ral2[1] - (rflex3[1] + 90.0)).abs() < 1.0,
            "align-content: center expected lines at +70/+90, got al1={ral1:?}, al2={ral2:?}, flex3={rflex3:?}"
        );
    }

    #[test]
    fn grid_row_span_height_distribution_auto_placement_minmax_and_alignment() {
        use css::style::{AlignContent, AlignItems, AlignSelf, BoxAlignmentStyle, JustifyContent, JustifyItems};
        use css::{CompactLength, Display, Float, GridStyle, GridTrack};

        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        // 1. Float + Grid (establishes_bfc prevents float intrusion).
        let fl = dom.push_element(body, "div", &[]);
        let grid_bfc = dom.push_element(body, "div", &[]);
        let gb_item = dom.push_element(grid_bfc, "div", &[]);
        // 2. Grid with 1fr minmax(0, 400px) 1fr + row-span + span 2 + justify-self/align-self.
        let grid = dom.push_element(body, "div", &[]);
        let mandala = dom.push_element(grid, "div", &[]); // col 3, row 1..3 (tall 120px)
        let top_left = dom.push_element(grid, "div", &[]); // auto-placed (col 0, row 0), 30px
        let top_mid = dom.push_element(grid, "div", &[]); // auto-placed (col 1, row 0), 30px
        let bot_left = dom.push_element(grid, "div", &[]); // auto-placed span 2 (col 0..2, row 1), 30px
        let after_row = dom.push_element(grid, "div", &[]); // auto-placed (col 0..2, row 2), must be >= 120px below row 0!
        dom.finalize_tree();

        let vp = Viewport {
            width: 800.0,
            height: 800.0,
        };
        let mut styles = compute_styles_from_css(&dom, &["body { margin: 0; }"], vp, InteractionState::default());
        styles.box_style_mut(fl).float = Float::Left;
        styles.box_style_mut(fl).width = CompactLength::px(100.0);
        styles.box_style_mut(fl).height = CompactLength::px(50.0);

        styles.box_style_mut(grid_bfc).display = Display::Grid;
        styles.box_style_mut(gb_item).height = CompactLength::px(20.0);

        styles.box_style_mut(grid).display = Display::Grid;
        styles.box_style_mut(grid).width = CompactLength::px(800.0);
        styles.set_grid_style(
            grid,
            GridStyle {
                template_columns: vec![
                    GridTrack::Fr(1.0),
                    GridTrack::MinMax(0.0, 400.0),
                    GridTrack::Fr(1.0),
                ],
                ..Default::default()
            },
        );
        styles.set_box_alignment(
            grid,
            BoxAlignmentStyle {
                justify_items: JustifyItems::FlexStart,
                align_content: AlignContent::Normal,
                ..Default::default()
            },
        );
        styles.set_flex_style(
            grid,
            css::style::FlexStyle {
                justify_content: JustifyContent::FlexStart,
                align_items: AlignItems::FlexStart,
                ..Default::default()
            },
        );

        // mandala: col 3 (line 3..4), row 1..3 (grid-row: 1 / 3), height 120px, justify-self: center
        styles.set_grid_style(
            mandala,
            GridStyle {
                column_start: Some(3),
                row_start: Some(1),
                row_end: Some(3),
                ..Default::default()
            },
        );
        styles.box_style_mut(mandala).width = CompactLength::px(50.0);
        styles.box_style_mut(mandala).height = CompactLength::px(120.0);
        styles.set_box_alignment(
            mandala,
            BoxAlignmentStyle {
                justify_self: AlignSelf::Center,
                ..Default::default()
            },
        );

        styles.box_style_mut(top_left).width = CompactLength::px(40.0);
        styles.box_style_mut(top_left).height = CompactLength::px(30.0);

        styles.box_style_mut(top_mid).width = CompactLength::px(40.0);
        styles.box_style_mut(top_mid).height = CompactLength::px(30.0);

        styles.set_grid_style(
            bot_left,
            GridStyle {
                column_end: Some(2),
                ..Default::default()
            },
        );
        styles.box_style_mut(bot_left).width = CompactLength::px(40.0);
        styles.box_style_mut(bot_left).height = CompactLength::px(30.0);

        // after_row: grid-column: span 2 (encoded as None, Some(2)), stretched across cols 0+1
        styles.set_grid_style(
            after_row,
            GridStyle {
                column_end: Some(2),
                ..Default::default()
            },
        );
        styles.box_style_mut(after_row).height = CompactLength::px(20.0);
        styles.set_box_alignment(
            after_row,
            BoxAlignmentStyle {
                justify_self: AlignSelf::Stretch,
                ..Default::default()
            },
        );

        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
        let r_fl = layout.rect_of(fl);
        let r_gbfc = layout.rect_of(grid_bfc);
        assert!(
            r_gbfc[0] >= r_fl[0] + r_fl[2] - 0.5 || r_gbfc[1] >= r_fl[1] + r_fl[3] - 0.5,
            "grid establishes BFC and must not overlap float: fl={r_fl:?}, gbfc={r_gbfc:?}"
        );

        let r_grid = layout.rect_of(grid);
        let r_m = layout.rect_of(mandala);
        let r_after = layout.rect_of(after_row);
        // Track sizes: minmax(0, 400) gets 400px first, remaining 400 split 200/200 -> col 2 starts at x=600, w=200.
        // mandala width=50 centered in 200px col -> x = 600 + 75 = 675.
        assert!(
            (r_m[0] - 675.0).abs() < 1.0,
            "expected mandala centered in 200px col 2 at x=675, got {r_m:?}"
        );
        // Row-span 120px means row 2 (after_row) must start at or below y = r_grid[1] + 120.
        assert!(
            r_after[1] >= r_grid[1] + 119.5,
            "after_row must not overlap 120px row-spanning mandala: mandala={r_m:?}, after={r_after:?}"
        );
        // `grid-column: span 2` across col 0 (200px) + col 1 (400px) = 600px!
        assert!(
            (r_after[2] - 600.0).abs() < 1.0,
            "grid-column: span 2 must span cols 0+1 = 600px, got {r_after:?}"
        );
    }

    #[test]
    fn table_max_width_and_overflow_hidden_clamping() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let tbl = dom.push_element(body, "table", &[]);
        let tr = dom.push_element(tbl, "tr", &[]);
        let td1 = dom.push_element(tr, "td", &[]);
        dom.push_text(td1, "SuperLongUnbreakableTokenExceeding200PixelsWide");
        let td2 = dom.push_element(tr, "td", &[]);
        dom.push_text(td2, "AnotherVeryLongUnbreakableTokenExceeding200Px");
        dom.finalize_tree();

        let css = "body { margin: 0; } table { max-width: 200px; overflow: hidden; border-collapse: collapse; }";
        let vp = Viewport {
            width: 800.0,
            height: 600.0,
        };
        let styles = compute_styles_from_css(&dom, &[css], vp, InteractionState::default());
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let r_tbl = layout.rect_of(tbl);
        assert!(
            r_tbl[2] <= 200.5,
            "table with max-width: 200px; overflow: hidden must clamp width <= 200px, got {r_tbl:?}"
        );
        let has_clip = layout.display_list.iter().any(|c| matches!(c, DrawCmd::PushClip { .. }));
        assert!(has_clip, "overflow: hidden table must emit PushClip");
        assert!(layout.content_width <= 800.5, "clipped table must not inflate content_width");
    }

    #[test]
    fn display_contents_flattening_in_block_flex_grid_table_inline() {
        use css::{Display, GridStyle, GridTrack};

        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        // Flex with display: contents wrapper around 2 flex items
        let flex = dom.push_element(body, "div", &[]);
        let f_wrap = dom.push_element(flex, "div", &[]);
        let fi1 = dom.push_element(f_wrap, "div", &[]);
        let fi2 = dom.push_element(f_wrap, "div", &[]);
        // Grid with display: contents wrapper around 2 grid items
        let grid = dom.push_element(body, "div", &[]);
        let g_wrap = dom.push_element(grid, "div", &[]);
        let gi1 = dom.push_element(g_wrap, "div", &[]);
        let gi2 = dom.push_element(g_wrap, "div", &[]);
        // Inline <a><span style="display:contents">HitLink</span></a>
        let p = dom.push_element(body, "p", &[]);
        let link = dom.push_element(p, "a", &[("href", "https://example.com")]);
        let i_wrap = dom.push_element(link, "span", &[]);
        dom.push_text(i_wrap, "HitLink");
        dom.finalize_tree();

        let vp = Viewport {
            width: 400.0,
            height: 600.0,
        };
        let mut styles = compute_styles_from_css(&dom, &["body { margin: 0; }"], vp, InteractionState::default());
        styles.box_style_mut(flex).display = Display::Flex;
        styles.box_style_mut(flex).width = css::CompactLength::px(200.0);
        styles.box_style_mut(f_wrap).display = Display::Contents;
        styles.box_style_mut(fi1).width = css::CompactLength::px(80.0);
        styles.box_style_mut(fi1).height = css::CompactLength::px(20.0);
        styles.box_style_mut(fi2).width = css::CompactLength::px(80.0);
        styles.box_style_mut(fi2).height = css::CompactLength::px(20.0);

        styles.box_style_mut(grid).display = Display::Grid;
        styles.box_style_mut(grid).width = css::CompactLength::px(200.0);
        styles.set_grid_style(
            grid,
            GridStyle {
                template_columns: vec![GridTrack::Px(100.0), GridTrack::Px(100.0)],
                ..Default::default()
            },
        );
        styles.box_style_mut(g_wrap).display = Display::Contents;
        styles.box_style_mut(gi1).height = css::CompactLength::px(20.0);
        styles.box_style_mut(gi2).height = css::CompactLength::px(20.0);

        styles.box_style_mut(i_wrap).display = Display::Contents;

        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
        let rfi1 = layout.rect_of(fi1);
        let rfi2 = layout.rect_of(fi2);
        assert!(
            (rfi2[0] - 80.0).abs() < 1.0 && (rfi2[1] - rfi1[1]).abs() < 1.0,
            "display: contents in flex must place fi1/fi2 side by side: fi1={rfi1:?}, fi2={rfi2:?}"
        );

        let rgi1 = layout.rect_of(gi1);
        let rgi2 = layout.rect_of(gi2);
        assert!(
            (rgi2[0] - 100.0).abs() < 1.0 && (rgi2[1] - rgi1[1]).abs() < 1.0,
            "display: contents in grid must place gi1/gi2 in cols 0 and 1: gi1={rgi1:?}, gi2={rgi2:?}"
        );

        let r_link = layout.rect_of(link);
        assert!(r_link[2] > 10.0 && r_link[3] > 10.0, "<a> enclosing display:contents must get rect: {r_link:?}");
        let hit = layout.hit_test(&dom, r_link[0] + 4.0, r_link[1] + 4.0).expect("hit inside link");
        assert!(matches!(hit.kind, HitKind::Link { .. }), "expected Link hit through display:contents, got {hit:?}");
    }

    #[test]
    fn pseudo_before_after_block_flex_grid_and_abspos() {
        use css::style::InsetStyle;
        use css::{BoxStyle, Color, CompactLength, Display, Position, PseudoElementStyle};

        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        // 1. Block container with block child + empty block ::before (40x20 red) + abspos ::after.
        let blk = dom.push_element(body, "div", &[]);
        let inner = dom.push_element(blk, "div", &[]);
        // 2. Flex container with ::before and ::after pseudo items.
        let flex = dom.push_element(body, "div", &[]);
        let f_mid = dom.push_element(flex, "div", &[]);
        dom.finalize_tree();

        let vp = Viewport {
            width: 400.0,
            height: 600.0,
        };
        let mut styles = compute_styles_from_css(&dom, &["body { margin: 0; }"], vp, InteractionState::default());

        styles.box_style_mut(blk).position = Position::Relative;
        styles.box_style_mut(blk).width = CompactLength::px(200.0);
        styles.box_style_mut(inner).height = CompactLength::px(30.0);
        let bp_box = BoxStyle {
            display: Display::Block,
            width: CompactLength::px(40.0),
            height: CompactLength::px(20.0),
            background_color: Color::rgb(200, 10, 10),
            ..Default::default()
        };
        styles.before_styles.insert(
            blk,
            PseudoElementStyle {
                content: String::new(),
                box_style: bp_box,
                ..Default::default()
            },
        );
        let ap_box = BoxStyle {
            position: Position::Absolute,
            width: CompactLength::px(15.0),
            height: CompactLength::px(15.0),
            background_color: Color::rgb(10, 200, 10),
            ..Default::default()
        };
        let mut ap_inset = InsetStyle::default();
        ap_inset.offsets[BoxStyle::RIGHT] = CompactLength::px(0.0);
        ap_inset.offsets[BoxStyle::TOP] = CompactLength::px(0.0);
        styles.after_styles.insert(
            blk,
            PseudoElementStyle {
                content: String::new(),
                box_style: ap_box,
                insets: Some(ap_inset),
                ..Default::default()
            },
        );

        styles.box_style_mut(flex).display = Display::Flex;
        styles.box_style_mut(flex).width = CompactLength::px(200.0);
        styles.box_style_mut(f_mid).width = CompactLength::px(50.0);
        styles.box_style_mut(f_mid).height = CompactLength::px(20.0);
        let fp_box = BoxStyle {
            display: Display::Block,
            width: CompactLength::px(30.0),
            height: CompactLength::px(20.0),
            background_color: Color::rgb(10, 10, 200),
            ..Default::default()
        };
        styles.before_styles.insert(
            flex,
            PseudoElementStyle {
                content: String::new(),
                box_style: fp_box,
                ..Default::default()
            },
        );

        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
        let r_inner = layout.rect_of(inner);
        assert!(
            (r_inner[1] - 20.0).abs() < 0.5,
            "block ::before (h=20) must push inner down to y=20, got {r_inner:?}"
        );
        let has_abs_green = layout.display_list.iter().any(|c| {
            matches!(c, DrawCmd::FillRect { rect, color, .. }
                if *color == Color::rgb(10, 200, 10) && (rect[0] - 185.0).abs() < 0.5)
        });
        assert!(has_abs_green, "abspos ::after must paint at right: 0 (x=185)");

        let r_fmid = layout.rect_of(f_mid);
        assert!(
            (r_fmid[0] - 30.0).abs() < 0.5,
            "flex ::before (w=30) must shift f_mid to x=30, got {r_fmid:?}"
        );
    }

    #[test]
    fn outline_emits_outline_rect_without_changing_layout_bounds_or_self_clip() {
        use css::{BorderStyle, Color, CompactLength, OutlineStyleData, Overflow};

        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let box_node = dom.push_element(body, "div", &[]);
        dom.finalize_tree();

        let vp = Viewport {
            width: 400.0,
            height: 400.0,
        };
        let mut styles = compute_styles_from_css(&dom, &["body { margin: 0; }"], vp, InteractionState::default());
        styles.box_style_mut(box_node).width = CompactLength::px(100.0);
        styles.box_style_mut(box_node).height = CompactLength::px(40.0);
        styles.box_style_mut(box_node).overflow = Overflow::Hidden;
        styles.box_style_mut(box_node).border_radius = [6; 4];
        styles.set_outline(
            box_node,
            OutlineStyleData {
                width: 3.0,
                style: BorderStyle::Solid,
                color: Color::rgb(255, 0, 0),
                offset: 2.0,
            },
        );

        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
        let r = layout.rect_of(box_node);
        assert_eq!(r, [0.0, 0.0, 100.0, 40.0], "outline must not alter layout geometry");
        let pop_pos = layout
            .display_list
            .iter()
            .position(|c| matches!(c, DrawCmd::PopRoundedClip))
            .expect("expected PopRoundedClip");
        let out_pos = layout
            .display_list
            .iter()
            .position(|c| matches!(c, DrawCmd::OutlineRect { width, offset, border_radius, .. } if (*width - 3.0).abs() < 0.1 && (*offset - 2.0).abs() < 0.1 && border_radius[0] == 6))
            .expect("expected OutlineRect");
        assert!(out_pos > pop_pos, "OutlineRect must be emitted AFTER PopRoundedClip");
    }

    #[test]
    fn position_fixed_wraps_display_cmds_in_fixed_layer_and_sticky_viewport_fallback() {
        use css::style::InsetStyle;
        use css::{BoxStyle, CompactLength, Overflow, Position};

        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let clip_parent = dom.push_element(body, "div", &[]);
        let fixed_box = dom.push_element(clip_parent, "div", &[]);
        dom.finalize_tree();

        let vp = Viewport {
            width: 400.0,
            height: 400.0,
        };
        let mut styles = compute_styles_from_css(&dom, &["body { margin: 0; }"], vp, InteractionState::default());
        styles.box_style_mut(clip_parent).overflow = Overflow::Hidden;
        styles.box_style_mut(clip_parent).width = CompactLength::px(100.0);
        styles.box_style_mut(clip_parent).height = CompactLength::px(50.0);
        styles.box_style_mut(fixed_box).position = Position::Fixed;
        styles.box_style_mut(fixed_box).width = CompactLength::px(80.0);
        styles.box_style_mut(fixed_box).height = CompactLength::px(30.0);
        let mut ins = InsetStyle::default();
        ins.offsets[BoxStyle::TOP] = CompactLength::px(10.0);
        ins.offsets[BoxStyle::RIGHT] = CompactLength::px(10.0);
        styles.set_inset_style(fixed_box, ins);

        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
        let pop_clip_pos = layout
            .display_list
            .iter()
            .position(|c| matches!(c, DrawCmd::PopClip))
            .expect("expected PopClip");
        let push_fixed_pos = layout
            .display_list
            .iter()
            .position(|c| matches!(c, DrawCmd::PushFixedLayer))
            .expect("expected PushFixedLayer");
        let pop_fixed_pos = layout
            .display_list
            .iter()
            .position(|c| matches!(c, DrawCmd::PopFixedLayer))
            .expect("expected PopFixedLayer");
        assert!(push_fixed_pos > pop_clip_pos && pop_fixed_pos > push_fixed_pos);
        let r_fixed = layout.rect_of(fixed_box);
        assert!(
            (r_fixed[0] - 310.0).abs() < 0.5 && (r_fixed[1] - 10.0).abs() < 0.5,
            "fixed box must resolve against 400x400 viewport, got {r_fixed:?}"
        );
    }

    #[test]
    fn overflow_hidden_border_radius_emits_push_rounded_clip_and_clamps_rects() {
        use css::style::InsetStyle;
        use css::{BoxStyle, CompactLength, Overflow, Position};

        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let outer = dom.push_element(body, "div", &[]);
        let wide_child = dom.push_element(outer, "div", &[]);
        let escaping_abs = dom.push_element(outer, "div", &[]);
        dom.finalize_tree();

        let vp = Viewport {
            width: 400.0,
            height: 400.0,
        };
        let mut styles = compute_styles_from_css(&dom, &["body { margin: 0; }"], vp, InteractionState::default());
        styles.box_style_mut(outer).width = CompactLength::px(100.0);
        styles.box_style_mut(outer).height = CompactLength::px(100.0);
        styles.box_style_mut(outer).overflow = Overflow::Hidden;
        styles.box_style_mut(outer).border_radius = [255; 4];
        styles.box_style_mut(wide_child).width = CompactLength::px(600.0);
        styles.box_style_mut(wide_child).height = CompactLength::px(20.0);
        styles.box_style_mut(escaping_abs).position = Position::Absolute;
        styles.box_style_mut(escaping_abs).width = CompactLength::px(40.0);
        styles.box_style_mut(escaping_abs).height = CompactLength::px(40.0);
        styles.box_style_mut(escaping_abs).background_color = css::Color::rgb(0, 128, 0);
        let mut ins = InsetStyle::default();
        ins.offsets[BoxStyle::LEFT] = CompactLength::px(250.0);
        ins.offsets[BoxStyle::TOP] = CompactLength::px(10.0);
        styles.set_inset_style(escaping_abs, ins);

        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
        assert!(
            layout.display_list.iter().any(|c| matches!(c, DrawCmd::PushRoundedClip { .. })),
            "expected PushRoundedClip for overflow: hidden + border-radius"
        );
        let pop_idx = layout
            .display_list
            .iter()
            .position(|c| matches!(c, DrawCmd::PopRoundedClip))
            .expect("expected PopRoundedClip");
        let esc_fill_idx = layout
            .display_list
            .iter()
            .position(|c| matches!(c, DrawCmd::FillRect { color, .. } if *color == css::Color::rgb(0, 128, 0)))
            .expect("expected escaping abs FillRect");
        assert!(esc_fill_idx > pop_idx, "escaping non-CB abspos must paint outside PopRoundedClip");
        assert!(
            layout.rects.iter().all(|r| r[0] + r[2] <= 400.5),
            "clipped child must not push layout.rects past viewport"
        );
        assert!(layout.content_width <= 400.5, "content_width must not be inflated by clipped child");
    }

    #[test]
    fn input_respects_min_height_and_padding_left_for_text_and_placeholder() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let inp = dom.push_element(
            body,
            "input",
            &[("type", "search"), ("placeholder", "Search Wikipedia")],
        );
        dom.finalize_tree();

        let css = r#"
            body { margin: 0; }
            input {
                min-height: 32px;
                padding-left: 34px;
                border: 1px solid #72777d;
                box-sizing: border-box;
                width: 200px;
            }
        "#;
        let vp = Viewport {
            width: 400.0,
            height: 300.0,
        };
        let styles = compute_styles_from_css(&dom, &[css], vp, InteractionState::default());
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let r_inp = layout.rect_of(inp);
        assert!((r_inp[3] - 32.0).abs() < 0.5, "expected input min-height 32px, got {r_inp:?}");
        let ph_x = layout
            .display_list
            .iter()
            .find_map(|c| match c {
                DrawCmd::DrawText { x, text, .. } if text == "Search Wikipedia" => Some(*x),
                _ => None,
            })
            .expect("expected placeholder DrawText");
        assert!(
            ph_x >= 34.0,
            "placeholder x must respect border_left (1) + padding_left (34) = 35, got {ph_x}"
        );
    }

    #[test]
    fn inline_code_pill_wrapping_never_orphans_leading_gap() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let p = dom.push_element(body, "p", &[]);
        dom.push_text(p, "Check ");
        let code = dom.push_element(p, "code", &[]);
        dom.push_text(code, "position: absolute");
        dom.finalize_tree();

        let css = r#"
            body { margin: 0; }
            p { width: 120px; font-size: 14px; }
            code { background-color: #222222; color: #ffffff; padding: 1px 8px; border-radius: 3px; }
        "#;
        let vp = Viewport {
            width: 400.0,
            height: 400.0,
        };
        let styles = compute_styles_from_css(&dom, &[css], vp, InteractionState::default());
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let dark_rects: Vec<[f32; 4]> = layout
            .display_list
            .iter()
            .filter_map(|c| match c {
                DrawCmd::FillRect { rect, color, .. }
                    if *color == css::Color::rgb(0x22, 0x22, 0x22) =>
                {
                    Some(*rect)
                }
                _ => None,
            })
            .collect();
        // No orphan 8px-wide dark bar should exist on any line!
        assert!(
            dark_rects.iter().all(|r| r[2] > 12.0),
            "found orphan narrow InlineGap FillRect: {dark_rects:?}"
        );
    }

    #[test]
    fn bfc_sibling_band_clearance_beside_float() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        // A small 10px-tall BFC box above a float at y=15..65; a 40px-tall BFC sibling starts at y=10
        // (its top y=10 is above float.top=15, but its [10, 50) band overlaps float [15, 65)!).
        let spacer = dom.push_element(body, "div", &[]);
        let fl = dom.push_element(body, "div", &[]);
        let bfc = dom.push_element(body, "div", &[]);
        dom.finalize_tree();

        let css = r#"
            body { margin: 0; width: 300px; }
        "#;
        let vp = Viewport {
            width: 300.0,
            height: 400.0,
        };
        let mut styles = compute_styles_from_css(&dom, &[css], vp, InteractionState::default());
        styles.box_style_mut(spacer).height = css::CompactLength::px(10.0);
        styles.box_style_mut(fl).float = css::Float::Left;
        styles.box_style_mut(fl).width = css::CompactLength::px(80.0);
        styles.box_style_mut(fl).height = css::CompactLength::px(50.0);
        styles.box_style_mut(fl).margin[css::BoxStyle::TOP] = css::CompactLength::px(5.0);
        styles.box_style_mut(bfc).overflow = css::Overflow::Hidden;
        styles.box_style_mut(bfc).height = css::CompactLength::px(40.0);

        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
        let r_fl = layout.rect_of(fl);
        let r_bfc = layout.rect_of(bfc);
        assert!(
            r_bfc[0] >= r_fl[0] + r_fl[2] - 0.5 || r_bfc[1] >= r_fl[1] + r_fl[3] - 0.5,
            "BFC sibling band [10, 50) must shrink/clear beside float [15, 65): fl={r_fl:?}, bfc={r_bfc:?}"
        );
    }

    #[test]
    fn position_fixed_not_shifted_by_relative_sticky_or_table_ancestors() {
        use css::style::InsetStyle;
        use css::{BoxStyle, Color, CompactLength, Display, Overflow, Position};

        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);

        // 1. rustbook-fixed-inset-sidebar pattern: position: relative ancestor + fixed sidebar/topbar + abs child
        let rel_blk = dom.push_element(body, "div", &[]);
        let fixed_blk = dom.push_element(rel_blk, "div", &[]);
        let nested_static = dom.push_element(rel_blk, "div", &[]);
        let fixed_nested = dom.push_element(nested_static, "div", &[]);
        let abs_blk = dom.push_element(rel_blk, "div", &[]);

        // 2. FlexFC & GridFC relative ancestors with fixed children
        let rel_flex = dom.push_element(body, "div", &[]);
        let fixed_flex = dom.push_element(rel_flex, "div", &[]);
        let rel_grid = dom.push_element(body, "div", &[]);
        let fixed_grid = dom.push_element(rel_grid, "div", &[]);

        // 3. Sticky ancestor with fixed child
        let sticky_blk = dom.push_element(body, "div", &[]);
        let fixed_sticky = dom.push_element(sticky_blk, "div", &[]);

        // 4. TableFC with overflow:hidden + border-radius and fixed child inside td
        let tbl = dom.push_element(body, "table", &[]);
        let tr = dom.push_element(tbl, "tr", &[]);
        let td = dom.push_element(tr, "td", &[]);
        let fixed_td = dom.push_element(td, "div", &[]);

        dom.finalize_tree();

        let vp = Viewport {
            width: 800.0,
            height: 600.0,
        };
        let mut styles =
            compute_styles_from_css(&dom, &["body { margin: 0; }"], vp, InteractionState::default());

        let set_inset = |styles: &mut StyleTable, node: NodeId, top: f32, left: f32| {
            let mut ins = InsetStyle::default();
            ins.offsets[BoxStyle::TOP] = CompactLength::px(top);
            ins.offsets[BoxStyle::LEFT] = CompactLength::px(left);
            styles.set_inset_style(node, ins);
        };

        // Block relative (40, 50)
        styles.box_style_mut(rel_blk).position = Position::Relative;
        styles.box_style_mut(rel_blk).width = CompactLength::px(200.0);
        styles.box_style_mut(rel_blk).height = CompactLength::px(100.0);
        set_inset(&mut styles, rel_blk, 50.0, 40.0);

        for f in [fixed_blk, fixed_nested, fixed_flex, fixed_grid, fixed_sticky] {
            let bs = styles.box_style_mut(f);
            bs.position = Position::Fixed;
            bs.width = CompactLength::px(100.0);
            bs.height = CompactLength::px(40.0);
            set_inset(&mut styles, f, 10.0, 20.0);
        }
        styles.box_style_mut(fixed_blk).background_color = Color::rgb(10, 20, 30);

        styles.box_style_mut(abs_blk).position = Position::Absolute;
        styles.box_style_mut(abs_blk).width = CompactLength::px(30.0);
        styles.box_style_mut(abs_blk).height = CompactLength::px(30.0);
        set_inset(&mut styles, abs_blk, 10.0, 20.0);

        // Flex relative (40, 50)
        styles.box_style_mut(rel_flex).display = Display::Flex;
        styles.box_style_mut(rel_flex).position = Position::Relative;
        styles.box_style_mut(rel_flex).width = CompactLength::px(200.0);
        styles.box_style_mut(rel_flex).height = CompactLength::px(50.0);
        set_inset(&mut styles, rel_flex, 50.0, 40.0);

        // Grid relative (40, 50)
        styles.box_style_mut(rel_grid).display = Display::Grid;
        styles.box_style_mut(rel_grid).position = Position::Relative;
        styles.box_style_mut(rel_grid).width = CompactLength::px(200.0);
        styles.box_style_mut(rel_grid).height = CompactLength::px(50.0);
        set_inset(&mut styles, rel_grid, 50.0, 40.0);

        // Sticky pushed down by top: 300px (since sticky_blk starts at y=200 < 300)
        styles.box_style_mut(sticky_blk).position = Position::Sticky;
        styles.box_style_mut(sticky_blk).width = CompactLength::px(200.0);
        styles.box_style_mut(sticky_blk).height = CompactLength::px(40.0);
        set_inset(&mut styles, sticky_blk, 300.0, 25.0);

        // Table with overflow: hidden; border-radius: 10px
        styles.box_style_mut(tbl).overflow = Overflow::Hidden;
        styles.box_style_mut(tbl).border_radius = [10; 4];
        styles.box_style_mut(tbl).width = CompactLength::px(100.0);
        styles.box_style_mut(td).height = CompactLength::px(40.0);
        styles.box_style_mut(fixed_td).position = Position::Fixed;
        styles.box_style_mut(fixed_td).width = CompactLength::px(25.0);
        styles.box_style_mut(fixed_td).height = CompactLength::px(25.0);
        styles.box_style_mut(fixed_td).background_color = Color::rgb(90, 100, 110);
        set_inset(&mut styles, fixed_td, 5.0, 6.0);

        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        for (label, node) in [
            ("BlockFC relative", fixed_blk),
            ("nested static inside relative", fixed_nested),
            ("FlexFC relative", fixed_flex),
            ("GridFC relative", fixed_grid),
            ("BlockFC sticky", fixed_sticky),
        ] {
            let r = layout.rect_of(node);
            assert!(
                (r[0] - 20.0).abs() < 0.5 && (r[1] - 10.0).abs() < 0.5,
                "{label}: fixed child must remain at [20, 10], got {r:?}"
            );
        }

        // Fixed FillRect must also stay at [20, 10].
        let fixed_fill = layout.display_list.iter().find_map(|c| match c {
            DrawCmd::FillRect { rect, color, .. } if *color == Color::rgb(10, 20, 30) => {
                Some(*rect)
            }
            _ => None,
        });
        assert_eq!(fixed_fill, Some([20.0, 10.0, 100.0, 40.0]));

        // Position::Absolute inside Position::Relative must STILL shift to (40+20, 50+10) = (60, 60).
        let r_abs = layout.rect_of(abs_blk);
        assert!(
            (r_abs[0] - 60.0).abs() < 0.5 && (r_abs[1] - 60.0).abs() < 0.5,
            "absolute child inside relative parent must shift to [60, 60], got {r_abs:?}"
        );

        // TableFC fixed child must emit PushFixedLayer AFTER table's PopRoundedClip.
        let pop_rounded = layout
            .display_list
            .iter()
            .position(|c| matches!(c, DrawCmd::PopRoundedClip))
            .expect("table must emit PopRoundedClip");
        let td_fixed_fill = layout
            .display_list
            .iter()
            .position(|c| {
                matches!(c, DrawCmd::FillRect { color, .. } if *color == Color::rgb(90, 100, 110))
            })
            .expect("table fixed child FillRect");
        assert!(
            td_fixed_fill > pop_rounded,
            "table fixed child must be emitted after PopRoundedClip"
        );
    }

    #[test]
    fn flex_min_width_zero_column_shrink_col_basis_zero_and_sub_one_factor() {
        use css::style::{FlexDirection, FlexStyle};
        use css::{CompactLength, Display, Overflow};

        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);

        // 1. width: 300px; min-width: 0; flex-shrink: 1 with 250px child inside 150px flex container
        let f_row = dom.push_element(body, "div", &[]);
        let r_item = dom.push_element(f_row, "div", &[]);
        let r_inner = dom.push_element(r_item, "div", &[]);

        // 2. Column flex shrink: two 100px items in 150px overflow-y: auto column flex -> 75px each
        let f_col_s = dom.push_element(body, "div", &[]);
        let cs1 = dom.push_element(f_col_s, "div", &[]);
        let cs2 = dom.push_element(f_col_s, "div", &[]);

        // 3. Column flex-basis: 0; flex-grow: 1; height: 200px in 150px column flex -> 150px
        let f_col_b = dom.push_element(body, "div", &[]);
        let cb1 = dom.push_element(f_col_b, "div", &[]);

        // 4. < 1.0 flex-grow and flex-shrink factors
        let f_sub_g = dom.push_element(body, "div", &[]);
        let sg1 = dom.push_element(f_sub_g, "div", &[]);
        let f_sub_s = dom.push_element(body, "div", &[]);
        let ss1 = dom.push_element(f_sub_s, "div", &[]);

        dom.finalize_tree();

        let vp = Viewport {
            width: 800.0,
            height: 800.0,
        };
        let mut styles =
            compute_styles_from_css(&dom, &["body { margin: 0; }"], vp, InteractionState::default());

        // Case 1
        styles.box_style_mut(f_row).display = Display::Flex;
        styles.box_style_mut(f_row).width = CompactLength::px(150.0);
        styles.box_style_mut(r_item).width = CompactLength::px(300.0);
        styles.box_style_mut(r_item).min_width = CompactLength::ZERO;
        styles.set_flex_style(
            r_item,
            FlexStyle {
                flex_shrink: 1.0,
                ..Default::default()
            },
        );
        styles.box_style_mut(r_inner).width = CompactLength::px(250.0);
        styles.box_style_mut(r_inner).height = CompactLength::px(20.0);

        // Case 2
        styles.box_style_mut(f_col_s).display = Display::Flex;
        styles.box_style_mut(f_col_s).width = CompactLength::px(200.0);
        styles.box_style_mut(f_col_s).height = CompactLength::px(150.0);
        styles.box_style_mut(f_col_s).set_overflow_y(Overflow::Auto);
        styles.set_flex_style(
            f_col_s,
            FlexStyle {
                direction: FlexDirection::Column,
                ..Default::default()
            },
        );
        for cs in [cs1, cs2] {
            styles.box_style_mut(cs).height = CompactLength::px(100.0);
            styles.set_flex_style(
                cs,
                FlexStyle {
                    flex_shrink: 1.0,
                    ..Default::default()
                },
            );
        }

        // Case 3
        styles.box_style_mut(f_col_b).display = Display::Flex;
        styles.box_style_mut(f_col_b).width = CompactLength::px(200.0);
        styles.box_style_mut(f_col_b).height = CompactLength::px(150.0);
        styles.set_flex_style(
            f_col_b,
            FlexStyle {
                direction: FlexDirection::Column,
                ..Default::default()
            },
        );
        styles.box_style_mut(cb1).height = CompactLength::px(200.0);
        styles.set_flex_style(
            cb1,
            FlexStyle {
                flex_basis: CompactLength::ZERO,
                flex_grow: 1.0,
                ..Default::default()
            },
        );

        // Case 4
        styles.box_style_mut(f_sub_g).display = Display::Flex;
        styles.box_style_mut(f_sub_g).width = CompactLength::px(200.0);
        styles.set_flex_style(
            sg1,
            FlexStyle {
                flex_basis: CompactLength::px(100.0),
                flex_grow: 0.5,
                ..Default::default()
            },
        );
        styles.box_style_mut(f_sub_s).display = Display::Flex;
        styles.box_style_mut(f_sub_s).width = CompactLength::px(100.0);
        styles.set_flex_style(
            ss1,
            FlexStyle {
                flex_basis: CompactLength::px(200.0),
                flex_shrink: 0.5,
                ..Default::default()
            },
        );

        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
        let r1 = layout.rect_of(r_item);
        assert!(
            (r1[2] - 150.0).abs() < 0.5,
            "width:300px; min-width:0; flex-shrink:1 must shrink to 150px, got {r1:?}"
        );
        let rcs1 = layout.rect_of(cs1);
        let rcs2 = layout.rect_of(cs2);
        assert!(
            (rcs1[3] - 75.0).abs() < 0.5 && (rcs2[3] - 75.0).abs() < 0.5,
            "column flex shrink items must shrink to 75px each: cs1={rcs1:?}, cs2={rcs2:?}"
        );
        let rcb1 = layout.rect_of(cb1);
        assert!(
            (rcb1[3] - 150.0).abs() < 0.5,
            "flex-basis:0; flex-grow:1; height:200px in 150px col flex must resolve to 150px, got {rcb1:?}"
        );
        let rsg1 = layout.rect_of(sg1);
        assert!(
            (rsg1[2] - 150.0).abs() < 0.5,
            "flex-grow:0.5 in 200px (100px free) must grow by 50px to 150px, got {rsg1:?}"
        );
        let rss1 = layout.rect_of(ss1);
        assert!(
            (rss1[2] - 150.0).abs() < 0.5,
            "flex-shrink:0.5 in 100px (-100px free) must shrink by 50px to 150px, got {rss1:?}"
        );
    }

    #[test]
    fn grid_minmax_inf_auto_margin_explicit_placement_and_float_bfc_clearance() {
        use css::{BoxStyle, CompactLength, Display, Float, GridStyle, GridTrack};

        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);

        // 1. minmax(200px, 1fr) 1fr in 500px -> [250, 250]
        let g500 = dom.push_element(body, "div", &[]);
        let g500_a = dom.push_element(g500, "div", &[]);
        let g500_b = dom.push_element(g500, "div", &[]);

        // 2. minmax(200px, 1fr) 1fr in 250px -> [200, 50]
        let g250 = dom.push_element(body, "div", &[]);
        let g250_a = dom.push_element(g250, "div", &[]);
        let g250_b = dom.push_element(g250, "div", &[]);

        // 3. margin: 0 auto on width: auto grid item
        let g_center = dom.push_element(body, "div", &[]);
        let gc_item = dom.push_element(g_center, "div", &[]);
        dom.push_text(gc_item, "Hi");

        // 4. Explicit-before-auto placement: auto item before explicit col=1,row=1 item
        let g_order = dom.push_element(body, "div", &[]);
        let go_auto = dom.push_element(g_order, "div", &[]);
        let go_exp = dom.push_element(g_order, "div", &[]);

        // 5. Auto-width 500px grid beside 200px float in 600px container clears below float
        let wrap600 = dom.push_element(body, "div", &[]);
        let flt = dom.push_element(wrap600, "div", &[]);
        let g_bfc = dom.push_element(wrap600, "div", &[]);
        let g_bfc_1 = dom.push_element(g_bfc, "div", &[]);
        let g_bfc_2 = dom.push_element(g_bfc, "div", &[]);

        dom.finalize_tree();

        let vp = Viewport {
            width: 800.0,
            height: 800.0,
        };
        let mut styles =
            compute_styles_from_css(&dom, &["body { margin: 0; }"], vp, InteractionState::default());

        for (g, w) in [(g500, 500.0), (g250, 250.0)] {
            styles.box_style_mut(g).display = Display::Grid;
            styles.box_style_mut(g).width = CompactLength::px(w);
            styles.set_grid_style(
                g,
                GridStyle {
                    template_columns: vec![
                        GridTrack::MinMax(200.0, f32::INFINITY),
                        GridTrack::Fr(1.0),
                    ],
                    ..Default::default()
                },
            );
        }
        for it in [g500_a, g500_b, g250_a, g250_b] {
            styles.box_style_mut(it).height = CompactLength::px(20.0);
        }

        // Case 3
        styles.box_style_mut(g_center).display = Display::Grid;
        styles.box_style_mut(g_center).width = CompactLength::px(200.0);
        styles.set_grid_style(
            g_center,
            GridStyle {
                template_columns: vec![GridTrack::Px(200.0)],
                ..Default::default()
            },
        );
        styles.box_style_mut(gc_item).margin[BoxStyle::LEFT] = CompactLength::AUTO;
        styles.box_style_mut(gc_item).margin[BoxStyle::RIGHT] = CompactLength::AUTO;

        // Case 4
        styles.box_style_mut(g_order).display = Display::Grid;
        styles.box_style_mut(g_order).width = CompactLength::px(200.0);
        styles.set_grid_style(
            g_order,
            GridStyle {
                template_columns: vec![GridTrack::Px(100.0), GridTrack::Px(100.0)],
                ..Default::default()
            },
        );
        styles.box_style_mut(go_auto).height = CompactLength::px(20.0);
        styles.box_style_mut(go_exp).height = CompactLength::px(20.0);
        styles.set_grid_style(
            go_exp,
            GridStyle {
                column_start: Some(1),
                column_end: Some(2),
                row_start: Some(1),
                row_end: Some(2),
                ..Default::default()
            },
        );

        // Case 5
        styles.box_style_mut(wrap600).width = CompactLength::px(600.0);
        styles.box_style_mut(flt).float = Float::Left;
        styles.box_style_mut(flt).width = CompactLength::px(200.0);
        styles.box_style_mut(flt).height = CompactLength::px(80.0);
        styles.box_style_mut(g_bfc).display = Display::Grid;
        styles.set_grid_style(
            g_bfc,
            GridStyle {
                template_columns: vec![GridTrack::Px(250.0), GridTrack::Px(250.0)],
                ..Default::default()
            },
        );
        styles.box_style_mut(g_bfc_1).height = CompactLength::px(30.0);
        styles.box_style_mut(g_bfc_2).height = CompactLength::px(30.0);

        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let r500a = layout.rect_of(g500_a);
        let r500b = layout.rect_of(g500_b);
        assert!(
            (r500a[2] - 250.0).abs() < 0.5 && (r500b[2] - 250.0).abs() < 0.5,
            "minmax(200px, 1fr) 1fr in 500px must be [250, 250]: a={r500a:?}, b={r500b:?}"
        );
        let r250a = layout.rect_of(g250_a);
        let r250b = layout.rect_of(g250_b);
        assert!(
            (r250a[2] - 200.0).abs() < 0.5 && (r250b[2] - 50.0).abs() < 0.5,
            "minmax(200px, 1fr) 1fr in 250px must be [200, 50]: a={r250a:?}, b={r250b:?}"
        );

        let rgc = layout.rect_of(gc_item);
        let expected_x = (200.0 - rgc[2]) * 0.5;
        assert!(
            (rgc[0] - expected_x).abs() < 1.0 && rgc[0] > 50.0,
            "margin: 0 auto on width:auto grid item must center around x={expected_x}, got {rgc:?}"
        );

        let r_auto = layout.rect_of(go_auto);
        let r_exp = layout.rect_of(go_exp);
        assert!(
            (r_exp[0] - 0.0).abs() < 0.5 && (r_auto[0] - 100.0).abs() < 0.5,
            "explicit item must claim (0,0) and auto item move to (100,0): exp={r_exp:?}, auto={r_auto:?}"
        );

        let r_flt = layout.rect_of(flt);
        let r_gbfc = layout.rect_of(g_bfc);
        assert!(
            r_gbfc[1] >= r_flt[1] + r_flt[3] - 0.5,
            "500px auto-width grid must clear below 200px float in 600px container: flt={r_flt:?}, g_bfc={r_gbfc:?}"
        );
    }

    #[test]
    fn display_contents_inline_pseudo_before_after_stays_on_same_line() {
        use css::{BoxStyle, Display, PseudoElementStyle};

        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let blk = dom.push_element(body, "div", &[]);
        let sp = dom.push_element(blk, "span", &[]);
        dom.push_text(sp, "hello");
        dom.finalize_tree();

        let vp = Viewport {
            width: 300.0,
            height: 300.0,
        };
        let mut styles =
            compute_styles_from_css(&dom, &["body { margin: 0; }"], vp, InteractionState::default());
        styles.box_style_mut(blk).width = css::CompactLength::px(300.0);
        styles.box_style_mut(sp).display = Display::Contents;
        styles.before_styles.insert(
            sp,
            PseudoElementStyle {
                content: "[".to_string(),
                box_style: BoxStyle::default(),
                inherited: *styles.inherited(sp),
                ..Default::default()
            },
        );
        styles.after_styles.insert(
            sp,
            PseudoElementStyle {
                content: "]".to_string(),
                box_style: BoxStyle::default(),
                inherited: *styles.inherited(sp),
                ..Default::default()
            },
        );

        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
        let texts: Vec<(f32, f32, &str)> = layout
            .display_list
            .iter()
            .filter_map(|c| match c {
                DrawCmd::DrawText { x, y, text, .. } => Some((*x, *y, text.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            texts,
            vec![(0.0, 0.0, "[hello]")],
            "inline pseudos on display:contents must coalesce on the same line: {texts:?}"
        );
    }

    #[test]
    fn inline_gap_split_and_pre_wrap_word_and_space_wrapping() {
        use css::{CompactLength, OverflowWrap, TextWrapStyle, WhiteSpace};

        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);

        // 1. InlineFC cur_w + lead_w split: padding-left 40px + "abcdefghij" in 98px with overflow-wrap: anywhere
        let p_gap = dom.push_element(body, "div", &[]);
        let sp_gap = dom.push_element(p_gap, "span", &[]);
        dom.push_text(sp_gap, "abcdefghij");

        // 2. PreFC white-space: pre-wrap word boundary: <span>hello </span><span>worldwide</span> in 80px
        let pre_wrap = dom.push_element(body, "div", &[]);
        let pw1 = dom.push_element(pre_wrap, "span", &[]);
        dom.push_text(pw1, "hello ");
        let pw2 = dom.push_element(pre_wrap, "span", &[]);
        dom.push_text(pw2, "worldwide");

        // 3. InlineFC white-space: pre-wrap long space run inside block with block sibling
        let inl_wrap = dom.push_element(body, "div", &[]);
        let iw_span = dom.push_element(inl_wrap, "span", &[]);
        dom.push_text(iw_span, "aa          bb");
        let iw_blk = dom.push_element(inl_wrap, "div", &[]);
        dom.push_text(iw_blk, "after");

        dom.finalize_tree();

        let vp = Viewport {
            width: 400.0,
            height: 600.0,
        };
        let mut styles =
            compute_styles_from_css(&dom, &["body { margin: 0; }"], vp, InteractionState::default());

        // Case 1
        styles.box_style_mut(p_gap).width = CompactLength::px(98.0);
        styles.set_text_wrap(
            p_gap,
            TextWrapStyle {
                overflow_wrap: OverflowWrap::Anywhere,
                ..Default::default()
            },
        );
        styles.box_style_mut(sp_gap).padding[css::BoxStyle::LEFT] = CompactLength::px(40.0);

        // Case 2
        styles.box_style_mut(pre_wrap).width = CompactLength::px(90.0);
        styles.inherited[pre_wrap.index()].white_space = WhiteSpace::PreWrap;
        for d in dom.descendants(pre_wrap) {
            styles.inherited[d.index()].white_space = WhiteSpace::PreWrap;
        }

        // Case 3
        styles.box_style_mut(inl_wrap).width = CompactLength::px(60.0);
        styles.inherited[iw_span.index()].white_space = WhiteSpace::PreWrap;
        for d in dom.descendants(iw_span) {
            styles.inherited[d.index()].white_space = WhiteSpace::PreWrap;
        }

        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let r_pgap = layout.rect_of(p_gap);
        assert!(
            r_pgap[3] >= 35.0,
            "padding-left: 40px + abcdefghij in 98px must wrap onto >= 2 lines, got {r_pgap:?}"
        );

        let has_intact_worldwide = layout
            .display_list
            .iter()
            .any(|c| matches!(c, DrawCmd::DrawText { text, .. } if text == "worldwide"));
        assert!(
            has_intact_worldwide,
            "pre-wrap must wrap at word boundary keeping 'worldwide' intact"
        );

        let r_iw_blk = layout.rect_of(iw_blk);
        let r_iw = layout.rect_of(inl_wrap);
        assert!(
            r_iw_blk[1] - r_iw[1] >= 35.0,
            "InlineFC pre-wrap long space run in 60px must wrap onto >= 2 lines: iw={r_iw:?}, blk={r_iw_blk:?}"
        );
    }

    #[test]
    fn flex_and_grid_align_items_stretch_updates_push_clip() {
        use css::style::{AlignItems, FlexStyle};
        use css::{CompactLength, Display, GridStyle, GridTrack, Overflow};

        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);

        let flex = dom.push_element(body, "div", &[]);
        let f_child = dom.push_element(flex, "div", &[]);
        dom.push_text(f_child, "A");

        let grid = dom.push_element(body, "div", &[]);
        let g_child = dom.push_element(grid, "div", &[]);
        dom.push_text(g_child, "B");

        dom.finalize_tree();

        let vp = Viewport {
            width: 400.0,
            height: 400.0,
        };
        let mut styles =
            compute_styles_from_css(&dom, &["body { margin: 0; }"], vp, InteractionState::default());

        styles.box_style_mut(flex).display = Display::Flex;
        styles.box_style_mut(flex).width = CompactLength::px(200.0);
        styles.box_style_mut(flex).height = CompactLength::px(100.0);
        styles.set_flex_style(
            flex,
            FlexStyle {
                align_items: AlignItems::Stretch,
                ..Default::default()
            },
        );
        styles.box_style_mut(f_child).overflow = Overflow::Hidden;
        styles.box_style_mut(f_child).width = CompactLength::px(50.0);

        styles.box_style_mut(grid).display = Display::Grid;
        styles.box_style_mut(grid).width = CompactLength::px(200.0);
        styles.box_style_mut(grid).height = CompactLength::px(100.0);
        styles.set_grid_style(
            grid,
            GridStyle {
                template_columns: vec![GridTrack::Px(100.0)],
                template_rows: vec![GridTrack::Px(100.0)],
                ..Default::default()
            },
        );
        styles.set_flex_style(
            grid,
            FlexStyle {
                align_items: AlignItems::Stretch,
                ..Default::default()
            },
        );
        styles.box_style_mut(g_child).overflow = Overflow::Hidden;

        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
        let stretched_clips: Vec<[f32; 4]> = layout
            .display_list
            .iter()
            .filter_map(|c| match c {
                DrawCmd::PushClip { rect } if (rect[3] - 100.0).abs() < 0.5 => Some(*rect),
                _ => None,
            })
            .collect();
        assert_eq!(
            stretched_clips.len(),
            2,
            "both flex and grid AlignItems::Stretch must stretch child PushClip height to 100px: {:?}",
            layout.display_list
        );
    }

    #[test]
    fn table_relative_and_sticky_translate_table_and_abs_but_not_fixed() {
        use css::style::InsetStyle;
        use css::{BoxStyle, Color, CompactLength, Position};

        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);

        let tbl_rel = dom.push_element(body, "table", &[]);
        let tr1 = dom.push_element(tbl_rel, "tr", &[]);
        let td1 = dom.push_element(tr1, "td", &[]);
        let abs_in_rel = dom.push_element(td1, "div", &[]);
        let fix_in_rel = dom.push_element(td1, "div", &[]);

        let tbl_sticky = dom.push_element(body, "table", &[]);
        let tr2 = dom.push_element(tbl_sticky, "tr", &[]);
        let td2 = dom.push_element(tr2, "td", &[]);
        let abs_in_sticky = dom.push_element(td2, "div", &[]);
        let fix_in_sticky = dom.push_element(td2, "div", &[]);

        dom.finalize_tree();

        let vp = Viewport {
            width: 800.0,
            height: 600.0,
        };
        let mut styles =
            compute_styles_from_css(&dom, &["body { margin: 0; }"], vp, InteractionState::default());

        let set_inset = |styles: &mut StyleTable, node: NodeId, top: f32, left: f32| {
            let mut ins = InsetStyle::default();
            ins.offsets[BoxStyle::TOP] = CompactLength::px(top);
            ins.offsets[BoxStyle::LEFT] = CompactLength::px(left);
            styles.set_inset_style(node, ins);
        };

        styles.box_style_mut(tbl_rel).position = Position::Relative;
        styles.box_style_mut(tbl_rel).width = CompactLength::px(200.0);
        styles.box_style_mut(td1).height = CompactLength::px(40.0);
        set_inset(&mut styles, tbl_rel, 50.0, 40.0);

        for a in [abs_in_rel, abs_in_sticky] {
            let bs = styles.box_style_mut(a);
            bs.position = Position::Absolute;
            bs.width = CompactLength::px(30.0);
            bs.height = CompactLength::px(30.0);
            set_inset(&mut styles, a, 10.0, 20.0);
        }
        for f in [fix_in_rel, fix_in_sticky] {
            let bs = styles.box_style_mut(f);
            bs.position = Position::Fixed;
            bs.width = CompactLength::px(30.0);
            bs.height = CompactLength::px(30.0);
            bs.background_color = Color::rgb(12, 34, 56);
            set_inset(&mut styles, f, 10.0, 20.0);
        }

        styles.box_style_mut(tbl_sticky).position = Position::Sticky;
        styles.box_style_mut(tbl_sticky).width = CompactLength::px(200.0);
        styles.box_style_mut(td2).height = CompactLength::px(40.0);
        set_inset(&mut styles, tbl_sticky, 200.0, 25.0);

        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let r_rel = layout.rect_of(tbl_rel);
        assert!(
            (r_rel[0] - 40.0).abs() < 0.5 && (r_rel[1] - 50.0).abs() < 0.5,
            "relative table must shift to [40, 50], got {r_rel:?}"
        );
        let r_abs_rel = layout.rect_of(abs_in_rel);
        assert!(
            (r_abs_rel[0] - 60.0).abs() < 0.5 && (r_abs_rel[1] - 60.0).abs() < 0.5,
            "abs child inside relative table must shift to [60, 60], got {r_abs_rel:?}"
        );
        let r_fix_rel = layout.rect_of(fix_in_rel);
        assert!(
            (r_fix_rel[0] - 20.0).abs() < 0.5 && (r_fix_rel[1] - 10.0).abs() < 0.5,
            "fixed child inside relative table must stay at [20, 10], got {r_fix_rel:?}"
        );

        let r_sticky = layout.rect_of(tbl_sticky);
        assert!(
            (r_sticky[0] - 25.0).abs() < 0.5 && (r_sticky[1] - 200.0).abs() < 0.5,
            "sticky table must clamp to [25, 200], got {r_sticky:?}"
        );
        let r_abs_sticky = layout.rect_of(abs_in_sticky);
        assert!(
            (r_abs_sticky[0] - 45.0).abs() < 0.5 && (r_abs_sticky[1] - 210.0).abs() < 0.5,
            "abs child inside sticky table must shift to [45, 210], got {r_abs_sticky:?}"
        );
        let r_fix_sticky = layout.rect_of(fix_in_sticky);
        assert!(
            (r_fix_sticky[0] - 20.0).abs() < 0.5 && (r_fix_sticky[1] - 10.0).abs() < 0.5,
            "fixed child inside sticky table must stay at [20, 10], got {r_fix_sticky:?}"
        );
    }

    #[test]
    fn table_rowspan_expands_final_row_patches_bg_border_outline_and_valign() {
        use css::{BorderStyle, Color, CompactLength, OutlineStyleData, VerticalAlign};

        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);

        let tbl = dom.push_element(body, "table", &[]);
        let tr1 = dom.push_element(tbl, "tr", &[]);
        let rs_td = dom.push_element(tr1, "td", &[("rowspan", "2")]);
        let tall = dom.push_element(rs_td, "div", &[]);
        let r1c2 = dom.push_element(tr1, "td", &[]);
        dom.push_text(r1c2, "R1C2");
        let tr2 = dom.push_element(tbl, "tr", &[]);
        let r2c2 = dom.push_element(tr2, "td", &[]);
        dom.push_text(r2c2, "R2C2");
        let after_tbl = dom.push_element(body, "div", &[]);
        dom.push_text(after_tbl, "After");

        // Second table testing vertical-align: bottom across a tall 2-row span
        let tbl_va = dom.push_element(body, "table", &[]);
        let va_tr1 = dom.push_element(tbl_va, "tr", &[]);
        let va_td = dom.push_element(va_tr1, "td", &[("rowspan", "2")]);
        dom.push_text(va_td, "BOT");
        let va_r1c2 = dom.push_element(va_tr1, "td", &[]);
        let va_b1 = dom.push_element(va_r1c2, "div", &[]);
        let va_tr2 = dom.push_element(tbl_va, "tr", &[]);
        let va_r2c2 = dom.push_element(va_tr2, "td", &[]);
        let va_b2 = dom.push_element(va_r2c2, "div", &[]);

        dom.finalize_tree();

        let vp = Viewport {
            width: 600.0,
            height: 600.0,
        };
        let mut styles = compute_styles_from_css(
            &dom,
            &["body { margin: 0; } table { border-collapse: collapse; }"],
            vp,
            InteractionState::default(),
        );

        styles.box_style_mut(tbl).width = CompactLength::px(200.0);
        styles.box_style_mut(tall).height = CompactLength::px(100.0);
        styles.box_style_mut(rs_td).background_color = Color::rgb(255, 200, 200);
        styles.box_style_mut(rs_td).border_color = Color::rgb(200, 0, 0);
        styles.box_style_mut(rs_td).border_style = [BorderStyle::Solid; 4];
        styles.box_style_mut(rs_td).border_width_qpx = [4; 4];
        styles.set_outline(
            rs_td,
            OutlineStyleData {
                width: 2.0,
                style: BorderStyle::Solid,
                color: Color::rgb(0, 180, 0),
                offset: 0.0,
            },
        );
        styles.box_style_mut(after_tbl).height = CompactLength::px(20.0);

        styles.box_style_mut(tbl_va).width = CompactLength::px(200.0);
        styles.box_style_mut(va_td).vertical_align = VerticalAlign::Bottom;
        styles.box_style_mut(va_b1).height = CompactLength::px(50.0);
        styles.box_style_mut(va_b2).height = CompactLength::px(50.0);

        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let r_tbl = layout.rect_of(tbl);
        let r_rs = layout.rect_of(rs_td);
        let r_after = layout.rect_of(after_tbl);
        assert!(
            r_rs[3] >= 100.0,
            "rowspan=2 td height must be >= 100, got {r_rs:?}"
        );
        assert!(
            r_tbl[3] >= 100.0,
            "table height with rowspan=2 must be >= 100, got {r_tbl:?}"
        );
        assert!(
            r_after[1] >= r_tbl[1] + 100.0 - 0.5,
            "sibling after rowspan=2 table must not overlap: tbl={r_tbl:?}, after={r_after:?}"
        );

        let fill_h = layout.display_list.iter().find_map(|c| match c {
            DrawCmd::FillRect { rect, color, .. } if *color == Color::rgb(255, 200, 200) => {
                Some(rect[3])
            }
            _ => None,
        });
        assert!(
            fill_h.is_some_and(|h| h >= 100.0),
            "rowspan=2 FillRect height must be >= 100, got {fill_h:?}"
        );
        let border_h = layout.display_list.iter().find_map(|c| match c {
            DrawCmd::BorderRect { rect, color, .. } if *color == Color::rgb(200, 0, 0) => {
                Some(rect[3])
            }
            _ => None,
        });
        assert!(
            border_h.is_some_and(|h| h >= 100.0),
            "rowspan=2 BorderRect height must be >= 100, got {border_h:?}"
        );
        let outline_h = layout.display_list.iter().find_map(|c| match c {
            DrawCmd::OutlineRect { rect, color, .. } if *color == Color::rgb(0, 180, 0) => {
                Some(rect[3])
            }
            _ => None,
        });
        assert!(
            outline_h.is_some_and(|h| h >= 100.0),
            "rowspan=2 OutlineRect height must be >= 100, got {outline_h:?}"
        );

        let r_va_td = layout.rect_of(va_td);
        let bot_y = layout
            .display_list
            .iter()
            .find_map(|c| match c {
                DrawCmd::DrawText { y, text, .. } if text == "BOT" => Some(*y),
                _ => None,
            })
            .expect("BOT text must be emitted");
        assert!(
            bot_y >= r_va_td[1] + 70.0,
            "vertical-align: bottom on rowspan=2 cell must align text near bottom: va_td={r_va_td:?}, bot_y={bot_y}"
        );
    }

    #[test]
    fn fixed_layer_bubbles_above_later_normal_flow_siblings_and_respects_z_index_sc() {
        use css::style::InsetStyle;
        use css::{BoxStyle, Color, CompactLength, Display, Overflow, Position, PseudoElementStyle};

        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);

        // Case 1: earlier rounded-clip block with inline ::before fixed + child fixed,
        // followed by later normal-flow tall block.
        let scrolled_off = dom.push_element(body, "div", &[]);
        let inner_span = dom.push_element(scrolled_off, "span", &[]);
        let fixed_child = dom.push_element(scrolled_off, "div", &[]);
        let tall_sib = dom.push_element(body, "div", &[]);

        // Case 2: positioned z-index: 1 stacking context with fixed (z-index: 99) before z-index: 2 sibling.
        let sc_z1 = dom.push_element(body, "div", &[]);
        let fixed_trapped = dom.push_element(sc_z1, "div", &[]);
        let sib_z2 = dom.push_element(body, "div", &[]);

        dom.finalize_tree();

        let vp = Viewport {
            width: 400.0,
            height: 400.0,
        };
        let mut styles =
            compute_styles_from_css(&dom, &["body { margin: 0; }"], vp, InteractionState::default());

        let set_inset = |styles: &mut StyleTable, node: NodeId, top: f32, left: f32| {
            let mut ins = InsetStyle::default();
            ins.offsets[BoxStyle::TOP] = CompactLength::px(top);
            ins.offsets[BoxStyle::LEFT] = CompactLength::px(left);
            styles.set_inset_style(node, ins);
        };

        styles.box_style_mut(scrolled_off).overflow = Overflow::Hidden;
        styles.box_style_mut(scrolled_off).border_radius = [12; 4];
        styles.box_style_mut(scrolled_off).height = CompactLength::px(100.0);

        let mut before_style = PseudoElementStyle::default();
        before_style.box_style.display = Display::Block;
        before_style.box_style.position = Position::Fixed;
        before_style.box_style.width = CompactLength::px(40.0);
        before_style.box_style.height = CompactLength::px(40.0);
        before_style.box_style.background_color = Color::rgb(0, 0, 220);
        let mut b_ins = InsetStyle::default();
        b_ins.offsets[BoxStyle::TOP] = CompactLength::px(10.0);
        b_ins.offsets[BoxStyle::LEFT] = CompactLength::px(80.0);
        before_style.insets = Some(b_ins);
        styles.before_styles.insert(inner_span, before_style);

        styles.box_style_mut(fixed_child).position = Position::Fixed;
        styles.box_style_mut(fixed_child).width = CompactLength::px(30.0);
        styles.box_style_mut(fixed_child).height = CompactLength::px(30.0);
        styles.box_style_mut(fixed_child).background_color = Color::rgb(0, 200, 0);
        set_inset(&mut styles, fixed_child, 20.0, 20.0);

        styles.box_style_mut(tall_sib).height = CompactLength::px(500.0);
        styles.box_style_mut(tall_sib).background_color = Color::rgb(230, 230, 230);

        styles.box_style_mut(sc_z1).position = Position::Relative;
        styles.box_style_mut(sc_z1).height = CompactLength::px(20.0);
        styles.set_z_index(sc_z1, Some(1));

        styles.box_style_mut(fixed_trapped).position = Position::Fixed;
        styles.box_style_mut(fixed_trapped).width = CompactLength::px(20.0);
        styles.box_style_mut(fixed_trapped).height = CompactLength::px(20.0);
        styles.box_style_mut(fixed_trapped).background_color = Color::rgb(10, 10, 10);
        styles.set_z_index(fixed_trapped, Some(99));
        set_inset(&mut styles, fixed_trapped, 0.0, 0.0);

        styles.box_style_mut(sib_z2).position = Position::Relative;
        styles.box_style_mut(sib_z2).height = CompactLength::px(20.0);
        styles.box_style_mut(sib_z2).background_color = Color::rgb(200, 50, 50);
        styles.set_z_index(sib_z2, Some(2));

        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let find_fill = |c: Color| {
            layout
                .display_list
                .iter()
                .position(|cmd| matches!(cmd, DrawCmd::FillRect { color, .. } if *color == c))
        };
        let tall_pos = find_fill(Color::rgb(230, 230, 230)).expect("tall_sib FillRect");
        let before_pos = find_fill(Color::rgb(0, 0, 220)).expect("inline ::before fixed FillRect");
        let fixed_pos = find_fill(Color::rgb(0, 200, 0)).expect("fixed_child FillRect");
        assert!(
            before_pos > tall_pos && fixed_pos > tall_pos,
            "fixed elements inside earlier normal-flow container must paint AFTER later normal-flow sibling: tall={tall_pos}, before={before_pos}, fixed={fixed_pos}"
        );

        let trapped_pos = find_fill(Color::rgb(10, 10, 10)).expect("trapped fixed FillRect");
        let z2_pos = find_fill(Color::rgb(200, 50, 50)).expect("sib_z2 FillRect");
        assert!(
            trapped_pos < z2_pos,
            "fixed inside z-index: 1 stacking context must paint BEFORE z-index: 2 sibling: trapped={trapped_pos}, z2={z2_pos}"
        );
    }

    #[test]
    fn table_display_contents_tbody_and_tr_preserves_before_and_after_pseudos() {
        use css::{Display, PseudoElementStyle};

        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);

        let tbl = dom.push_element(body, "table", &[]);
        let tbody_dc = dom.push_element(tbl, "tbody", &[]);
        let tr_dc = dom.push_element(tbody_dc, "tr", &[]);
        let td = dom.push_element(tr_dc, "td", &[]);
        dom.push_text(td, "Cell");

        dom.finalize_tree();

        let vp = Viewport {
            width: 400.0,
            height: 400.0,
        };
        let mut styles =
            compute_styles_from_css(&dom, &["body { margin: 0; }"], vp, InteractionState::default());

        styles.box_style_mut(tbody_dc).display = Display::Contents;
        styles.box_style_mut(tr_dc).display = Display::Contents;

        let pre_pseudo = PseudoElementStyle {
            content: "PRE".to_string(),
            ..Default::default()
        };
        styles.before_styles.insert(tr_dc, pre_pseudo);

        let post_pseudo = PseudoElementStyle {
            content: "POST".to_string(),
            ..Default::default()
        };
        styles.after_styles.insert(tr_dc, post_pseudo);

        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
        let texts: Vec<&str> = layout
            .display_list
            .iter()
            .filter_map(|c| match c {
                DrawCmd::DrawText { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        // Inline runs paint above table content (CSS 2.1 Appendix E), so only the set matters.
        let mut sorted = texts.clone();
        sorted.sort_unstable();
        assert_eq!(
            sorted,
            vec!["Cell", "POST", "PRE"],
            "display: contents in table/tbody/tr must preserve ::before and ::after: {texts:?}"
        );
    }

    #[test]
    fn inline_ellipsis_works_when_first_item_inside_display_contents() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);

        let box_div = dom.push_element(body, "div", &[("class", "ell")]);
        let dc_span = dom.push_element(box_div, "span", &[("class", "dc")]);
        dom.push_text(dc_span, "FirstPart");
        let tail_span = dom.push_element(box_div, "span", &[]);
        dom.push_text(tail_span, "SecondLongPartOverflowing");

        dom.finalize_tree();

        let vp = Viewport {
            width: 400.0,
            height: 400.0,
        };
        let styles = compute_styles_from_css(
            &dom,
            &[
                "body { margin: 0; }",
                ".ell { width: 120px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }",
                ".dc { display: contents; }",
            ],
            vp,
            InteractionState::default(),
        );

        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
        let texts: Vec<&str> = layout
            .display_list
            .iter()
            .filter_map(|c| match c {
                DrawCmd::DrawText { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            texts.iter().any(|t| t.ends_with("...")),
            "text-overflow: ellipsis must truncate when first flattened item is inside display: contents, got {texts:?}"
        );
    }

    #[test]
    fn flex_and_grid_stretch_does_not_mutate_inner_child_outline() {
        use css::style::{AlignItems, FlexStyle};
        use css::{BorderStyle, Color, CompactLength, Display, GridStyle, GridTrack, OutlineStyleData};

        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);

        // Flex case: outer item has red outline, inner child has exact same 80x20 box + blue outline.
        let flex = dom.push_element(body, "div", &[]);
        let f_item = dom.push_element(flex, "div", &[]);
        let f_inner = dom.push_element(f_item, "div", &[]);

        // Grid case: outer item has NO outline, inner child has 80x20 box + green outline.
        let grid = dom.push_element(body, "div", &[]);
        let g_item = dom.push_element(grid, "div", &[]);
        let g_inner = dom.push_element(g_item, "div", &[]);

        dom.finalize_tree();

        let vp = Viewport {
            width: 400.0,
            height: 400.0,
        };
        let mut styles =
            compute_styles_from_css(&dom, &["body { margin: 0; }"], vp, InteractionState::default());

        styles.box_style_mut(flex).display = Display::Flex;
        styles.box_style_mut(flex).width = CompactLength::px(200.0);
        styles.box_style_mut(flex).height = CompactLength::px(100.0);
        styles.set_flex_style(
            flex,
            FlexStyle {
                align_items: AlignItems::Stretch,
                ..Default::default()
            },
        );
        styles.box_style_mut(f_item).width = CompactLength::px(80.0);
        styles.set_outline(
            f_item,
            OutlineStyleData {
                width: 2.0,
                style: BorderStyle::Solid,
                color: Color::rgb(255, 0, 0),
                offset: 0.0,
            },
        );
        styles.box_style_mut(f_inner).height = CompactLength::px(20.0);
        styles.set_outline(
            f_inner,
            OutlineStyleData {
                width: 2.0,
                style: BorderStyle::Solid,
                color: Color::rgb(0, 0, 255),
                offset: 0.0,
            },
        );

        styles.box_style_mut(grid).display = Display::Grid;
        styles.box_style_mut(grid).width = CompactLength::px(200.0);
        styles.box_style_mut(grid).height = CompactLength::px(100.0);
        styles.set_grid_style(
            grid,
            GridStyle {
                template_columns: vec![GridTrack::Px(80.0)],
                template_rows: vec![GridTrack::Px(100.0)],
                ..Default::default()
            },
        );
        styles.set_flex_style(
            grid,
            FlexStyle {
                align_items: AlignItems::Stretch,
                ..Default::default()
            },
        );
        styles.box_style_mut(g_inner).height = CompactLength::px(20.0);
        styles.set_outline(
            g_inner,
            OutlineStyleData {
                width: 2.0,
                style: BorderStyle::Solid,
                color: Color::rgb(0, 200, 0),
                offset: 0.0,
            },
        );

        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let find_outline_h = |c: Color| {
            layout.display_list.iter().find_map(|cmd| match cmd {
                DrawCmd::OutlineRect { rect, color, .. } if *color == c => Some(rect[3]),
                _ => None,
            })
        };
        assert_eq!(
            find_outline_h(Color::rgb(255, 0, 0)),
            Some(100.0),
            "flex stretched item's own red outline must stretch to 100px"
        );
        assert_eq!(
            find_outline_h(Color::rgb(0, 0, 255)),
            Some(20.0),
            "inner child's blue outline must remain 20px"
        );
        assert_eq!(
            find_outline_h(Color::rgb(0, 200, 0)),
            Some(20.0),
            "inner child's green outline inside un-outlined grid item must remain 20px"
        );
    }

    #[test]
    fn is_pseudo_rendered_treats_auto_min_dimensions_as_unrendered_when_empty() {
        use css::{CompactLength, PseudoElementStyle};

        let mut p = PseudoElementStyle::default();
        p.box_style.min_width = CompactLength::AUTO;
        p.box_style.min_height = CompactLength::AUTO;
        assert!(
            !crate::pseudo::is_pseudo_rendered(&p),
            "empty ::before/::after with min-width/height: auto must not be rendered"
        );

        p.box_style.min_width = CompactLength::px(10.0);
        assert!(
            crate::pseudo::is_pseudo_rendered(&p),
            "empty ::before/::after with explicit non-zero min-width must be rendered"
        );
    }

    #[test]
    fn block_simple_inline_with_pseudo_after_uses_inline_stacking_key() {
        use css::{Color, Position};

        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let host = dom.push_element(body, "div", &[("id", "host")]);
        let dc_wrap = dom.push_element(host, "span", &[("class", "dc")]);
        let span_hi = dom.push_element(dc_wrap, "span", &[("class", "hi")]);
        dom.push_text(span_hi, "Hi");
        dom.finalize_tree();

        let vp = Viewport {
            width: 800.0,
            height: 600.0,
        };
        let mut styles = compute_styles_from_css(
            &dom,
            &[
                "body { margin: 0; }",
                "#host { position: relative; width: 200px; height: 60px; }",
                "#host::before { content: \"\"; display: block; position: absolute; z-index: 1; width: 60px; height: 30px; background: rgb(0, 0, 200); }",
                "#host::after { content: \"x\"; display: inline; }",
                ".dc { display: contents; }",
                ".hi { display: inline-block; position: relative; z-index: 10; width: 60px; height: 30px; background: rgb(200, 0, 0); }",
            ],
            vp,
            InteractionState::default(),
        );

        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
        let rect_colors: Vec<Color> = layout
            .display_list
            .iter()
            .filter_map(|cmd| match cmd {
                DrawCmd::FillRect { color, .. } => Some(*color),
                _ => None,
            })
            .collect();
        let blue_pos = rect_colors.iter().position(|&c| c == Color::rgb(0, 0, 200));
        let red_pos = rect_colors.iter().position(|&c| c == Color::rgb(200, 0, 0));
        assert!(
            matches!((blue_pos, red_pos), (Some(b), Some(r)) if b < r),
            "z-index: 10 inline-block in simple_inline block must paint AFTER z-index: 1 ::before, got {:?}",
            rect_colors
        );

        // Also verify against position: fixed; z-index: auto (layer=1, z=0) inside host SC
        styles.set_z_index(host, Some(1));
        let bp = styles.before_styles.get_mut(&host).expect("::before style");
        bp.box_style.position = Position::Fixed;
        bp.z_index = None;
        let layout_fixed = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
        let rect_colors_fixed: Vec<Color> = layout_fixed
            .display_list
            .iter()
            .filter_map(|cmd| match cmd {
                DrawCmd::FillRect { color, .. } => Some(*color),
                _ => None,
            })
            .collect();
        let blue_pos = rect_colors_fixed
            .iter()
            .position(|&c| c == Color::rgb(0, 0, 200));
        let red_pos = rect_colors_fixed
            .iter()
            .position(|&c| c == Color::rgb(200, 0, 0));
        assert!(
            matches!((blue_pos, red_pos), (Some(b), Some(r)) if b < r),
            "z-index: 10 inline-block in simple_inline block must paint AFTER fixed z:auto ::before, got {:?}",
            rect_colors_fixed
        );
    }

    #[test]
    fn deferred_fixed_sorts_by_z_index_inside_rel_sticky_clipped_and_table_stacking_contexts() {
        use css::style::InsetStyle;
        use css::{CompactLength, Display, GridStyle, GridTrack, Overflow, Position};

        let vp = Viewport {
            width: 800.0,
            height: 600.0,
        };

        let run_case = |display: Display,
                        position: Position,
                        sc_z: Option<i32>,
                        opacity: u8,
                        overflow: Overflow,
                        fixed_z: Option<i32>,
                        sib_pos: Position,
                        sib_z: Option<i32>,
                        use_table_cell: bool| {
            let mut dom = DomArena::new();
            let doc = dom.push_document();
            let html = dom.push_element(doc, "html", &[]);
            let body = dom.push_element(html, "body", &[]);
            let container = dom.push_element(
                body,
                if use_table_cell { "table" } else { "div" },
                &[],
            );
            let (fixed_el, sib_el) = if use_table_cell {
                let tr = dom.push_element(container, "tr", &[]);
                let td = dom.push_element(tr, "td", &[]);
                (
                    dom.push_element(td, "div", &[]),
                    dom.push_element(td, "div", &[]),
                )
            } else {
                (
                    dom.push_element(container, "div", &[]),
                    dom.push_element(container, "div", &[]),
                )
            };
            dom.finalize_tree();

            let mut styles = compute_styles_from_css(
                &dom,
                &["body { margin: 0; }"],
                vp,
                InteractionState::default(),
            );
            styles.box_style_mut(container).display = display;
            styles.box_style_mut(container).position = position;
            styles.box_style_mut(container).width = CompactLength::px(100.0);
            styles.box_style_mut(container).height = CompactLength::px(100.0);
            styles.box_style_mut(container).opacity = opacity;
            styles.box_style_mut(container).overflow = overflow;
            styles.set_z_index(container, sc_z);
            if display == Display::Grid {
                styles.set_grid_style(
                    container,
                    GridStyle {
                        template_columns: vec![GridTrack::Px(100.0)],
                        ..Default::default()
                    },
                );
            }
            let set_inset = |styles: &mut StyleTable, node: NodeId, top: f32, left: f32| {
                let mut ins = InsetStyle::default();
                ins.offsets[css::BoxStyle::TOP] = CompactLength::px(top);
                ins.offsets[css::BoxStyle::LEFT] = CompactLength::px(left);
                styles.set_inset_style(node, ins);
            };
            if position == Position::Relative {
                set_inset(&mut styles, container, 10.0, 10.0);
            } else if position == Position::Sticky {
                set_inset(&mut styles, container, 20.0, 0.0);
            }

            styles.box_style_mut(fixed_el).position = Position::Fixed;
            styles.box_style_mut(fixed_el).width = CompactLength::px(50.0);
            styles.box_style_mut(fixed_el).height = CompactLength::px(50.0);
            styles.box_style_mut(fixed_el).background_color = css::Color::rgb(0, 0, 200);
            set_inset(&mut styles, fixed_el, 10.0, 10.0);
            styles.set_z_index(fixed_el, fixed_z);

            styles.box_style_mut(sib_el).position = sib_pos;
            styles.box_style_mut(sib_el).width = CompactLength::px(50.0);
            styles.box_style_mut(sib_el).height = CompactLength::px(50.0);
            styles.box_style_mut(sib_el).background_color = css::Color::rgb(200, 0, 0);
            styles.set_z_index(sib_el, sib_z);

            layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new()).display_list
        };

        let assert_blue_before_red = |cmds: &[DrawCmd], label: &str| {
            let colors: Vec<(usize, css::Color)> = cmds
                .iter()
                .enumerate()
                .filter_map(|(i, c)| match c {
                    DrawCmd::FillRect { color, .. } if color.b > 100 || color.r > 100 => {
                        Some((i, *color))
                    }
                    _ => None,
                })
                .collect();
            let blue_idx = colors.iter().find(|(_, c)| c.b > 100).map(|(i, _)| *i);
            let red_idx = colors.iter().find(|(_, c)| c.r > 100).map(|(i, _)| *i);
            assert!(
                matches!((blue_idx, red_idx), (Some(b), Some(r)) if b < r),
                "{label}: blue fixed must paint BEFORE red sibling, cmds={:?}",
                cmds
            );
        };

        // 1. Unclipped position: relative; z-index: 1 across Block, Flex, Grid, Table (z:2 vs z:5)
        for (disp, is_tbl, name) in [
            (Display::Block, false, "block-rel-sc"),
            (Display::Flex, false, "flex-rel-sc"),
            (Display::Grid, false, "grid-rel-sc"),
            (Display::Table, true, "table-rel-sc"),
        ] {
            let cmds = run_case(
                disp,
                Position::Relative,
                Some(1),
                255,
                Overflow::Visible,
                Some(2),
                Position::Relative,
                Some(5),
                is_tbl,
            );
            assert_blue_before_red(&cmds, name);
        }

        // 2. position: fixed; z-index: -1 vs normal-flow sibling inside Relative & Sticky SC
        for (pos, name) in [
            (Position::Relative, "rel-sc-fixed-neg-z"),
            (Position::Sticky, "sticky-sc-fixed-neg-z"),
        ] {
            let cmds = run_case(
                Display::Block,
                pos,
                Some(1),
                255,
                Overflow::Visible,
                Some(-1),
                Position::Static,
                None,
                false,
            );
            assert_blue_before_red(&cmds, name);
        }

        // 3. Clipped opacity: 0.9; overflow: hidden across Block, Flex, Grid, Table:
        //    fixed z:2 must paint BEFORE clipped z:5, AND fixed must NOT be inside PushClip..PopClip!
        for (disp, is_tbl, name) in [
            (Display::Block, false, "block-opacity-clip-sc"),
            (Display::Flex, false, "flex-opacity-clip-sc"),
            (Display::Grid, false, "grid-opacity-clip-sc"),
            (Display::Table, true, "table-opacity-clip-sc"),
        ] {
            let cmds = run_case(
                disp,
                Position::Static,
                None,
                230,
                Overflow::Hidden,
                Some(2),
                Position::Relative,
                Some(5),
                is_tbl,
            );
            assert_blue_before_red(&cmds, name);
            let mut clip_depth = 0i32;
            let mut fixed_depth = 0i32;
            for cmd in &cmds {
                match cmd {
                    DrawCmd::PushClip { .. } | DrawCmd::PushRoundedClip { .. } => clip_depth += 1,
                    DrawCmd::PopClip | DrawCmd::PopRoundedClip => clip_depth -= 1,
                    DrawCmd::PushFixedLayer => {
                        assert_eq!(
                            clip_depth, 0,
                            "{name}: PushFixedLayer must stay outside PushClip..PopClip, cmds={:?}",
                            cmds
                        );
                        fixed_depth += 1;
                    }
                    DrawCmd::PopFixedLayer => fixed_depth -= 1,
                    _ => {}
                }
            }
            assert_eq!(clip_depth, 0, "{name}: unbalanced clip");
            assert_eq!(fixed_depth, 0, "{name}: unbalanced fixed layer");
        }
    }

    #[test]
    fn table_cell_stacking_context_sorts_neg_z_abs_behind_normal_flow_and_traps_fixed() {
        use css::Color;

        let vp = Viewport {
            width: 800.0,
            height: 600.0,
        };

        // 1. [R4-table-cell-sc-abs-neg-z]:
        //    <td rowspan="2" style="position: relative; z-index: 2; background: green">
        //    containing normal-flow red + abs z:-1 blue -> green -> blue -> red (red over blue),
        //    while preserving sibling cells "A" and "B".
        {
            let mut dom = DomArena::new();
            let doc = dom.push_document();
            let html = dom.push_element(doc, "html", &[]);
            let body = dom.push_element(html, "body", &[]);
            let tbl = dom.push_element(body, "table", &[]);
            let r1 = dom.push_element(tbl, "tr", &[]);
            let td0 = dom.push_element(r1, "td", &[("rowspan", "2"), ("class", "sc")]);
            let nf = dom.push_element(td0, "div", &[("class", "nf")]);
            let _ = nf;
            let _neg = dom.push_element(td0, "div", &[("class", "neg")]);
            let td_a = dom.push_element(r1, "td", &[("class", "sib")]);
            dom.push_text(td_a, "A");
            let r2 = dom.push_element(tbl, "tr", &[]);
            let td_b = dom.push_element(r2, "td", &[("class", "sib")]);
            dom.push_text(td_b, "B");
            dom.finalize_tree();

            let styles = compute_styles_from_css(
                &dom,
                &[
                    "body { margin: 0; }",
                    "table { border-collapse: collapse; }",
                    ".sc { position: relative; z-index: 2; width: 60px; height: 60px; background: rgb(0, 200, 0); padding: 0; }",
                    ".nf { width: 40px; height: 40px; margin-top: 10px; background: rgb(200, 0, 0); }",
                    ".neg { position: absolute; z-index: -1; top: 0; left: 0; width: 40px; height: 40px; background: rgb(0, 0, 200); }",
                    ".sib { width: 40px; height: 30px; padding: 0; }",
                ],
                vp,
                InteractionState::default(),
            );
            let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
            let rect_colors: Vec<Color> = layout
                .display_list
                .iter()
                .filter_map(|cmd| match cmd {
                    DrawCmd::FillRect { color, .. } => Some(*color),
                    _ => None,
                })
                .collect();
            let green_pos = rect_colors.iter().position(|&c| c == Color::rgb(0, 200, 0));
            let blue_pos = rect_colors.iter().position(|&c| c == Color::rgb(0, 0, 200));
            let red_pos = rect_colors.iter().position(|&c| c == Color::rgb(200, 0, 0));
            assert!(
                matches!((green_pos, blue_pos, red_pos), (Some(g), Some(b), Some(r)) if g < b && b < r),
                "cell SC must paint bg (green) -> abs z:-1 (blue) -> normal-flow (red), got {:?}",
                layout.display_list
            );
            let texts: Vec<&str> = layout
                .display_list
                .iter()
                .filter_map(|cmd| match cmd {
                    DrawCmd::DrawText { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(texts, vec!["A", "B"], "sibling cell text must be preserved");
        }

        // 2. [R4-table-cell-sc-traps-fixed]:
        //    Cell 0 (position: relative; z-index: 2) contains fixed z-index: 99 blue;
        //    Cell 1 (position: relative; z-index: 5) has red background ->
        //    blue must paint BEFORE red because Cell 0's SC traps fixed z:99.
        {
            let mut dom = DomArena::new();
            let doc = dom.push_document();
            let html = dom.push_element(doc, "html", &[]);
            let body = dom.push_element(html, "body", &[]);
            let tbl = dom.push_element(body, "table", &[]);
            let tr = dom.push_element(tbl, "tr", &[]);
            let td0 = dom.push_element(tr, "td", &[("class", "c0")]);
            let _fix = dom.push_element(td0, "div", &[("class", "fix")]);
            let _td1 = dom.push_element(tr, "td", &[("class", "c1")]);
            dom.finalize_tree();

            let styles = compute_styles_from_css(
                &dom,
                &[
                    "body { margin: 0; }",
                    "table { border-collapse: collapse; }",
                    ".c0 { position: relative; z-index: 2; width: 50px; height: 50px; padding: 0; }",
                    ".fix { position: fixed; z-index: 99; top: 0; left: 50px; width: 50px; height: 50px; background: rgb(0, 0, 200); }",
                    ".c1 { position: relative; z-index: 5; width: 50px; height: 50px; padding: 0; background: rgb(200, 0, 0); }",
                ],
                vp,
                InteractionState::default(),
            );
            let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
            let rect_colors: Vec<Color> = layout
                .display_list
                .iter()
                .filter_map(|cmd| match cmd {
                    DrawCmd::FillRect { color, .. } => Some(*color),
                    _ => None,
                })
                .collect();
            let blue_pos = rect_colors.iter().position(|&c| c == Color::rgb(0, 0, 200));
            let red_pos = rect_colors.iter().position(|&c| c == Color::rgb(200, 0, 0));
            assert!(
                matches!((blue_pos, red_pos), (Some(b), Some(r)) if b < r),
                "td z:2 SC must trap fixed z:99 blue before sibling td z:5 red, got {:?}",
                layout.display_list
            );
        }
    }

    #[test]
    fn table_cell_rel_auto_does_not_trap_positive_z_abs_or_fixed() {
        use css::Color;

        let vp = Viewport {
            width: 800.0,
            height: 600.0,
        };

        // [R4-table-cell-rel-auto-abs-z5]:
        // Cell 0 (position: relative; z-index: auto) is NOT a stacking context,
        // so its abs z:5 child (red) paints AFTER sibling Cell 1 (z-index: 2, blue).
        {
            let mut dom = DomArena::new();
            let doc = dom.push_document();
            let html = dom.push_element(doc, "html", &[]);
            let body = dom.push_element(html, "body", &[]);
            let tbl = dom.push_element(body, "table", &[]);
            let tr = dom.push_element(tbl, "tr", &[]);
            let td0 = dom.push_element(tr, "td", &[("class", "c0")]);
            let _abs5 = dom.push_element(td0, "div", &[("class", "abs5")]);
            let _td1 = dom.push_element(tr, "td", &[("class", "c1")]);
            dom.finalize_tree();

            let styles = compute_styles_from_css(
                &dom,
                &[
                    "body { margin: 0; }",
                    "table { border-collapse: collapse; }",
                    ".c0 { position: relative; width: 50px; height: 50px; padding: 0; }",
                    ".abs5 { position: absolute; z-index: 5; top: 0; left: 50px; width: 50px; height: 50px; background: rgb(200, 0, 0); }",
                    ".c1 { position: relative; z-index: 2; width: 50px; height: 50px; padding: 0; background: rgb(0, 0, 200); }",
                ],
                vp,
                InteractionState::default(),
            );
            let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
            let rect_colors: Vec<Color> = layout
                .display_list
                .iter()
                .filter_map(|cmd| match cmd {
                    DrawCmd::FillRect { color, .. } => Some(*color),
                    _ => None,
                })
                .collect();
            let blue_pos = rect_colors.iter().position(|&c| c == Color::rgb(0, 0, 200));
            let red_pos = rect_colors.iter().position(|&c| c == Color::rgb(200, 0, 0));
            assert!(
                matches!((blue_pos, red_pos), (Some(b), Some(r)) if b < r),
                "non-SC td (position: relative; z:auto) must let abs z:5 red paint AFTER sibling td z:2 blue, got {:?}",
                layout.display_list
            );
        }

        // Also verify fixed z:99 inside non-SC td (position: relative; z:auto) bubbles past sibling td z:5.
        {
            let mut dom = DomArena::new();
            let doc = dom.push_document();
            let html = dom.push_element(doc, "html", &[]);
            let body = dom.push_element(html, "body", &[]);
            let tbl = dom.push_element(body, "table", &[]);
            let tr = dom.push_element(tbl, "tr", &[]);
            let td0 = dom.push_element(tr, "td", &[("class", "c0")]);
            let _fix99 = dom.push_element(td0, "div", &[("class", "fix99")]);
            let _td1 = dom.push_element(tr, "td", &[("class", "c1")]);
            dom.finalize_tree();

            let styles = compute_styles_from_css(
                &dom,
                &[
                    "body { margin: 0; }",
                    "table { border-collapse: collapse; }",
                    ".c0 { position: relative; width: 50px; height: 50px; padding: 0; }",
                    ".fix99 { position: fixed; z-index: 99; top: 0; left: 50px; width: 50px; height: 50px; background: rgb(200, 0, 0); }",
                    ".c1 { position: relative; z-index: 5; width: 50px; height: 50px; padding: 0; background: rgb(0, 0, 200); }",
                ],
                vp,
                InteractionState::default(),
            );
            let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
            let rect_colors: Vec<Color> = layout
                .display_list
                .iter()
                .filter_map(|cmd| match cmd {
                    DrawCmd::FillRect { color, .. } => Some(*color),
                    _ => None,
                })
                .collect();
            let blue_pos = rect_colors.iter().position(|&c| c == Color::rgb(0, 0, 200));
            let red_pos = rect_colors.iter().position(|&c| c == Color::rgb(200, 0, 0));
            assert!(
                matches!((blue_pos, red_pos), (Some(b), Some(r)) if b < r),
                "non-SC td must let fixed z:99 red bubble past sibling td z:5 blue, got {:?}",
                layout.display_list
            );
        }
    }

    #[test]
    fn block_inline_block_nested_z_and_negative_only_inline_stacking_key() {
        use css::Color;

        let vp = Viewport {
            width: 800.0,
            height: 600.0,
        };

        // 1. [2A-inline-block-nested-z10] + inline-flex / inline-grid variants:
        //    Non-SC inline-block/inline-flex/inline-grid containing a z-index: 10 descendant
        //    with host ::before { position: absolute; z-index: 1 } and ::after { content: "x" }.
        for (disp_css, child_css, label) in [
            (
                "inline-block",
                "position: relative; z-index: 10;",
                "inline-block-nested-z10",
            ),
            (
                "inline-flex",
                "z-index: 10;",
                "inline-flex-item-z10",
            ),
            (
                "inline-grid",
                "z-index: 10;",
                "inline-grid-item-z10",
            ),
        ] {
            let mut dom = DomArena::new();
            let doc = dom.push_document();
            let html = dom.push_element(doc, "html", &[]);
            let body = dom.push_element(html, "body", &[]);
            let host = dom.push_element(body, "div", &[("id", "si-host")]);
            let ib = dom.push_element(host, "span", &[("class", "ib")]);
            let _inner = dom.push_element(ib, "div", &[("class", "inner")]);
            dom.finalize_tree();

            let ib_rule = format!(".ib {{ display: {disp_css}; }}");
            let inner_rule = format!(
                ".inner {{ {child_css} width: 40px; height: 40px; background: rgb(200, 0, 0); }}"
            );
            let styles = compute_styles_from_css(
                &dom,
                &[
                    "body { margin: 0; }",
                    "#si-host { position: relative; width: 200px; height: 60px; }",
                    "#si-host::before { content: \"\"; display: block; position: absolute; z-index: 1; top: 0; left: 0; width: 40px; height: 40px; background: rgb(0, 0, 200); }",
                    "#si-host::after { content: \"x\"; display: inline; }",
                    &ib_rule,
                    &inner_rule,
                ],
                vp,
                InteractionState::default(),
            );
            let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
            let rect_colors: Vec<Color> = layout
                .display_list
                .iter()
                .filter_map(|cmd| match cmd {
                    DrawCmd::FillRect { color, .. } => Some(*color),
                    _ => None,
                })
                .collect();
            let blue_pos = rect_colors.iter().position(|&c| c == Color::rgb(0, 0, 200));
            let red_pos = rect_colors.iter().position(|&c| c == Color::rgb(200, 0, 0));
            assert!(
                matches!((blue_pos, red_pos), (Some(b), Some(r)) if b < r),
                "{label}: ::before z:1 blue must paint BEFORE nested z:10 red, got {:?}",
                layout.display_list
            );
        }

        // 2. [2A-inline-neg-z]:
        //    An inline run containing ONLY a negative z-index inline-block (plus whitespace)
        //    must receive (-1, z) rather than clamping to (0, 0) and paint behind a preceding normal-flow block.
        {
            let mut dom = DomArena::new();
            let doc = dom.push_document();
            let html = dom.push_element(doc, "html", &[]);
            let body = dom.push_element(html, "body", &[]);
            let _nf = dom.push_element(body, "div", &[("class", "nf")]);
            dom.push_text(body, "  ");
            let _ib = dom.push_element(body, "span", &[("class", "negib")]);
            dom.push_text(body, "  ");
            dom.finalize_tree();

            let styles = compute_styles_from_css(
                &dom,
                &[
                    "body { margin: 0; }",
                    ".nf { width: 40px; height: 40px; background: rgb(200, 0, 0); }",
                    ".negib { display: inline-block; position: relative; z-index: -1; width: 40px; height: 40px; margin-top: -40px; background: rgb(0, 0, 200); }",
                ],
                vp,
                InteractionState::default(),
            );
            let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
            let rect_colors: Vec<Color> = layout
                .display_list
                .iter()
                .filter_map(|cmd| match cmd {
                    DrawCmd::FillRect { color, .. } => Some(*color),
                    _ => None,
                })
                .collect();
            let blue_pos = rect_colors.iter().position(|&c| c == Color::rgb(0, 0, 200));
            let red_pos = rect_colors.iter().position(|&c| c == Color::rgb(200, 0, 0));
            assert!(
                matches!((blue_pos, red_pos), (Some(b), Some(r)) if b < r),
                "neg-z inline-block must paint BEFORE preceding normal-flow red block, got {:?}",
                layout.display_list
            );
        }

        // 3. Reviewer R5 Minor Note 2:
        //    `display: contents` `::before`/`::after` inside `inline-flex`/`inline-grid`
        //    must pass `is_flex_or_grid_item` to `pseudo_stacking_key`.
        for disp_css in ["inline-flex", "inline-grid"] {
            let mut dom = DomArena::new();
            let doc = dom.push_document();
            let html = dom.push_element(doc, "html", &[]);
            let body = dom.push_element(html, "body", &[]);
            let host = dom.push_element(body, "div", &[("id", "si-host")]);
            let fg = dom.push_element(host, "span", &[("class", "fg")]);
            let _dc = dom.push_element(fg, "span", &[("class", "dc")]);
            dom.finalize_tree();

            let fg_rule = format!(".fg {{ display: {disp_css}; }}");
            let styles = compute_styles_from_css(
                &dom,
                &[
                    "body { margin: 0; }",
                    "#si-host { position: relative; width: 200px; height: 60px; }",
                    "#si-host::before { content: \"\"; display: block; position: absolute; z-index: 1; top: 0; left: 0; width: 40px; height: 40px; background: rgb(0, 0, 200); }",
                    "#si-host::after { content: \"x\"; display: inline; }",
                    &fg_rule,
                    ".dc { display: contents; }",
                    ".dc::before { content: \"\"; display: block; z-index: 10; width: 40px; height: 40px; background: rgb(200, 0, 0); }",
                ],
                vp,
                InteractionState::default(),
            );
            let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
            let rect_colors: Vec<Color> = layout
                .display_list
                .iter()
                .filter_map(|cmd| match cmd {
                    DrawCmd::FillRect { color, .. } => Some(*color),
                    _ => None,
                })
                .collect();
            let blue_pos = rect_colors.iter().position(|&c| c == Color::rgb(0, 0, 200));
            let red_pos = rect_colors.iter().position(|&c| c == Color::rgb(200, 0, 0));
            assert!(
                matches!((blue_pos, red_pos), (Some(b), Some(r)) if b < r),
                "{disp_css} display:contents ::before z:10 red must paint AFTER ::before z:1 blue, got {:?}",
                layout.display_list
            );
        }
    }

    #[test]
    fn table_and_cell_transform_translate_and_fixed_cb() {
        use css::Color;

        let vp = Viewport {
            width: 800.0,
            height: 600.0,
        };

        // 1. [U-td-transform-translate]:
        //    `td { transform: translate(30px, 20px) }` translates both display list and node rect.
        {
            let mut dom = DomArena::new();
            let doc = dom.push_document();
            let html = dom.push_element(doc, "html", &[]);
            let body = dom.push_element(html, "body", &[]);
            let tbl = dom.push_element(body, "table", &[]);
            let tr = dom.push_element(tbl, "tr", &[]);
            let td = dom.push_element(tr, "td", &[("class", "mv")]);
            dom.finalize_tree();

            let styles = compute_styles_from_css(
                &dom,
                &[
                    "body { margin: 0; }",
                    "table { border-collapse: collapse; }",
                    ".mv { transform: translate(30px, 20px); width: 40px; height: 40px; padding: 0; background: rgb(200, 0, 0); }",
                ],
                vp,
                InteractionState::default(),
            );
            let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
            let red_rect = layout.display_list.iter().find_map(|cmd| match cmd {
                DrawCmd::FillRect { rect, color, .. } if *color == Color::rgb(200, 0, 0) => {
                    Some(*rect)
                }
                _ => None,
            });
            assert_eq!(
                red_rect,
                Some([30.0, 20.0, 40.0, 40.0]),
                "td transform: translate(30px, 20px) must translate FillRect, got {:?}",
                layout.display_list
            );
            assert_eq!(layout.node_rects[td.index()], [30.0, 20.0, 40.0, 40.0]);
        }

        // 2. [U-td-transform-traps-fixed]:
        //    `td { transform: translate(20px, 10px); z-index: 2 }` traps `position: fixed; z-index: 99`
        //    against the cell CB and translates it by (20, 10) without emitting PushFixedLayer.
        {
            let mut dom = DomArena::new();
            let doc = dom.push_document();
            let html = dom.push_element(doc, "html", &[]);
            let body = dom.push_element(html, "body", &[]);
            let tbl = dom.push_element(body, "table", &[]);
            let tr = dom.push_element(tbl, "tr", &[]);
            let td0 = dom.push_element(tr, "td", &[("class", "c0")]);
            let _fix = dom.push_element(td0, "div", &[("class", "fix")]);
            let _td1 = dom.push_element(tr, "td", &[("class", "c1")]);
            dom.finalize_tree();

            let styles = compute_styles_from_css(
                &dom,
                &[
                    "body { margin: 0; }",
                    "table { border-collapse: collapse; }",
                    ".c0 { transform: translate(20px, 10px); z-index: 2; width: 50px; height: 50px; padding: 0; }",
                    ".fix { position: fixed; z-index: 99; top: 0; left: 50px; width: 50px; height: 50px; background: rgb(0, 0, 200); }",
                    ".c1 { position: relative; z-index: 5; width: 50px; height: 50px; padding: 0; background: rgb(200, 0, 0); }",
                ],
                vp,
                InteractionState::default(),
            );
            let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
            assert!(
                !layout
                    .display_list
                    .iter()
                    .any(|cmd| matches!(cmd, DrawCmd::PushFixedLayer)),
                "transformed td must trap fixed without PushFixedLayer, got {:?}",
                layout.display_list
            );
            let mut blue_rect = None;
            let mut blue_pos = None;
            let mut red_pos = None;
            for (i, cmd) in layout.display_list.iter().enumerate() {
                if let DrawCmd::FillRect { rect, color, .. } = cmd {
                    if *color == Color::rgb(0, 0, 200) {
                        blue_rect = Some(*rect);
                        blue_pos = Some(i);
                    } else if *color == Color::rgb(200, 0, 0) {
                        red_pos = Some(i);
                    }
                }
            }
            assert_eq!(
                blue_rect,
                Some([70.0, 10.0, 50.0, 50.0]),
                "trapped fixed inside transformed td must translate by (20, 10), got {:?}",
                layout.display_list
            );
            assert!(
                matches!((blue_pos, red_pos), (Some(b), Some(r)) if b < r),
                "transformed td z:2 must trap fixed z:99 before sibling td z:5, got {:?}",
                layout.display_list
            );
        }

        // 3. [U-table-transform-fixed]:
        //    `<table style="transform: translate(30px, 20px)">` sets `ctx.fixed_cb` during row layout
        //    so a `position: fixed` descendant nested inside normal-flow `<td><div>` resolves against
        //    the table and translates with it without `PushFixedLayer`.
        {
            let mut dom = DomArena::new();
            let doc = dom.push_document();
            let html = dom.push_element(doc, "html", &[]);
            let body = dom.push_element(html, "body", &[]);
            let tbl = dom.push_element(body, "table", &[("class", "tbl")]);
            let tr = dom.push_element(tbl, "tr", &[]);
            let td = dom.push_element(tr, "td", &[("class", "cell")]);
            let wrap = dom.push_element(td, "div", &[]);
            let _fix = dom.push_element(wrap, "div", &[("class", "fix")]);
            dom.finalize_tree();

            let styles = compute_styles_from_css(
                &dom,
                &[
                    "body { margin: 0; }",
                    ".tbl { border-collapse: collapse; transform: translate(30px, 20px); }",
                    ".cell { width: 50px; height: 50px; padding: 0; }",
                    ".fix { position: fixed; top: 0; left: 0; width: 30px; height: 30px; background: rgb(0, 0, 200); }",
                ],
                vp,
                InteractionState::default(),
            );
            let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
            assert!(
                !layout
                    .display_list
                    .iter()
                    .any(|cmd| matches!(cmd, DrawCmd::PushFixedLayer)),
                "transformed table must set ctx.fixed_cb during row layout, got {:?}",
                layout.display_list
            );
            let blue_rect = layout.display_list.iter().find_map(|cmd| match cmd {
                DrawCmd::FillRect { rect, color, .. } if *color == Color::rgb(0, 0, 200) => {
                    Some(*rect)
                }
                _ => None,
            });
            assert_eq!(
                blue_rect,
                Some([30.0, 20.0, 30.0, 30.0]),
                "fixed inside transformed table must translate by (30, 20), got {:?}",
                layout.display_list
            );
        }
    }

    #[test]
    fn table_cell_static_opacity_traps_abs_and_opacity_zero_hides_abs() {
        use css::Color;

        let vp = Viewport {
            width: 800.0,
            height: 600.0,
        };

        // 1. [R5-td-static-opacity-abs-z10]:
        //    Static `<td style="opacity: 0.9">` creates SC `(1, 0)` and must trap `abs z:10`
        //    under both its `(1, 0)` stacking context and its `0.9` opacity.
        {
            let mut dom = DomArena::new();
            let doc = dom.push_document();
            let html = dom.push_element(doc, "html", &[]);
            let body = dom.push_element(html, "body", &[]);
            let tbl = dom.push_element(body, "table", &[]);
            let tr = dom.push_element(tbl, "tr", &[]);
            let td0 = dom.push_element(tr, "td", &[("class", "c0")]);
            let _abs10 = dom.push_element(td0, "div", &[("class", "abs10")]);
            let _td1 = dom.push_element(tr, "td", &[("class", "c1")]);
            dom.finalize_tree();

            let styles = compute_styles_from_css(
                &dom,
                &[
                    "body { margin: 0; }",
                    "table { border-collapse: collapse; }",
                    ".c0 { opacity: 0.9; width: 50px; height: 50px; padding: 0; }",
                    ".abs10 { position: absolute; z-index: 10; top: 0; left: 50px; width: 50px; height: 50px; background: rgb(0, 0, 200); }",
                    ".c1 { position: relative; z-index: 2; width: 50px; height: 50px; padding: 0; background: rgb(200, 0, 0); }",
                ],
                vp,
                InteractionState::default(),
            );
            let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
            let mut blue_info = None;
            let mut red_pos = None;
            for (i, cmd) in layout.display_list.iter().enumerate() {
                if let DrawCmd::FillRect { color, .. } = cmd {
                    if color.r == 0 && color.g == 0 && color.b == 200 {
                        blue_info = Some((i, color.a));
                    } else if *color == Color::rgb(200, 0, 0) {
                        red_pos = Some(i);
                    }
                }
            }
            assert!(
                matches!((blue_info, red_pos), (Some((b, a)), Some(r)) if b < r && a < 255),
                "static td opacity:0.9 must trap abs z:10 blue (with alpha<255) before sibling td z:2 red, got {:?}",
                layout.display_list
            );
        }

        // 2. [R5-td-opacity-0-abs]:
        //    `<td style="opacity: 0">` must hide `position: absolute` descendants completely.
        {
            let mut dom = DomArena::new();
            let doc = dom.push_document();
            let html = dom.push_element(doc, "html", &[]);
            let body = dom.push_element(html, "body", &[]);
            let tbl = dom.push_element(body, "table", &[]);
            let tr = dom.push_element(tbl, "tr", &[]);
            let td0 = dom.push_element(tr, "td", &[("class", "op0")]);
            let _abs = dom.push_element(td0, "div", &[("class", "abs")]);
            dom.finalize_tree();

            let styles = compute_styles_from_css(
                &dom,
                &[
                    "body { margin: 0; }",
                    "table { border-collapse: collapse; }",
                    ".op0 { opacity: 0; width: 50px; height: 50px; padding: 0; }",
                    ".abs { position: absolute; top: 0; left: 0; width: 50px; height: 50px; background: rgb(0, 0, 200); }",
                ],
                vp,
                InteractionState::default(),
            );
            let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
            assert!(
                !layout
                    .display_list
                    .iter()
                    .any(|cmd| matches!(cmd, DrawCmd::FillRect { .. })),
                "td opacity:0 must emit no FillRect for abs descendant, got {:?}",
                layout.display_list
            );
        }
    }

    #[test]
    fn table_cell_overflow_hidden_rowspan_opacity_keeps_fixed_unclipped() {
        let vp = Viewport {
            width: 800.0,
            height: 600.0,
        };

        // [U-td-overflow-opacity-fixed-rowspan]:
        // `<td rowspan="2" style="overflow: hidden; opacity: 0.9; width: 40px; height: 40px">`
        // clips its overflowing 80x80 normal-flow red child to the finalized spanned 40x80 cell,
        // keeps its own bg outside PushClip, keeps `position: fixed` outside PushClip..PopClip,
        // applies opacity 0.9 once to each, and preserves sibling cells "A" and "B".
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let tbl = dom.push_element(body, "table", &[]);
        let r0 = dom.push_element(tbl, "tr", &[]);
        let td0 = dom.push_element(r0, "td", &[("rowspan", "2"), ("class", "clipcell")]);
        let _big = dom.push_element(td0, "div", &[("class", "big")]);
        let _fix = dom.push_element(td0, "div", &[("class", "fix")]);
        let td_a = dom.push_element(r0, "td", &[("class", "sib")]);
        dom.push_text(td_a, "A");
        let r1 = dom.push_element(tbl, "tr", &[]);
        let td_b = dom.push_element(r1, "td", &[("class", "sib")]);
        dom.push_text(td_b, "B");
        dom.finalize_tree();

        let styles = compute_styles_from_css(
            &dom,
            &[
                "body { margin: 0; }",
                "table { border-collapse: collapse; }",
                ".clipcell { overflow: hidden; opacity: 0.9; width: 40px; height: 40px; padding: 0; background: rgb(0, 200, 0); }",
                ".big { width: 80px; height: 80px; background: rgb(200, 0, 0); }",
                ".fix { position: fixed; top: 0; left: 60px; width: 30px; height: 30px; background: rgb(0, 0, 200); }",
                ".sib { width: 40px; height: 40px; padding: 0; }",
            ],
            vp,
            InteractionState::default(),
        );
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let mut clip_depth = 0usize;
        let mut fixed_depth = 0usize;
        let mut clip_rect = None;
        let mut red_in_clip = false;
        let mut green_in_clip = true;
        let mut blue_in_clip = true;
        let mut blue_in_fixed = false;
        let mut red_alpha = None;
        let mut blue_alpha = None;
        let mut green_alpha = None;

        for cmd in &layout.display_list {
            match cmd {
                DrawCmd::PushClip { rect } => {
                    clip_rect = Some(*rect);
                    clip_depth += 1;
                }
                DrawCmd::PopClip => {
                    clip_depth = clip_depth.saturating_sub(1);
                }
                DrawCmd::PushFixedLayer => {
                    fixed_depth += 1;
                }
                DrawCmd::PopFixedLayer => {
                    fixed_depth = fixed_depth.saturating_sub(1);
                }
                DrawCmd::FillRect { color, .. } => {
                    if color.r == 200 && color.g == 0 && color.b == 0 {
                        red_in_clip = clip_depth > 0;
                        red_alpha = Some(color.a);
                    } else if color.r == 0 && color.g == 200 && color.b == 0 {
                        green_in_clip = clip_depth > 0;
                        green_alpha = Some(color.a);
                    } else if color.r == 0 && color.g == 0 && color.b == 200 {
                        blue_in_clip = clip_depth > 0;
                        blue_in_fixed = fixed_depth > 0;
                        blue_alpha = Some(color.a);
                    }
                }
                _ => {}
            }
        }

        assert_eq!(
            clip_rect,
            Some([0.0, 0.0, 40.0, 80.0]),
            "rowspan td PushClip must have updated spanned height 80.0, got {:?}",
            layout.display_list
        );
        assert!(red_in_clip, "overflowing child must be inside PushClip");
        assert!(!green_in_clip, "td own background must stay outside PushClip");
        assert!(
            !blue_in_clip && blue_in_fixed,
            "fixed child must stay outside PushClip and inside PushFixedLayer"
        );
        assert_eq!(green_alpha, Some(230), "td bg opacity 0.9 applied once");
        assert_eq!(red_alpha, Some(230), "child opacity 0.9 applied once");
        assert_eq!(blue_alpha, Some(230), "fixed opacity 0.9 applied once");

        let texts: Vec<&str> = layout
            .display_list
            .iter()
            .filter_map(|cmd| match cmd {
                DrawCmd::DrawText { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, vec!["A", "B"]);

        // Non-SC `<td style="overflow: hidden">` with mixed stacking keys (`normal-flow` + `z:5`)
        // still clips both while allowing `z:5` to paint after sibling `td z:2`.
        {
            use css::Color;
            let mut dom = DomArena::new();
            let doc = dom.push_document();
            let html = dom.push_element(doc, "html", &[]);
            let body = dom.push_element(html, "body", &[]);
            let tbl = dom.push_element(body, "table", &[]);
            let tr = dom.push_element(tbl, "tr", &[]);
            let td0 = dom.push_element(tr, "td", &[("class", "c0")]);
            let _nf = dom.push_element(td0, "div", &[("class", "nf")]);
            let _z5 = dom.push_element(td0, "div", &[("class", "z5")]);
            let _td1 = dom.push_element(tr, "td", &[("class", "c1")]);
            dom.finalize_tree();

            let styles = compute_styles_from_css(
                &dom,
                &[
                    "body { margin: 0; }",
                    "table { border-collapse: collapse; }",
                    ".c0 { overflow: hidden; width: 40px; height: 40px; padding: 0; }",
                    ".nf { width: 80px; height: 20px; background: rgb(0, 200, 0); }",
                    ".z5 { position: relative; z-index: 5; width: 80px; height: 20px; background: rgb(200, 0, 0); }",
                    ".c1 { position: relative; z-index: 2; width: 40px; height: 40px; padding: 0; background: rgb(0, 0, 200); }",
                ],
                vp,
                InteractionState::default(),
            );
            let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
            let mut clip_depth = 0usize;
            let mut green_in_clip = false;
            let mut red_in_clip = false;
            let mut green_pos = None;
            let mut blue_pos = None;
            let mut red_pos = None;
            for (i, cmd) in layout.display_list.iter().enumerate() {
                match cmd {
                    DrawCmd::PushClip { .. } => clip_depth += 1,
                    DrawCmd::PopClip => clip_depth = clip_depth.saturating_sub(1),
                    DrawCmd::FillRect { color, .. } => {
                        if *color == Color::rgb(0, 200, 0) {
                            green_in_clip = clip_depth > 0;
                            green_pos = Some(i);
                        } else if *color == Color::rgb(0, 0, 200) {
                            blue_pos = Some(i);
                        } else if *color == Color::rgb(200, 0, 0) {
                            red_in_clip = clip_depth > 0;
                            red_pos = Some(i);
                        }
                    }
                    _ => {}
                }
            }
            assert!(green_in_clip && red_in_clip, "both normal-flow and z:5 child must be clipped by non-SC td");
            assert!(
                matches!((green_pos, blue_pos, red_pos), (Some(g), Some(b), Some(r)) if g < b && b < r),
                "non-SC clipped td must paint normal-flow green -> sibling td z:2 blue -> clipped child z:5 red, got {:?}",
                layout.display_list
            );
        }
    }

    #[test]
    fn undecorated_inline_containers_preserve_negative_z_stacking_key() {
        use css::Color;

        let vp = Viewport {
            width: 800.0,
            height: 600.0,
        };

        // 1. [C2-inline-flex-dc-before-neg-z] & [C2-inline-grid-dc-before-neg-z]:
        //    Undecorated non-SC `inline-flex`/`inline-grid` with `display: contents` `::before` `z-index: -1`
        //    must receive `(-1, -1)` and paint BEFORE a preceding normal-flow block.
        for disp_css in ["inline-flex", "inline-grid"] {
            let mut dom = DomArena::new();
            let doc = dom.push_document();
            let html = dom.push_element(doc, "html", &[]);
            let body = dom.push_element(html, "body", &[]);
            let _nf = dom.push_element(body, "div", &[("class", "nf")]);
            let fg = dom.push_element(body, "span", &[("class", "fg")]);
            let _dc = dom.push_element(fg, "span", &[("class", "dc")]);
            dom.finalize_tree();

            let fg_rule = format!(".fg {{ display: {disp_css}; }}");
            let styles = compute_styles_from_css(
                &dom,
                &[
                    "body { margin: 0; }",
                    ".nf { width: 40px; height: 40px; margin-bottom: -40px; background: rgb(200, 0, 0); }",
                    &fg_rule,
                    ".dc { display: contents; }",
                    ".dc::before { content: \"\"; display: block; z-index: -1; width: 40px; height: 40px; background: rgb(0, 0, 200); }",
                ],
                vp,
                InteractionState::default(),
            );
            let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
            let rect_colors: Vec<Color> = layout
                .display_list
                .iter()
                .filter_map(|cmd| match cmd {
                    DrawCmd::FillRect { color, .. } => Some(*color),
                    _ => None,
                })
                .collect();
            let blue_pos = rect_colors.iter().position(|&c| c == Color::rgb(0, 0, 200));
            let red_pos = rect_colors.iter().position(|&c| c == Color::rgb(200, 0, 0));
            assert!(
                matches!((blue_pos, red_pos), (Some(b), Some(r)) if b < r),
                "{disp_css} display:contents ::before z:-1 blue must paint BEFORE preceding .nf red, got {:?}",
                layout.display_list
            );
        }

        // 2. [C3-inline-block-child-neg-z], [C4-inline-flex-child-neg-z], [C4-inline-grid-child-neg-z]:
        //    Undecorated non-SC `inline-block`/`inline-flex`/`inline-grid` containing only a `z-index: -1` child
        //    must receive `(-1, -1)` and paint BEFORE a preceding normal-flow block.
        for (disp_css, child_tag, child_css, label) in [
            (
                "inline-block",
                "div",
                "position: relative; z-index: -1;",
                "C3-inline-block-child-neg-z",
            ),
            (
                "inline-flex",
                "span",
                "z-index: -1;",
                "C4-inline-flex-child-neg-z",
            ),
            (
                "inline-grid",
                "span",
                "z-index: -1;",
                "C4-inline-grid-child-neg-z",
            ),
        ] {
            let mut dom = DomArena::new();
            let doc = dom.push_document();
            let html = dom.push_element(doc, "html", &[]);
            let body = dom.push_element(html, "body", &[]);
            let _nf = dom.push_element(body, "div", &[("class", "nf")]);
            let ctr = dom.push_element(body, "span", &[("class", "ctr")]);
            let _neg = dom.push_element(ctr, child_tag, &[("class", "neg")]);
            dom.finalize_tree();

            let ctr_rule = format!(".ctr {{ display: {disp_css}; }}");
            let neg_rule = format!(
                ".neg {{ {child_css} width: 40px; height: 40px; background: rgb(0, 0, 200); }}"
            );
            let styles = compute_styles_from_css(
                &dom,
                &[
                    "body { margin: 0; }",
                    ".nf { width: 40px; height: 40px; margin-bottom: -40px; background: rgb(200, 0, 0); }",
                    &ctr_rule,
                    &neg_rule,
                ],
                vp,
                InteractionState::default(),
            );
            let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
            let rect_colors: Vec<Color> = layout
                .display_list
                .iter()
                .filter_map(|cmd| match cmd {
                    DrawCmd::FillRect { color, .. } => Some(*color),
                    _ => None,
                })
                .collect();
            let blue_pos = rect_colors.iter().position(|&c| c == Color::rgb(0, 0, 200));
            let red_pos = rect_colors.iter().position(|&c| c == Color::rgb(200, 0, 0));
            assert!(
                matches!((blue_pos, red_pos), (Some(b), Some(r)) if b < r),
                "{label}: neg-z child blue must paint BEFORE preceding .nf red, got {:?}",
                layout.display_list
            );
        }

        // 3. Decorated `inline-block` (with `background` or `outline`) keeps `(0, 0)` even with `z-index: -1` child,
        //    so its box decoration paints AFTER a preceding normal-flow block.
        for (decor_css, label) in [
            ("background: rgb(0, 200, 0);", "decorated-bg"),
            ("outline: 2px solid rgb(0, 200, 0);", "decorated-outline"),
        ] {
            let mut dom = DomArena::new();
            let doc = dom.push_document();
            let html = dom.push_element(doc, "html", &[]);
            let body = dom.push_element(html, "body", &[]);
            let _nf = dom.push_element(body, "div", &[("class", "nf")]);
            let ib = dom.push_element(body, "span", &[("class", "ib")]);
            let _neg = dom.push_element(ib, "div", &[("class", "neg")]);
            dom.finalize_tree();

            let ib_rule = format!(".ib {{ display: inline-block; {decor_css} }}");
            let styles = compute_styles_from_css(
                &dom,
                &[
                    "body { margin: 0; }",
                    ".nf { width: 40px; height: 40px; margin-bottom: -40px; background: rgb(200, 0, 0); }",
                    &ib_rule,
                    ".neg { position: relative; z-index: -1; width: 40px; height: 40px; background: rgb(0, 0, 200); }",
                ],
                vp,
                InteractionState::default(),
            );
            let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
            let mut red_pos = None;
            let mut green_pos = None;
            for (i, cmd) in layout.display_list.iter().enumerate() {
                match cmd {
                    DrawCmd::FillRect { color, .. } if *color == Color::rgb(200, 0, 0) => {
                        red_pos = Some(i);
                    }
                    DrawCmd::FillRect { color, .. } if *color == Color::rgb(0, 200, 0) => {
                        green_pos = Some(i);
                    }
                    DrawCmd::OutlineRect { color, .. } if *color == Color::rgb(0, 200, 0) => {
                        green_pos = Some(i);
                    }
                    _ => {}
                }
            }
            assert!(
                matches!((red_pos, green_pos), (Some(r), Some(g)) if r < g),
                "{label}: decorated inline-block must keep (0, 0) and paint AFTER preceding .nf red, got {:?}",
                layout.display_list
            );
        }

        // 4. Undecorated non-SC `inline-block` containing a normal-flow child `<div>` with box decor
        //    (or non-whitespace text) alongside a `z-index: -1` child still keeps `(0, 0)` via child recursion.
        {
            let mut dom = DomArena::new();
            let doc = dom.push_document();
            let html = dom.push_element(doc, "html", &[]);
            let body = dom.push_element(html, "body", &[]);
            let _nf = dom.push_element(body, "div", &[("class", "nf")]);
            let ib = dom.push_element(body, "span", &[("class", "ib")]);
            let _neg = dom.push_element(ib, "div", &[("class", "neg")]);
            let _kid = dom.push_element(ib, "div", &[("class", "kid")]);
            dom.finalize_tree();

            let styles = compute_styles_from_css(
                &dom,
                &[
                    "body { margin: 0; }",
                    ".nf { width: 40px; height: 40px; margin-bottom: -40px; background: rgb(200, 0, 0); }",
                    ".ib { display: inline-block; }",
                    ".neg { position: relative; z-index: -1; width: 40px; height: 20px; background: rgb(0, 0, 200); }",
                    ".kid { width: 40px; height: 20px; background: rgb(0, 200, 0); }",
                ],
                vp,
                InteractionState::default(),
            );
            let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
            let mut red_pos = None;
            let mut green_pos = None;
            for (i, cmd) in layout.display_list.iter().enumerate() {
                if let DrawCmd::FillRect { color, .. } = cmd {
                    if *color == Color::rgb(200, 0, 0) {
                        red_pos = Some(i);
                    } else if *color == Color::rgb(0, 200, 0) {
                        green_pos = Some(i);
                    }
                }
            }
            assert!(
                matches!((red_pos, green_pos), (Some(r), Some(g)) if r < g),
                "inline-block with normal-flow decorated child must keep (0, 0) and paint AFTER preceding .nf red, got {:?}",
                layout.display_list
            );
        }
    }

    #[test]
    fn svg_viewbox_sizing_preserves_aspect_ratio_without_64px_clamp_and_clamps_to_container() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let svg_24 = dom.push_element(body, "svg", &[("viewbox", "0 0 24 24")]);
        let svg_120 = dom.push_element(body, "svg", &[("width", "120"), ("viewbox", "0 0 200 100")]);
        let svg_200 = dom.push_element(body, "svg", &[("viewbox", "0 0 200 100")]);
        let narrow = dom.push_element(body, "div", &[("class", "narrow")]);
        let svg_huge = dom.push_element(narrow, "svg", &[("viewbox", "0 0 2000 1000")]);
        dom.finalize_tree();

        let vp = Viewport {
            width: 800.0,
            height: 600.0,
        };
        let styles = compute_styles_from_css(
            &dom,
            &["body { margin: 0; } .narrow { width: 300px; }"],
            vp,
            InteractionState::default(),
        );
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let r24 = layout.rect_of(svg_24);
        assert!((r24[2] - 24.0).abs() < 0.5 && (r24[3] - 24.0).abs() < 0.5, "r24={r24:?}");

        let r120 = layout.rect_of(svg_120);
        assert!((r120[2] - 120.0).abs() < 0.5 && (r120[3] - 60.0).abs() < 0.5, "r120={r120:?}");

        let r200 = layout.rect_of(svg_200);
        assert!((r200[2] - 200.0).abs() < 0.5 && (r200[3] - 100.0).abs() < 0.5, "r200={r200:?}");

        let rhuge = layout.rect_of(svg_huge);
        assert!(
            (rhuge[2] - 300.0).abs() < 0.5 && (rhuge[3] - 150.0).abs() < 0.5,
            "unstyled large viewBox SVG in 300px container must clamp preserving aspect ratio: {rhuge:?}"
        );
    }

    #[test]
    fn grid_named_lines_and_area_start_end_placement() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let grid = dom.push_element(body, "div", &[("id", "grid")]);
        let main_col = dom.push_element(grid, "div", &[("id", "main")]);
        let span_col = dom.push_element(grid, "div", &[("id", "pair")]);
        let area_grid = dom.push_element(body, "div", &[("id", "area-grid")]);
        let area_line_item = dom.push_element(area_grid, "div", &[("id", "area-line")]);
        dom.finalize_tree();

        let vp = Viewport {
            width: 800.0,
            height: 600.0,
        };
        let css = r#"
            body { margin: 0; }
            #grid {
                display: grid;
                width: 400px;
                grid-template-columns: [full-start] 100px [content-start] 200px [content-end] 100px [full-end];
                grid-template-rows: 30px 30px;
            }
            #main { grid-column: content; grid-row: 1; height: 30px; }
            #pair { grid-column: content-start / full-end; grid-row: 2; height: 30px; }
            #area-grid {
                display: grid;
                width: 300px;
                grid-template-columns: 100px 100px 100px;
                grid-template-areas: ". center .";
            }
            #area-line { grid-column: center-start / center-end; height: 20px; }
        "#;
        let styles = compute_styles_from_css(&dom, &[css], vp, InteractionState::default());
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let r_main = layout.rect_of(main_col);
        assert!(
            (r_main[0] - 100.0).abs() < 0.5 && (r_main[2] - 200.0).abs() < 0.5,
            "grid-column: content should resolve [content-start]..[content-end], got {r_main:?}"
        );

        let r_pair = layout.rect_of(span_col);
        assert!(
            (r_pair[0] - 100.0).abs() < 0.5 && (r_pair[2] - 300.0).abs() < 0.5,
            "grid-column: content-start / full-end should span 300px from x=100, got {r_pair:?}"
        );

        let r_area = layout.rect_of(area_line_item);
        assert!(
            (r_area[0] - 100.0).abs() < 0.5 && (r_area[2] - 100.0).abs() < 0.5,
            "grid-column: center-start / center-end from template-areas should be x=100 w=100, got {r_area:?}"
        );
    }

    #[test]
    fn image_sizes_selected_src_drives_measure_and_paint_image() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let img = dom.push_element(body, "img", &[("src", "fallback.png"), ("srcset", "hi.png 2x")]);
        dom.finalize_tree();

        let vp = Viewport {
            width: 800.0,
            height: 600.0,
        };
        let styles = compute_styles_from_css(&dom, &["body { margin: 0; }"], vp, InteractionState::default());
        let mut image_sizes = ImageSizes::new();
        image_sizes.insert("hi.png", 120, 45);
        image_sizes.insert_selected_src(img, "hi.png");

        let layout = layout_document(&dom, &styles, vp, test_fonts(), &image_sizes);
        let r = layout.rect_of(img);
        assert!((r[2] - 120.0).abs() < 0.5 && (r[3] - 45.0).abs() < 0.5, "img rect={r:?}");

        let draw_src = layout.display_list.iter().find_map(|cmd| match cmd {
            DrawCmd::DrawImage { src, node_id, .. } if *node_id == img => Some(src.as_str()),
            _ => None,
        });
        assert_eq!(draw_src, Some("hi.png"));
    }

    #[test]
    fn grid_1fr_max_content_with_spanning_item_and_named_line_edge_cases() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        // 1. MDN-style `1fr max-content` card with wide spanning title
        let card = dom.push_element(body, "div", &[("id", "card")]);
        let src = dom.push_element(card, "div", &[("id", "src")]);
        let _src_t = dom.push_text(src, "developer.mozilla.org");
        let date = dom.push_element(card, "div", &[("id", "date")]);
        let _date_t = dom.push_text(date, "6 months ago");
        let title = dom.push_element(card, "div", &[("id", "title")]);
        let _title_t = dom.push_text(
            title,
            "A very long spanning headline that exceeds the card width by a large margin to verify 1fr does not starve",
        );

        // 2. `auto / target-end` and `a 2 / a 3` and `[a]100px[b]100px[c]`
        let g1 = dom.push_element(body, "div", &[("id", "g1")]);
        let auto_end = dom.push_element(g1, "div", &[("id", "auto-end")]);
        let g2 = dom.push_element(body, "div", &[("id", "g2")]);
        let nth_ident = dom.push_element(g2, "div", &[("id", "nth-ident")]);
        let g3 = dom.push_element(body, "div", &[("id", "g3")]);
        let compact = dom.push_element(g3, "div", &[("id", "compact")]);
        dom.finalize_tree();

        let vp = Viewport {
            width: 800.0,
            height: 600.0,
        };
        let css = r#"
            body { margin: 0; }
            #card { display: grid; width: 400px; grid-template-columns: 1fr max-content; }
            #src { grid-column: 1; grid-row: 1; }
            #date { grid-column: 2; grid-row: 1; }
            #title { grid-column: 1 / 3; grid-row: 2; }
            #g1 { display: grid; width: 150px; grid-template-columns: 50px 50px [target-end] 50px; }
            #auto-end { grid-column: auto / target-end; height: 20px; }
            #g2 { display: grid; width: 150px; grid-template-columns: repeat(3, [a] 50px); }
            #nth-ident { grid-column: a 2 / a 3; height: 20px; }
            #g3 { display: grid; width: 200px; grid-template-columns: [a]100px[b]100px[c]; }
            #compact { grid-column: b / c; height: 20px; }
        "#;
        let styles = compute_styles_from_css(&dom, &[css], vp, InteractionState::default());
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let r_src = layout.rect_of(src);
        let r_date = layout.rect_of(date);
        assert!(
            r_src[2] > 150.0 && r_date[0] >= r_src[0] + r_src[2] - 0.5,
            "1fr column must not starve under spanning item: src={r_src:?} date={r_date:?}"
        );

        let r_auto_end = layout.rect_of(auto_end);
        assert!(
            (r_auto_end[0] - 50.0).abs() < 0.5 && (r_auto_end[2] - 50.0).abs() < 0.5,
            "auto / target-end must place in col 2 (x=50, w=50), got {r_auto_end:?}"
        );

        let r_nth = layout.rect_of(nth_ident);
        assert!(
            (r_nth[0] - 50.0).abs() < 0.5 && (r_nth[2] - 50.0).abs() < 0.5,
            "a 2 / a 3 must place in col 2 (x=50, w=50), got {r_nth:?}"
        );

        let r_compact = layout.rect_of(compact);
        assert!(
            (r_compact[0] - 100.0).abs() < 0.5 && (r_compact[2] - 100.0).abs() < 0.5,
            "[a]100px[b]100px[c] with b / c must place at x=100, w=100, got {r_compact:?}"
        );
    }

    #[test]
    fn column_flex_min_height_auto_and_svg_exact_clamp() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let col = dom.push_element(body, "div", &[("id", "col")]);
        let item_a = dom.push_element(col, "div", &[("id", "a")]);
        let _inner = dom.push_element(item_a, "div", &[("id", "inner")]);
        let item_b = dom.push_element(col, "div", &[("id", "b")]);

        let wrap = dom.push_element(body, "div", &[("id", "wrap")]);
        let svg = dom.push_element(wrap, "svg", &[("viewBox", "0 0 200 100")]);
        dom.finalize_tree();

        let vp = Viewport {
            width: 800.0,
            height: 600.0,
        };
        let css = r#"
            body { margin: 0; }
            #col { display: flex; flex-direction: column; width: 100px; height: 120px; }
            #a, #b { flex: 1 1 0px; }
            #inner { height: 90px; }
            #wrap { width: 120px; }
            svg { display: block; }
        "#;
        let styles = compute_styles_from_css(&dom, &[css], vp, InteractionState::default());
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());

        let ra = layout.rect_of(item_a);
        let rb = layout.rect_of(item_b);
        assert!(
            (ra[3] - 90.0).abs() < 0.5 && (rb[3] - 30.0).abs() < 0.5,
            "column min-height: auto must protect 90px inner child (90/30), got a={ra:?} b={rb:?}"
        );

        let r_svg = layout.rect_of(svg);
        assert_eq!(
            (r_svg[2], r_svg[3]),
            (120.0, 60.0),
            "svg viewBox 0 0 200 100 in 120px container must clamp to exact 120x60, got {r_svg:?}"
        );
    }

    fn layout_one(
        html_build: impl FnOnce(&mut DomArena, NodeId) -> Vec<NodeId>,
        css: &str,
    ) -> (Vec<NodeId>, LayoutArena) {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let ids = html_build(&mut dom, body);
        dom.finalize_tree();
        let vp = Viewport {
            width: 600.0,
            height: 400.0,
        };
        let styles = compute_styles_from_css(&dom, &[css], vp, InteractionState::default());
        let layout = layout_document(&dom, &styles, vp, test_fonts(), &ImageSizes::new());
        (ids, layout)
    }

    #[test]
    fn parent_and_first_child_top_margins_collapse() {
        // CSS 2.1 §8.3.1: body (8px) + first child (100px) collapse to 100px; a border or a BFC
        // root parent prevents it; a fieldset / flex item / BFC-after-float keeps them separate.
        let build = |dom: &mut DomArena, body: NodeId| {
            let wrap = dom.push_element(body, "div", &[("id", "wrap")]);
            let inner = dom.push_element(wrap, "div", &[("id", "inner")]);
            dom.push_text(inner, "x");
            let bordered = dom.push_element(body, "div", &[("class", "bordered")]);
            let inner2 = dom.push_element(bordered, "div", &[("class", "m50")]);
            dom.push_text(inner2, "y");
            vec![wrap, inner, bordered, inner2]
        };
        let css = "body{margin:8px} #wrap{margin:0} #inner{margin-top:100px;height:10px}\
                   .bordered{border-top:1px solid;margin-top:0} .m50{margin-top:50px;height:10px}";
        let (ids, l) = layout_one(build, css);
        // body 8 collapsed with wrap 0 and inner 100 => inner border box starts at y = 100.
        assert_eq!(l.rect_of(ids[1])[1], 100.0, "collapsed through body+wrap");
        assert_eq!(l.rect_of(ids[0])[1], 100.0, "wrap shares the collapsed edge");
        // Border on the parent: child margin stays inside (1px border + 50px).
        let b = l.rect_of(ids[2]);
        assert_eq!(l.rect_of(ids[3])[1], b[1] + 1.0 + 50.0);
    }

    #[test]
    fn fixed_table_layout_uses_col_and_first_row_widths() {
        // CSS 2.1 §17.5.2.1: widths come from <col>/first-row cells, not content; leftover space
        // is shared by unspecified columns; a table narrower than its columns widens.
        let build = |dom: &mut DomArena, body: NodeId| {
            let table = dom.push_element(body, "table", &[("id", "t")]);
            dom.push_element(table, "col", &[("id", "c1")]);
            let tr = dom.push_element(table, "tr", &[]);
            let a = dom.push_element(tr, "td", &[("id", "a")]);
            dom.push_text(a, "a very long cell text that would widen an auto layout table");
            let b = dom.push_element(tr, "td", &[("id", "b")]);
            dom.push_text(b, "b");
            let c = dom.push_element(tr, "td", &[("id", "c")]);
            dom.push_text(c, "c");
            vec![table, a, b, c]
        };
        let css = "table{table-layout:fixed;width:300px;border-spacing:0} #c1{width:100px} td{padding:0}";
        let (ids, l) = layout_one(build, css);
        assert_eq!(l.rect_of(ids[0])[2], 300.0);
        assert_eq!(l.rect_of(ids[1])[2], 100.0, "col width honoured");
        assert_eq!(l.rect_of(ids[2])[2], 100.0, "remaining space split equally");
        assert_eq!(l.rect_of(ids[3])[2], 100.0);
    }

    #[test]
    fn line_height_below_normal_is_honoured_not_clamped() {
        // CSS 2.1 §10.8.1: `line-height: 1` / `10px` / `0` on a 20px font give lines of exactly
        // that height (half-leading may be negative); no UA minimum applies.
        let build = |dom: &mut DomArena, body: NodeId| {
            let a = dom.push_element(body, "div", &[("id", "a")]);
            dom.push_text(a, "x");
            let b = dom.push_element(body, "div", &[("id", "b")]);
            dom.push_text(b, "x");
            let c = dom.push_element(body, "div", &[("id", "c")]);
            dom.push_text(c, "x");
            vec![a, b, c]
        };
        let css = "div{font-size:20px} #a{line-height:1} #b{line-height:10px} #c{line-height:0}";
        let (ids, l) = layout_one(build, css);
        assert_eq!(l.rect_of(ids[0])[3], 20.0);
        assert_eq!(l.rect_of(ids[1])[3], 10.0);
        assert_eq!(l.rect_of(ids[2])[3], 0.0);
    }

    fn texts(layout: &LayoutArena) -> Vec<(f32, f32, String, f32, f32)> {
        layout
            .display_list
            .iter()
            .filter_map(|c| match c {
                DrawCmd::DrawText {
                    x,
                    y,
                    text,
                    width,
                    letter_spacing,
                    ..
                } => Some((*x, *y, text.clone(), *width, *letter_spacing)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn text_transform_letter_spacing_and_indent_reach_display_list() {
        let (_, layout) = layout_one(
            |dom, body| {
                let up = dom.push_element(body, "p", &[("id", "up")]);
                dom.push_text(up, "hello world");
                let ls = dom.push_element(body, "p", &[("id", "ls")]);
                dom.push_text(ls, "abcd");
                let plain = dom.push_element(body, "p", &[("id", "plain")]);
                dom.push_text(plain, "abcd");
                let ind = dom.push_element(body, "p", &[("id", "ind")]);
                dom.push_text(ind, "Indented");
                vec![]
            },
            r#"
                body { margin: 0; font: 16px sans-serif; }
                p { margin: 0; }
                #up { text-transform: uppercase; }
                #ls { letter-spacing: 5px; }
                #ind { text-indent: 30px; }
            "#,
        );
        let t = texts(&layout);
        assert!(t.iter().any(|r| r.2 == "HELLO WORLD"), "uppercase run missing: {t:?}");
        let spaced = t.iter().find(|r| r.4 == 5.0).expect("letter-spaced run");
        let plain = t.iter().find(|r| r.2 == "abcd" && r.4 == 0.0).expect("plain run");
        assert!(
            (spaced.3 - (plain.3 + 4.0 * 5.0)).abs() < 0.01,
            "letter-spacing adds 5px per glyph: {spaced:?} vs {plain:?}"
        );
        let ind = t.iter().find(|r| r.2 == "Indented").expect("indented run");
        assert!((ind.0 - 30.0).abs() < 0.01, "first line starts at text-indent: {ind:?}");
    }

    #[test]
    fn negative_text_indent_moves_image_replacement_text_out_of_its_clip() {
        let (_, layout) = layout_one(
            |dom, body| {
                let h1 = dom.push_element(body, "h1", &[]);
                dom.push_text(h1, "Palisade Magazine");
                vec![]
            },
            r#"
                body { margin: 0; }
                h1 { margin: 0; width: 196px; height: 64px; overflow: hidden;
                     text-indent: -999em; letter-spacing: -1000 em; font-size: 26px; }
            "#,
        );
        let t = texts(&layout);
        let run = t.iter().find(|r| r.2.contains("Palisade")).expect("logo text run");
        // -999em clamps to the CompactLength floor (-8192px) and the whole run lies left of 0,
        // so the rasterizer's O(1) left-edge cull (`x + width + font_size < clip.x0`) skips it.
        assert!(run.0 <= -8000.0, "text pushed far left: {run:?}");
        assert!(run.0 + run.3 + 26.0 < 0.0, "run must end left of the clip: {run:?}");
        assert_eq!(run.4, 0.0, "invalid `-1000 em` must not apply");
    }

    #[test]
    fn inline_padding_bleeds_past_line_box_and_paints_background_image() {
        let (_, layout) = layout_one(
            |dom, body| {
                let div = dom.push_element(body, "div", &[]);
                let a = dom.push_element(div, "a", &[("id", "tab")]);
                dom.push_text(a, "TAB");
                vec![]
            },
            r#"
                body { margin: 0; font: 11px sans-serif; }
                div { line-height: 16px; }
                #tab { background: #cc6600 url(tab.png) repeat-x top left; padding: 4px 7px 40px 7px; }
            "#,
        );
        let fill = layout
            .display_list
            .iter()
            .find_map(|c| match c {
                DrawCmd::FillRect { rect, color, .. } if *color == Color::rgb(0xcc, 0x66, 0x00) => {
                    Some(*rect)
                }
                _ => None,
            })
            .expect("tab background fill");
        assert!(fill[3] > 50.0, "4px + content + 40px padding must not clamp to line-height: {fill:?}");
        let bg_img = layout.display_list.iter().find_map(|c| match c {
            DrawCmd::BackgroundImage { rect, .. } => Some(*rect),
            _ => None,
        });
        assert_eq!(bg_img, Some(fill), "inline background-image layer shares the pill rect");
    }

    #[test]
    fn table_height_attribute_is_a_minimum() {
        let (ids, layout) = layout_one(
            |dom, body| {
                let table = dom.push_element(body, "table", &[("height", "20")]);
                let tr = dom.push_element(table, "tr", &[]);
                let td = dom.push_element(tr, "td", &[]);
                dom.push_element(td, "div", &[]);
                let after = dom.push_element(body, "p", &[]);
                vec![table, after]
            },
            r#"body { margin: 0; } div { height: 100px; } p { margin: 0; height: 10px; }"#,
        );
        let tr = layout.rect_of(ids[0]);
        let ar = layout.rect_of(ids[1]);
        assert!(tr[3] >= 100.0, "table grows to fit its rows: {tr:?}");
        assert!(ar[1] >= tr[1] + tr[3] - 0.5, "following content is not overlapped: {ar:?} {tr:?}");
    }
}
