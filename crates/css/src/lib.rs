//! CSS 1 (+ practical CSS 2.1) parser, bloom-accelerated selector matcher, cascade,
//! inheritance, UA stylesheet, and cache-line-aligned `StyleTable`.

pub mod cascade;
pub mod color;
pub mod math;
pub mod media;
pub mod parser;
pub mod properties;
pub mod style;
pub mod ua;
pub mod vars;

pub use cascade::{
    CompiledStylesheet, InteractionState, compute_styles, compute_styles_compiled,
    compute_styles_from_css, element_matches, query_selector, query_selector_all,
};
pub use color::{parse_color, parse_legacy_html_color};
pub use math::{
    MathContext, MathExpr, MathResult, eval_math_length, eval_math_px, parse_math_expr,
    resolve_math_tokens,
};
pub use parser::{
    AttrOp, AttrSelector, Combinator, ComplexSelector, CompoundSelector, Declaration, PseudoClass,
    PseudoElement, Specificity, StyleRule, Stylesheet, extract_stylesheet_imports,
    parse_complex_selector, parse_declarations, parse_inline_declarations, parse_selector_list,
    parse_stylesheet,
};
pub use style::{
    AlignContent, AlignItems, AlignSelf, BackgroundImage, BackgroundPosition, BackgroundRepeat,
    BackgroundSize, BackgroundStyle, BorderCollapse, BorderStyle, BoxAlignmentStyle, BoxSizing,
    BoxStyle, Clear, Color, CompactLength, Display, FlexDirection, FlexStyle, FlexWrap, Float,
    FontFamily, FontStyle, GradientStop, GridStyle, GridTrack, InheritedStyle, JustifyContent,
    JustifyItems, JustifySelf, LinearGradient, ListStyleType, OutlineStyleData, Overflow,
    OverflowWrap, Position, PseudoElementStyle, RadialGradient, StyleStats, StyleTable, TextAlign,
    TextTransform,
    TextDecoration, TextOverflow, TextWrapStyle, Transform2D, VerticalAlign, Viewport, Visibility,
    WhiteSpace, WordBreak,
};
pub use ua::UA_STYLESHEET;
pub use vars::{CustomPropertyTable, is_custom_property};

#[cfg(test)]
mod tests {
    use super::*;
    use core_arena::DomArena;

    #[test]
    fn struct_size_invariants() {
        assert!(
            std::mem::size_of::<InheritedStyle>() <= 32,
            "InheritedStyle size {} > 32",
            std::mem::size_of::<InheritedStyle>()
        );
        assert!(
            std::mem::size_of::<BoxStyle>() <= 64,
            "BoxStyle size {} > 64",
            std::mem::size_of::<BoxStyle>()
        );
    }

    #[test]
    fn compact_length_roundtrip() {
        assert!(CompactLength::AUTO.is_auto());
        assert!(CompactLength::NONE.is_none());
        assert_eq!(CompactLength::AUTO.resolve(800.0), None);

        let px = CompactLength::px(123.5);
        assert_eq!(px.to_px_raw(), Some(123.5));
        assert_eq!(px.resolve(800.0), Some(123.5));

        let neg = CompactLength::px(-42.0);
        assert_eq!(neg.to_px_raw(), Some(-42.0));

        let pct = CompactLength::percent(85.0);
        assert_eq!(pct.to_percent_raw(), Some(85.0));
        assert!((pct.resolve(1000.0).unwrap() - 850.0).abs() < 0.01);
    }

    #[test]
    fn color_parsing_formats() {
        assert_eq!(parse_color("#f0a"), Some(Color::rgb(255, 0, 170)));
        assert_eq!(parse_color("#112233"), Some(Color::rgb(0x11, 0x22, 0x33)));
        assert_eq!(parse_color("#f008"), Some(Color::rgba(255, 0, 0, 0x88)));
        assert_eq!(
            parse_color("#11223380"),
            Some(Color::rgba(0x11, 0x22, 0x33, 0x80))
        );
        assert_eq!(parse_color("rgb(10, 20, 30)"), Some(Color::rgb(10, 20, 30)));
        assert_eq!(
            parse_color("rgba(10, 20, 30, 0.5)"),
            Some(Color::rgba(10, 20, 30, 128))
        );
        assert_eq!(parse_color("transparent"), Some(Color::TRANSPARENT));
        assert_eq!(parse_color("rebeccapurple"), Some(Color::rgb(102, 51, 153)));
        assert_eq!(
            parse_legacy_html_color("ff6600"),
            Some(Color::rgb(255, 102, 0))
        );
        assert_eq!(
            parse_color("light-dark(#eee, #222)"),
            Some(Color::rgb(0xee, 0xee, 0xee))
        );
        assert_eq!(
            parse_color("light-dark(rgb(10, 20, 30), rgb(40, 50, 60))"),
            Some(Color::rgb(10, 20, 30))
        );
        // HSL / HSLA (legacy comma and CSS Color 4 space/slash syntax)
        assert_eq!(parse_color("hsl(0, 0%, 0%)"), Some(Color::rgb(0, 0, 0)));
        assert_eq!(parse_color("hsl(0, 0%, 100%)"), Some(Color::rgb(255, 255, 255)));
        assert_eq!(parse_color("hsl(0, 100%, 50%)"), Some(Color::rgb(255, 0, 0)));
        assert_eq!(parse_color("hsl(120deg, 100%, 50%)"), Some(Color::rgb(0, 255, 0)));
        assert_eq!(parse_color("hsl(0.5turn 100% 50% / 50%)"), Some(Color::rgba(0, 255, 255, 128)));
        assert_eq!(parse_color("hsla(240, 100%, 50%, 0.5)"), Some(Color::rgba(0, 0, 255, 128)));
        assert_eq!(parse_color("hsl(-120, 100%, 50%)"), Some(Color::rgb(0, 0, 255)));
        // Rust Book `.light` theme callout colors
        assert_eq!(parse_color("hsl(197, 37%, 96%)"), Some(Color::rgb(241, 246, 249)));
        assert_eq!(parse_color("hsl(197, 37%, 91%)"), Some(Color::rgb(224, 236, 241)));
        // CSS Color 4 hsl() edge cases: turn/rad/scientific notation/none
        assert_eq!(parse_color("hsl(600deg, 75%, 50%)"), Some(Color::rgb(32, 32, 223)));
        assert_eq!(parse_color("hsl(2.6666666666turn, 75%, 50%)"), Some(Color::rgb(32, 32, 223)));
        assert_eq!(parse_color("hsl(1.2e2, 75%, 50%, 0.6)"), Some(Color::rgba(32, 223, 32, 153)));
        assert_eq!(parse_color("hsl(none none none / none)"), Some(Color::rgba(0, 0, 0, 0)));
        assert_eq!(parse_color("hsl(none 100% 50%)"), Some(Color::rgb(255, 0, 0)));
        assert_eq!(parse_color("hsl(120 none 50%)"), Some(Color::rgb(128, 128, 128)));
        assert_eq!(parse_color("hsl(120 80% none)"), Some(Color::rgb(0, 0, 0)));
        assert_eq!(parse_color("hsl(120 100% 50% / none)"), Some(Color::rgba(0, 255, 0, 0)));
        assert_eq!(parse_color("hsl(none, 100%, 50%)"), None);
        // CSS Color 4 hwb(), oklab(), oklch()
        assert_eq!(parse_color("hwb(100 40% 60%)"), Some(Color::rgb(0x66, 0x66, 0x66)));
        assert_eq!(parse_color("hwb(120 50% 0% / 0.5)"), Some(Color::rgba(128, 255, 128, 128)));
        assert_eq!(parse_color("oklab(51.975% -0.1403 0.10768)"), Some(Color::rgb(0, 128, 0)));
        assert_eq!(parse_color("oklch(51.975% 0.17686 142.495)"), Some(Color::rgb(0, 128, 0)));
        assert_eq!(parse_color("oklab(none none none / none)"), Some(Color::rgba(0, 0, 0, 0)));
        // Scientific notation lengths (border-radius normalization)
        assert_eq!(
            properties::parse_length("3.40282e+38px", false, false),
            Some(properties::LengthSpec::Px(3.40282e+38))
        );
        assert_eq!(
            properties::parse_length("10em", false, false),
            Some(properties::LengthSpec::Em(10.0))
        );
        // Non-translate transform functions parse as TransformSpec::Other
        assert_eq!(
            properties::parse_transform("rotate(0deg)"),
            Some(properties::TransformSpec::Other)
        );
    }

    #[test]
    fn background_image_size_position_repeat_cascade() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let d1 = dom.push_element(body, "div", &[("id", "d1")]);
        let d2 = dom.push_element(body, "div", &[("id", "d2")]);
        let d3 = dom.push_element(body, "div", &[("id", "d3")]);
        dom.finalize_tree();

        let table = compute_styles_from_css(
            &dom,
            &[
                "#d1 { background-image: url(\"data:image/svg+xml,%3Csvg/%3E\"); background-size: 0.2px 0.2px; background-position: -100px -100px; background-repeat: no-repeat; }",
                "#d2 { background: linear-gradient(to right, red, blue 50%, green); }",
                "#d3 { background-image: radial-gradient(circle at center, #fff, #000); background-size: cover; }",
            ],
            Viewport::default(),
            InteractionState::default(),
        );
        let bg1 = table.background(d1).expect("d1 background");
        assert!(matches!(bg1.image, BackgroundImage::Url(_)));
        assert_eq!(bg1.repeat, BackgroundRepeat::NoRepeat);
        let bg2 = table.background(d2).expect("d2 background");
        match &bg2.image {
            BackgroundImage::LinearGradient(g) => {
                assert_eq!(g.angle_deg, 90.0);
                assert_eq!(g.stops.len(), 3);
            }
            other => panic!("expected linear-gradient, got {other:?}"),
        }
        let bg3 = table.background(d3).expect("d3 background");
        assert_eq!(bg3.size, BackgroundSize::Cover);
        assert!(matches!(bg3.image, BackgroundImage::RadialGradient(_)));
    }

    #[test]
    fn invalid_var_attr_content_and_gradient_currentcolor() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let div = dom.push_element(body, "div", &[("class", "foo"), ("bar", "hello")]);
        let fb = dom.push_element(body, "div", &[("class", "fb")]);
        dom.finalize_tree();

        let table = compute_styles_from_css(
            &dom,
            &[
                "div { color: red; color: var(--missing); background: linear-gradient(currentColor, white); }",
                ".foo::before { content: attr(bar); }",
                ".fb::before { content: attr(bar, \"fallback!\"); }",
            ],
            Viewport::default(),
            InteractionState::default(),
        );
        // Invalid var(--missing) resets `color` to `inherit` (black), not `red`
        assert_eq!(table.inherited(div).color, Color::BLACK);
        assert_eq!(table.before(div).unwrap().content, "hello");
        assert_eq!(table.before(fb).unwrap().content, "fallback!");
        match &table.background(div).unwrap().image {
            BackgroundImage::LinearGradient(g) => {
                assert_eq!(g.stops[0].color, Color::BLACK);
            }
            other => panic!("expected linear-gradient, got {other:?}"),
        }
    }

    #[test]
    fn has_pseudo_case_insensitive_html_attrs_and_css_nesting() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let a_hit = dom.push_element(body, "a", &[("href", "#")]);
        let em = dom.push_element(a_hit, "em", &[]);
        let _span = dom.push_element(em, "span", &[]);
        let a_miss = dom.push_element(body, "a", &[("href", "#")]);
        let _sib = dom.push_element(a_miss, "b", &[]);
        let d_type = dom.push_element(body, "div", &[("type", "ONE")]);
        let d_test = dom.push_element(body, "div", &[("test", "TWO")]);
        let parent = dom.push_element(body, "div", &[("class", "parent")]);
        let child = dom.push_element(parent, "span", &[]);
        dom.finalize_tree();

        let table = compute_styles_from_css(
            &dom,
            &[
                "a:has(span) { color: rgb(255, 165, 0); }",
                "div[type=one] { background-color: red; }",
                "div[test=two] { background-color: green; }",
                ".parent { & > span { color: green; } }",
            ],
            Viewport::default(),
            InteractionState::default(),
        );
        assert_eq!(table.inherited(a_hit).color, Color::rgb(255, 165, 0));
        assert_ne!(table.inherited(a_miss).color, Color::rgb(255, 165, 0));
        assert_eq!(table.box_style(d_type).background_color, Color::rgb(255, 0, 0));
        assert_eq!(table.box_style(d_test).background_color, Color::TRANSPARENT);
        assert_eq!(table.inherited(child).color, Color::rgb(0, 128, 0));
    }

    #[test]
    fn typed_attr_with_px_and_fallback() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let d_px = dom.push_element(body, "div", &[("class", "px"), ("foo", "200")]);
        let d_fb = dom.push_element(body, "div", &[("class", "fb"), ("foo", "invalid")]);
        let d_str = dom.push_element(body, "div", &[("class", "str")]);
        dom.finalize_tree();

        let table = compute_styles_from_css(
            &dom,
            &[
                ".px { width: attr(foo px); }",
                ".fb { width: attr(foo px, 150px); }",
                ".str::before { content: attr(foo raw-string, \"WHF!\"); }",
            ],
            Viewport::default(),
            InteractionState::default(),
        );
        assert_eq!(table.box_style(d_px).width, CompactLength::px(200.0));
        assert_eq!(table.box_style(d_fb).width, CompactLength::px(150.0));
        assert_eq!(table.before(d_str).unwrap().content, "WHF!");
    }

    #[test]
    fn ua_pre_font_size_and_table_text_align_reset() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let pre = dom.push_element(body, "pre", &[]);
        let center = dom.push_element(body, "center", &[]);
        let table_el = dom.push_element(center, "table", &[]);
        let tr = dom.push_element(table_el, "tr", &[]);
        let td = dom.push_element(tr, "td", &[]);
        dom.finalize_tree();

        let table = compute_styles_from_css(
            &dom,
            &["html { background: light-dark(#eee, #222); }"],
            Viewport::default(),
            InteractionState::default(),
        );
        assert_eq!(table.inherited(pre).font_size, 13.0);
        assert_eq!(table.inherited(center).text_align, TextAlign::Center);
        assert_eq!(table.inherited(table_el).text_align, TextAlign::Left);
        assert_eq!(table.inherited(td).text_align, TextAlign::Left);
        assert_eq!(
            table.box_style(html).background_color,
            Color::rgb(0xee, 0xee, 0xee)
        );
    }

    #[test]
    fn stylesheet_parser_media_and_error_recovery() {
        let css = r#"
            /* leading comment */
            @charset "utf-8";
            @keyframes spin { from { opacity: 0; } to { opacity: 1; } }
            @font-face { font-family: "Test"; src: url("x.woff2"); }
            @supports (display: subgrid) { .ignored { color: red; } }
            @media print { body { color: purple; } }
            @media screen and (min-width: 800px) {
                div.card { width: 600px; margin: 0 auto; }
            }
            @media screen and (max-width: 500px) {
                div.card { width: 100%; }
            }
            p { color: #333 !important; padding: 4px 8px; }
        "#;
        let sheet = parse_stylesheet(css, Viewport { width: 1280.0, height: 800.0 });
        assert_eq!(sheet.rules.len(), 2);
        assert_eq!(sheet.rules[0].declarations.len(), 2);
        assert_eq!(sheet.rules[1].declarations[0].important, true);
    }

    #[test]
    fn specificity_cascade_important_and_inline() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let p = dom.push_element(
            body,
            "p",
            &[("id", "lead"), ("class", "intro"), ("style", "color: green")],
        );
        let p2 = dom.push_element(body, "p", &[("id", "lead2"), ("class", "intro")]);
        dom.finalize_tree();

        let css = r#"
            p { color: black; font-size: 14px; }
            .intro { color: blue; font-size: 18px !important; }
            #lead { color: red; }
            #lead2 { color: red; font-size: 20px; }
        "#;
        let table = compute_styles_from_css(
            &dom,
            &[css],
            Viewport::default(),
            InteractionState::default(),
        );

        // Inline style overrides #lead for `color`, while `!important` on `.intro` wins for `font-size`.
        assert_eq!(table.inherited(p).color, Color::rgb(0, 128, 0));
        assert_eq!(table.inherited(p).font_size, 18.0);

        // `#lead2` beats `.intro` for `color`, but `.intro`'s `!important` beats `#lead2` for `font-size`.
        assert_eq!(table.inherited(p2).color, Color::rgb(255, 0, 0));
        assert_eq!(table.inherited(p2).font_size, 18.0);
    }

    #[test]
    fn combinators_pseudo_classes_and_attrs() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let ul = dom.push_element(body, "ul", &[("class", "menu")]);
        let li1 = dom.push_element(ul, "li", &[]);
        let a1 = dom.push_element(li1, "a", &[("href", "https://example.com")]);
        let li2 = dom.push_element(ul, "li", &[]);
        let inp = dom.push_element(li2, "input", &[("type", "submit")]);
        dom.finalize_tree();

        let css = r#"
            ul.menu > li:first-child { background-color: #eeeeee; }
            li + li { margin-top: 10px; }
            ul a[href]:link { color: #ff0000; }
            input[type="submit"] { background-color: #cccccc; }
        "#;
        let table = compute_styles_from_css(
            &dom,
            &[css],
            Viewport::default(),
            InteractionState::default(),
        );

        assert_eq!(
            table.box_style(li1).background_color,
            Color::rgb(0xee, 0xee, 0xee)
        );
        assert_eq!(table.box_style(li2).margin_top().to_px_raw(), Some(10.0));
        assert_eq!(table.inherited(a1).color, Color::rgb(255, 0, 0));
        assert_eq!(
            table.box_style(inp).background_color,
            Color::rgb(0xcc, 0xcc, 0xcc)
        );
    }

    #[test]
    fn bloom_fast_reject_stats_and_no_false_negatives() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let mut target_nodes = Vec::new();
        for i in 0..100 {
            let cls = if i % 10 == 0 { "special" } else { "plain" };
            let n = dom.push_element(body, "div", &[("class", cls)]);
            if i % 10 == 0 {
                target_nodes.push(n);
            }
        }
        dom.finalize_tree();

        let css = r#"
            .special { background-color: #123456; }
            .plain { color: #222222; }
        "#;
        let table = compute_styles_from_css(
            &dom,
            &[css],
            Viewport::default(),
            InteractionState::default(),
        );

        for n in target_nodes {
            assert_eq!(
                table.box_style(n).background_color,
                Color::rgb(0x12, 0x34, 0x56)
            );
        }
        assert!(table.stats.bloom_checks > 0);
        assert!(table.stats.bloom_rejects > 0);
        assert!(table.stats.bloom_reject_rate() > 0.3);
    }

    #[test]
    fn ua_stylesheet_and_presentational_hints() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let head = dom.push_element(html, "head", &[]);
        let script = dom.push_element(head, "script", &[]);
        let body = dom.push_element(html, "body", &[("bgcolor", "#f6f6ef")]);
        let table_el = dom.push_element(
            body,
            "table",
            &[
                ("width", "85%"),
                ("align", "center"),
                ("cellpadding", "4"),
                ("cellspacing", "0"),
                ("border", "1"),
            ],
        );
        let tr = dom.push_element(table_el, "tr", &[]);
        let td = dom.push_element(tr, "td", &[("bgcolor", "ff6600")]);
        let h1 = dom.push_element(body, "h1", &[]);
        dom.finalize_tree();

        let table = compute_styles_from_css(
            &dom,
            &[],
            Viewport::default(),
            InteractionState::default(),
        );

        assert_eq!(table.box_style(head).display, Display::None);
        assert_eq!(table.box_style(script).display, Display::None);
        assert_eq!(
            table.box_style(body).background_color,
            Color::rgb(0xf6, 0xf6, 0xef)
        );
        assert_eq!(table.box_style(table_el).display, Display::Table);
        assert_eq!(table.box_style(table_el).width.to_percent_raw(), Some(85.0));
        assert!(table.box_style(table_el).margin_left().is_auto());
        assert!(table.box_style(table_el).margin_right().is_auto());
        assert_eq!(table.inherited(table_el).border_spacing_px(), 0.0);
        assert_eq!(table.box_style(table_el).border_top_px(), 1.0);
        assert_eq!(table.box_style(td).padding_left().to_px_raw(), Some(4.0));
        assert_eq!(table.box_style(td).border_top_px(), 1.0);
        assert_eq!(
            table.box_style(td).background_color,
            Color::rgb(0xff, 0x66, 0x00)
        );
        assert_eq!(table.inherited(h1).font_size, 32.0);
        assert!(table.inherited(h1).line_height >= 35.0);
        assert!(table.inherited(h1).is_bold());
    }

    #[test]
    fn shorthands_and_inheritance() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let div = dom.push_element(body, "div", &[]);
        let text = dom.push_text(div, "hello");
        dom.finalize_tree();

        let css = r#"
            div {
                margin: 10px 20px 30px;
                padding: 5px 15px;
                border: 2px solid #00ff00;
                background: url(foo.png) no-repeat #abcdef;
                font: italic bold 20px/1.5 monospace;
                list-style: square inside;
            }
        "#;
        let table = compute_styles_from_css(
            &dom,
            &[css],
            Viewport::default(),
            InteractionState::default(),
        );

        let b = table.box_style(div);
        assert_eq!(b.margin_top().to_px_raw(), Some(10.0));
        assert_eq!(b.margin_right().to_px_raw(), Some(20.0));
        assert_eq!(b.margin_bottom().to_px_raw(), Some(30.0));
        assert_eq!(b.margin_left().to_px_raw(), Some(20.0));
        assert_eq!(b.padding_top().to_px_raw(), Some(5.0));
        assert_eq!(b.padding_right().to_px_raw(), Some(15.0));
        assert_eq!(b.border_top_px(), 2.0);
        assert_eq!(b.border_color, Color::rgb(0, 255, 0));
        assert_eq!(b.background_color, Color::rgb(0xab, 0xcd, 0xef));

        let inh = table.inherited(text);
        assert_eq!(inh.font_style, FontStyle::Italic);
        assert_eq!(inh.font_weight, 700);
        assert_eq!(inh.font_size, 20.0);
        assert_eq!(inh.line_height, 30.0);
        assert_eq!(inh.font_family, FontFamily::Monospace);
        assert_eq!(inh.list_style_type, ListStyleType::Square);
    }

    #[test]
    fn custom_properties_inheritance_fallback_and_cycles_e2e() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let card = dom.push_element(body, "div", &[("class", "card")]);
        let badge = dom.push_element(
            card,
            "span",
            &[("class", "badge"), ("style", "--fg: #00aa00")],
        );
        let cyclic = dom.push_element(body, "div", &[("class", "cyclic")]);
        dom.finalize_tree();

        let css = r#"
            :root {
                --bg: #f5f5f5;
                --fg: #222222;
                --pad: 12px;
                --alias-bg: var(--bg);
            }
            .card {
                background-color: var(--alias-bg);
                color: var(--fg);
                padding: var(--pad) var(--missing-pad, 24px);
            }
            .badge {
                color: var(--fg);
                background-color: var(--does-not-exist);
            }
            .cyclic {
                --a: var(--b);
                --b: var(--a);
                color: var(--a, #ff0000);
            }
        "#;

        let table = compute_styles_from_css(
            &dom,
            &[css],
            Viewport::default(),
            InteractionState::default(),
        );

        assert_eq!(
            table.box_style(card).background_color,
            Color::rgb(0xf5, 0xf5, 0xf5)
        );
        assert_eq!(table.inherited(card).color, Color::rgb(0x22, 0x22, 0x22));
        assert_eq!(table.box_style(card).padding_top().to_px_raw(), Some(12.0));
        assert_eq!(table.box_style(card).padding_right().to_px_raw(), Some(24.0));

        // Inline `--fg: #00aa00` overrides inherited `--fg`
        assert_eq!(table.inherited(badge).color, Color::rgb(0x00, 0xaa, 0x00));
        // Unresolved `var(--does-not-exist)` without fallback is ignored (transparent default)
        assert_eq!(table.box_style(badge).background_color, Color::TRANSPARENT);

        // Cyclic custom properties fall back to #ff0000
        assert_eq!(table.inherited(cyclic).color, Color::rgb(0xff, 0x00, 0x00));
    }

    #[test]
    fn math_functions_calc_min_max_clamp_and_var_composition_e2e() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let box1 = dom.push_element(body, "div", &[("class", "box1")]);
        let box2 = dom.push_element(body, "div", &[("class", "box2")]);
        dom.finalize_tree();

        let css = r#"
            :root {
                font-size: 20px;
                --gutter: 1rem;
            }
            .box1 {
                font-size: clamp(14px, 2vw, 24px);
                width: calc(2em + var(--gutter));
                padding-inline: min(50px, 2rem);
                margin-top: max(10px, 5vh);
            }
            .box2 {
                width: calc(100% / 4);
                height: calc(50vh - 10px);
            }
        "#;

        let vp = Viewport {
            width: 1000.0,
            height: 800.0,
        };
        let table = compute_styles_from_css(&dom, &[css], vp, InteractionState::default());

        // 2vw of 1000px = 20px, clamped in [14, 24] -> 20px
        assert_eq!(table.inherited(box1).font_size, 20.0);
        // 2em (40px) + 1rem (20px) = 60px
        assert_eq!(table.box_style(box1).width.to_px_raw(), Some(60.0));
        // min(50px, 2rem=40px) = 40px
        assert_eq!(table.box_style(box1).padding_left().to_px_raw(), Some(40.0));
        assert_eq!(
            table.box_style(box1).padding_right().to_px_raw(),
            Some(40.0)
        );
        // max(10px, 5vh=40px) = 40px
        assert_eq!(table.box_style(box1).margin_top().to_px_raw(), Some(40.0));

        // Pure percentage calc preserved
        assert_eq!(table.box_style(box2).width.to_percent_raw(), Some(25.0));
        // 50vh (400px) - 10px = 390px
        assert_eq!(table.box_style(box2).height.to_px_raw(), Some(390.0));
    }

    #[test]
    fn grid_style_tracks_placement_gaps_and_supports_grid() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let grid = dom.push_element(body, "div", &[("class", "layout")]);
        let inline_grid = dom.push_element(body, "div", &[("class", "inline-grid")]);
        let item1 = dom.push_element(grid, "div", &[("class", "item1")]);
        let item2 = dom.push_element(grid, "div", &[("class", "item2")]);
        let item3 = dom.push_element(grid, "div", &[("class", "item3")]);
        let plain = dom.push_element(body, "div", &[]);
        dom.finalize_tree();

        let css = r#"
            @supports (display: grid) {
                .layout {
                    display: grid;
                    grid-template-columns: 200px repeat(2, 1fr) minmax(100px, 300px) 25% auto;
                    grid-template-rows: min-content minmax(0, 1fr) max-content;
                    gap: 12px 24px;
                }
            }
            .inline-grid {
                display: inline-grid;
                grid-template-columns: [start] repeat(3, minmax(0, 1fr)) [end];
                row-gap: 8px;
                column-gap: 16px;
            }
            .item1 {
                grid-column: 1 / 3;
                grid-row: 2;
            }
            .item2 {
                grid-column: 2 / span 3;
                grid-row: 1 / -1;
            }
            .item3 {
                grid-column: span 2;
            }
        "#;

        let table = compute_styles_from_css(
            &dom,
            &[css],
            Viewport::default(),
            InteractionState::default(),
        );

        assert_eq!(table.box_style(grid).display, Display::Grid);
        assert!(table.box_style(grid).is_grid_container());
        let gs = table.grid_style(grid).expect("grid should have GridStyle");
        assert_eq!(
            gs.template_columns,
            vec![
                GridTrack::Px(200.0),
                GridTrack::Fr(1.0),
                GridTrack::Fr(1.0),
                GridTrack::MinMax(100.0, 300.0),
                GridTrack::Percent(25.0),
                GridTrack::Auto,
            ]
        );
        assert_eq!(
            gs.template_rows,
            vec![
                GridTrack::MinContent,
                GridTrack::Fr(1.0),
                GridTrack::MaxContent,
            ]
        );
        assert_eq!(gs.row_gap, 12.0);
        assert_eq!(gs.column_gap, 24.0);

        assert_eq!(table.box_style(inline_grid).display, Display::InlineGrid);
        let igs = table
            .grid_style(inline_grid)
            .expect("inline-grid should have GridStyle");
        assert_eq!(
            igs.template_columns,
            vec![GridTrack::Fr(1.0), GridTrack::Fr(1.0), GridTrack::Fr(1.0)]
        );
        assert_eq!(igs.row_gap, 8.0);
        assert_eq!(igs.column_gap, 16.0);

        let g1 = table.grid_style(item1).expect("item1 should have GridStyle");
        assert_eq!(g1.column_start, Some(1));
        assert_eq!(g1.column_end, Some(3));
        assert_eq!(g1.row_start, Some(2));
        assert_eq!(g1.row_end, None);

        let g2 = table.grid_style(item2).expect("item2 should have GridStyle");
        assert_eq!(g2.column_start, Some(2));
        assert_eq!(g2.column_end, Some(5));
        assert_eq!(g2.row_start, Some(1));
        assert_eq!(g2.row_end, Some(-1));

        let g3 = table.grid_style(item3).expect("item3 should have GridStyle");
        assert_eq!(g3.column_start, None);
        assert_eq!(g3.column_end, Some(2));

        // Sparse side-table: plain element has no GridStyle entry
        assert_eq!(table.grid_style(plain), None);
    }

    #[test]
    fn z_index_side_table_and_table_display_values() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let overlay = dom.push_element(body, "div", &[("class", "overlay")]);
        let behind = dom.push_element(body, "div", &[("class", "behind")]);
        let zero = dom.push_element(body, "div", &[("class", "zero")]);
        let reset = dom.push_element(body, "div", &[("class", "overlay reset")]);
        let row = dom.push_element(body, "div", &[("class", "tbl-row")]);
        let cell = dom.push_element(row, "div", &[("class", "tbl-cell")]);
        dom.finalize_tree();

        let css = r#"
            .overlay { position: absolute; z-index: 100; }
            .behind { position: relative; z-index: -5; }
            .zero { position: relative; z-index: 0; }
            .reset { z-index: auto; }
            .tbl-row { display: table-row; }
            .tbl-cell { display: table-cell; }
        "#;

        let table = compute_styles_from_css(
            &dom,
            &[css],
            Viewport::default(),
            InteractionState::default(),
        );

        assert_eq!(table.z_index(overlay), Some(100));
        assert_eq!(table.z_index(behind), Some(-5));
        assert_eq!(table.z_index(zero), Some(0));
        assert_eq!(table.z_index(reset), None);
        assert_eq!(table.z_index(body), None);

        assert_eq!(table.box_style(row).display, Display::TableRow);
        assert_eq!(table.box_style(cell).display, Display::TableCell);
    }

    #[test]
    fn python_and_sqlite_navbar_css_rules() {
        // Verify python.org `<link media="not print, braille, embossed, speech, tty">`
        assert!(media::media_query_matches(
            "not print, braille, embossed, speech, tty",
            Viewport::default()
        ));

        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let nav = dom.push_element(body, "nav", &[("class", "meta-navigation")]);
        let ul = dom.push_element(nav, "ul", &[]);
        let li = dom.push_element(ul, "li", &[]);
        let subnav = dom.push_element(li, "ul", &[("class", "subnav")]);
        let menu = dom.push_element(body, "div", &[("class", "menu mainmenu")]);
        let mul = dom.push_element(menu, "ul", &[]);
        let mli = dom.push_element(mul, "li", &[]);
        let mobile = dom.push_element(mul, "li", &[("class", "mobileonly")]);
        let search = dom.push_element(mul, "li", &[("class", "search")]);
        dom.finalize_tree();

        let css = r#"
            @media (min-width: 40em) {
                .meta-navigation li { float: left; width: 16.6666667%; }
            }
            .subnav { position: absolute; z-index: 100; }
            .mainmenu ul { background-color: #044a64; border-radius: 8px; overflow: hidden; }
            .mainmenu ul li { float: left; }
            .mainmenu ul li.search { float: right; }
            @media screen and (min-width: 600px) {
                .mobileonly { display: none; }
            }
        "#;

        let table = compute_styles_from_css(
            &dom,
            &[css],
            Viewport::default(),
            InteractionState::default(),
        );

        assert_eq!(table.box_style(li).float, Float::Left);
        assert_eq!(table.box_style(li).width.to_percent_raw(), Some(16.7));
        assert_eq!(table.z_index(subnav), Some(100));
        assert_eq!(table.box_style(mli).float, Float::Left);
        assert_eq!(table.box_style(search).float, Float::Right);
        assert_eq!(table.box_style(mobile).display, Display::None);
    }

    #[test]
    fn wave6_selectors_and_body_link() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[("lang", "en")]);
        let body = dom.push_element(html, "body", &[("link", "#ff0000")]);
        let link_local = dom.push_element(body, "a", &[("href", "")]);
        let link_remote = dom.push_element(body, "a", &[("href", "https://example.com")]);
        let details_open = dom.push_element(body, "details", &[("open", "")]);
        let details_closed = dom.push_element(body, "details", &[]);
        let div_en = dom.push_element(body, "div", &[]);
        let div_fr = dom.push_element(body, "div", &[("lang", "fr-FR")]);
        let div_de = dom.push_element(body, "div", &[("lang", "de")]);
        dom.finalize_tree();

        let css = r#"
            :local-link { background-color: #123456; }
            :open { font-size: 24px; }
            :closed { font-size: 12px; }
            div:lang(en) { width: 100px; }
            div:lang("fr", de) { width: 200px; }
            /* nested :has() should be rejected as invalid rule */
            body:has(a:has(span)) { margin: 100px; }
        "#;

        let table = compute_styles_from_css(
            &dom,
            &[css],
            Viewport::default(),
            InteractionState::default(),
        );

        // :local-link matches link_local, but not link_remote
        assert_eq!(table.box_style(link_local).background_color, Color::rgb(0x12, 0x34, 0x56));
        assert_eq!(table.box_style(link_remote).background_color, Color::TRANSPARENT);

        // body[link] presentational hint sets link color
        assert_eq!(table.inherited(link_local).color, Color::rgb(0xff, 0, 0));
        assert_eq!(table.inherited(link_remote).color, Color::rgb(0xff, 0, 0));

        // :open and :closed
        assert_eq!(table.inherited(details_open).font_size, 24.0);
        assert_eq!(table.inherited(details_closed).font_size, 12.0);

        // :lang()
        assert_eq!(table.box_style(div_en).width.to_px_raw(), Some(100.0));
        assert_eq!(table.box_style(div_fr).width.to_px_raw(), Some(200.0));
        assert_eq!(table.box_style(div_de).width.to_px_raw(), Some(200.0));

        // nested :has() invalid rule was dropped, so body margin is standard UA 8px
        assert_eq!(table.box_style(body).margin_top().to_px_raw(), Some(8.0));
    }

    #[test]
    fn wave7_selectors_and_nesting() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let target = dom.push_element(body, "div", &[("id", "target")]);
        let input_ph = dom.push_element(body, "input", &[("type", "text"), ("placeholder", "hi")]);
        let input_val = dom.push_element(
            body,
            "input",
            &[("type", "text"), ("placeholder", "hi"), ("value", "hello")],
        );
        let input_ro = dom.push_element(body, "input", &[("type", "text"), ("readonly", "")]);
        let p_ro = dom.push_element(body, "p", &[]);
        let p_ce = dom.push_element(body, "p", &[("contenteditable", "")]);
        let a_sib = dom.push_element(body, "a", &[("href", "#")]);
        let _em = dom.push_element(body, "em", &[]);
        let _span = dom.push_element(body, "span", &[]);
        dom.finalize_tree();

        let css = r#"
            #target {
                background-color: #008000;
                @media all {}
                margin-top: 1px;
                .whatever {}
                font-size: 60px;
            }
            :placeholder-shown { background-color: #ffff00; }
            body :read-write { background-color: #00ff00; }
            body :read-only { margin-top: 4px; }
            a:has(~ span) { color: #ffa500; }
            a:has(::after) { font-size: 99px; }
        "#;

        let table = compute_styles_from_css(
            &dom,
            &[css],
            Viewport::default(),
            InteractionState::default(),
        );

        assert_eq!(table.box_style(target).background_color, Color::rgb(0, 0x80, 0));
        assert_eq!(table.box_style(target).margin_top().to_px_raw(), Some(1.0));
        assert_eq!(table.inherited(target).font_size, 60.0);

        assert_eq!(table.box_style(input_ph).background_color, Color::rgb(0, 0xff, 0));
        assert_eq!(table.box_style(input_val).background_color, Color::rgb(0, 0xff, 0));
        assert_eq!(table.box_style(input_ro).margin_top().to_px_raw(), Some(4.0));
        assert_eq!(table.box_style(p_ro).margin_top().to_px_raw(), Some(4.0));
        assert_eq!(table.box_style(p_ce).background_color, Color::rgb(0, 0xff, 0));

        assert_eq!(table.inherited(a_sib).color, Color::rgb(0xff, 0xa5, 0));
        assert_ne!(table.inherited(a_sib).font_size, 99.0);
    }

    #[test]
    fn shared_interface_side_tables_display_contents_and_computed_props() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let div = dom.push_element(body, "div", &[("class", "box")]);
        dom.finalize_tree();

        let mut table = compute_styles_from_css(
            &dom,
            &[".box { color: #112233; background-color: rgb(10, 20, 30); font-size: 20px; width: 50%; }"],
            Viewport::default(),
            InteractionState::default(),
        );

        // Default getters return defaults without populating sparse side-tables.
        assert_eq!(table.box_alignment(div), BoxAlignmentStyle::default());
        assert_eq!(table.text_wrap(div), TextWrapStyle::default());
        assert_eq!(table.outline(div), OutlineStyleData::default());
        assert!(!table.outline(div).is_visible());

        // Setters store non-defaults and clear when reset to defaults.
        let align = BoxAlignmentStyle {
            align_self: AlignSelf::Center,
            justify_self: JustifySelf::FlexEnd,
            justify_items: JustifyItems::FlexStart,
            align_content: AlignContent::SpaceBetween,
        };
        table.set_box_alignment(div, align);
        assert_eq!(table.box_alignment(div), align);
        assert_eq!(
            align.align_self.resolve(AlignItems::Stretch),
            AlignItems::Center
        );
        assert_eq!(
            AlignSelf::Auto.resolve(AlignItems::Baseline),
            AlignItems::Baseline
        );
        assert_eq!(
            align.justify_items.to_align_items(),
            AlignItems::FlexStart
        );

        let tw = TextWrapStyle {
            overflow_wrap: OverflowWrap::BreakWord,
            word_break: WordBreak::BreakAll,
            text_overflow: TextOverflow::Ellipsis,
        };
        table.set_text_wrap(div, tw);
        assert_eq!(table.text_wrap(div), tw);

        let outline = OutlineStyleData {
            width: 2.0,
            style: BorderStyle::Solid,
            color: Color::rgb(255, 0, 0),
            offset: 4.0,
        };
        table.set_outline(div, outline);
        assert_eq!(table.outline(div), outline);
        assert!(table.outline(div).is_visible());

        // Display::Contents roundtrips through BoxStyle and get_computed_prop.
        table.box_style_mut(div).display = Display::Contents;
        assert!(table.box_style(div).is_contents());
        assert_eq!(table.get_computed_prop(div, "display"), "contents");
        assert_eq!(table.get_computed_prop(div, "color"), "rgb(17, 34, 51)");
        assert_eq!(
            table.get_computed_prop(div, "backgroundColor"),
            "rgb(10, 20, 30)"
        );
        assert_eq!(table.get_computed_prop(div, "font-size"), "20px");
        assert_eq!(table.get_computed_prop(div, "width"), "50%");
        assert_eq!(table.get_computed_prop(div, "align-self"), "center");
        assert_eq!(table.get_computed_prop(div, "justifySelf"), "flex-end");
        assert_eq!(table.get_computed_prop(div, "alignContent"), "space-between");
        assert_eq!(table.get_computed_prop(div, "overflowWrap"), "break-word");
        assert_eq!(table.get_computed_prop(div, "word-break"), "break-all");
        assert_eq!(table.get_computed_prop(div, "text-overflow"), "ellipsis");
        assert_eq!(table.get_computed_prop(div, "outline-width"), "2px");
        assert_eq!(table.get_computed_prop(div, "outline-style"), "solid");
        assert_eq!(
            table.get_computed_prop(div, "outlineColor"),
            "rgb(255, 0, 0)"
        );
        assert_eq!(table.get_computed_prop(div, "outline-offset"), "4px");
        assert_eq!(table.get_computed_prop(div, "unknown-prop"), "");

        // Resetting sparse entries removes them from the backing maps.
        table.set_box_alignment(div, BoxAlignmentStyle::default());
        table.set_text_wrap(div, TextWrapStyle::default());
        table.set_outline(div, OutlineStyleData::default());
        assert!(table.box_alignments.is_empty());
        assert!(table.text_wraps.is_empty());
        assert!(table.outlines.is_empty());
    }

    #[test]
    fn text_transform_indent_letter_spacing_cascade() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let div = dom.push_element(body, "div", &[]);
        let child = dom.push_element(div, "span", &[]);
        let bad = dom.push_element(body, "p", &[]);
        let clip = dom.push_element(body, "em", &[]);
        dom.finalize_tree();

        let css = r#"
            div { font-size: 20px; text-transform: uppercase; text-indent: -2em; letter-spacing: 0.1em; }
            span { font-size: 10px; }
            p { letter-spacing: 3px; letter-spacing: -1000 em; text-indent: 50%; text-transform: capitalize; }
            em { background: linear-gradient(red, blue); -webkit-background-clip: text; font-family: "Trebuchet MS", Georgia, serif; }
        "#;
        let t = compute_styles_from_css(&dom, &[css], Viewport::default(), InteractionState::default());

        let d = t.inherited(div);
        assert_eq!(d.text_transform, TextTransform::Uppercase);
        assert_eq!(d.text_indent.to_px_raw(), Some(-40.0), "em resolves against own font-size");
        assert!((d.letter_spacing - 2.0).abs() < 1e-4);
        // Inherited as computed values (not re-resolved against the child's font-size).
        let c = t.inherited(child);
        assert_eq!(c.text_transform, TextTransform::Uppercase);
        assert_eq!(c.text_indent.to_px_raw(), Some(-40.0));
        assert!((c.letter_spacing - 2.0).abs() < 1e-4);

        // `-1000 em` (space before the unit) is invalid: the earlier `3px` must win.
        let b = t.inherited(bad);
        assert!((b.letter_spacing - 3.0).abs() < 1e-4);
        assert_eq!(b.text_indent.to_percent_raw(), Some(50.0));
        assert_eq!(b.text_transform, TextTransform::Capitalize);
        assert_eq!(t.get_computed_prop(bad, "letter-spacing"), "3px");
        assert_eq!(t.get_computed_prop(bad, "text-transform"), "capitalize");
        assert_eq!(t.get_computed_prop(div, "text-indent"), "-40px");

        assert!(t.background(clip).is_some_and(|bg| bg.clip_text));
        assert_eq!(t.inherited(clip).font_family, FontFamily::Sans, "Trebuchet MS is sans-serif");
    }

    #[test]
    fn parse_length_rejects_space_before_unit() {
        use crate::properties::{LengthSpec, parse_length};
        assert_eq!(parse_length("-1000 em", false, false), None);
        assert_eq!(parse_length("10 px", false, false), None);
        assert_eq!(parse_length("  -2.5em  ", false, false), Some(LengthSpec::Em(-2.5)));
        assert_eq!(parse_length("0", false, false), Some(LengthSpec::Px(0.0)));
    }
}
