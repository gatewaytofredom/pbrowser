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
pub mod table;

use core_arena::{DomArena, NodeId, NodeKind, TagId};
use css::{Color, StyleTable, Viewport};

pub use block::BlockFC;
pub use display_list::{
    DisplayList, DrawCmd, FormValues, HitKind, HitResult, ImageSizes, LayoutArena,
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

    let root_margin_top = BoxEdges::resolve(styles.box_style(root), viewport.width)
        .margin_top
        .max(0.0);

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

    let out = dispatch_layout(&mut ctx, root, constraints);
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
        assert!(
            r_plot[0] + r_plot[2] <= r_info[0],
            "Plot heading should not overlap right-floated infobox: r_plot={r_plot:?}, r_info={r_info:?}"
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
}
