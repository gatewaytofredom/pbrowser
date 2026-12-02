//! Cross-stage workspace integration tests for `pbrowser`.
//!
//! Verifies invariants across `core-arena`, `html`, `css`, `layout`, `paint`, and `app`:
//! - `DomArena` pre-order DFS `subtree_end` and `class_bloom` no-false-negative invariants.
//! - `InheritedStyle` (<= 32B) and `BoxStyle` (<= 64B) compact struct-size invariants.
//! - CSS cascade, specificity, `!important`, inheritance, and bloom fast-reject.
//! - Layout geometry (`margin: 0 auto`, word wrap, `<pre>`, lists, tables, hit-testing).
//! - Full in-memory pipeline render & GET/POST form submission without `<script>`/`<style>` leaks.

use std::mem::size_of;

use app::pipeline::{build_form_submission, load_html_in_memory, load_response, render_to_framebuffer};
use core_arena::{NodeId, NodeKind, TagId, bloom_mask, bloom_matches};
use css::{
    BoxStyle, Color, Display, FontFamily, InheritedStyle, InteractionState, Viewport,
    compute_styles_from_css,
};
use html::parse_html;
use layout::{DrawCmd, FontSet, FormValues, HitKind, ImageSizes, layout_document};
use net::{HttpResponse, NetClient};
use paint::GlyphCache;

#[test]
fn dom_arena_preorder_dfs_bloom_and_atom_invariants_after_html_parse() {
    let html = r#"<!DOCTYPE html>
    <html>
      <head>
        <title>Test &amp; Verify &#x2713;</title>
        <style>body { color: #111; } .secret-style-leak { display: block; }</style>
        <script>var secret_script_leak = "<div>not a tag</div>";</script>
      </head>
      <body>
        <div id="main" class="alpha beta gamma">
          <p class="intro">First paragraph
          <p class="second">Second auto-closed &lt;p&gt;
          <ul>
            <li class="item first">One
            <li class="item second">Two
          </ul>
          <img src="test.png" alt="void tag"><br><hr>
          <table>
            <tr><td>Cell A<td>Cell B
            <tr><td>Cell C<td>Cell D
          </table>
        </div>
      </body>
    </html>"#;

    let parsed = parse_html(html);
    let dom = &parsed.dom;

    // 1. Strict pre-order DFS `subtree_end` invariant.
    dom.validate_invariants()
        .expect("DomArena pre-order DFS invariants must hold");

    assert_eq!(parsed.title, "Test & Verify ✓");
    assert_eq!(parsed.inline_styles.len(), 1);

    // 2. Verify every node's subtree_end strictly bounds its descendants.
    for i in 0..dom.len() {
        let id = NodeId(i as u32);
        let end = dom.subtree_end(id) as usize;
        assert!(end > i && end <= dom.len());
        for desc in (i + 1)..end {
            let mut cur = dom.parent(NodeId(desc as u32));
            let mut reached = false;
            while let Some(parent_id) = cur {
                if parent_id == id {
                    reached = true;
                    break;
                }
                cur = dom.parent(parent_id);
            }
            assert!(
                reached,
                "node {desc} inside subtree_end of {i} must have {i} as an ancestor"
            );
        }
    }

    // 3. Verify `class_bloom` no-false-negative invariant for every element with classes.
    for i in 0..dom.len() {
        let id = NodeId(i as u32);
        if dom.kind(id) == NodeKind::Element {
            if let Some(classes) = dom.attr_class(id) {
                let bloom = dom.class_bloom(id);
                for cls in classes.split_ascii_whitespace() {
                    let atom = dom
                        .atoms
                        .lookup(cls)
                        .expect("class token must be interned in AtomTable");
                    let mask = bloom_mask(atom);
                    assert!(
                        bloom_matches(bloom, mask),
                        "class_bloom false negative for class '{cls}' on node {i}"
                    );
                }
            }
        }
    }

    // 4. Verify `<script>` and `<style>` text never leaks into display list `DrawText`.
    let page = load_html_in_memory(html, 1024, 768);
    for cmd in &page.layout.display_list {
        if let DrawCmd::DrawText { text, .. } = cmd {
            assert!(
                !text.contains("secret_script_leak"),
                "script content leaked into DrawText: {text}"
            );
            assert!(
                !text.contains("secret-style-leak"),
                "style content leaked into DrawText: {text}"
            );
        }
    }
}

#[test]
fn style_struct_sizes_cascade_specificity_and_bloom_fast_reject() {
    assert!(
        size_of::<InheritedStyle>() <= 32,
        "InheritedStyle grew to {} bytes (limit 32)",
        size_of::<InheritedStyle>()
    );
    assert!(
        size_of::<BoxStyle>() <= 64,
        "BoxStyle grew to {} bytes (limit 64)",
        size_of::<BoxStyle>()
    );

    let html = r#"<html><head><style>
        body { color: #222222; font-family: sans-serif; }
        .unused-a { color: #ff0000; }
        .unused-b { color: #00ff00; }
        .unused-c { color: #0000ff; }
        .unused-d { background: #123456; }
        p { color: #111111; }
        .highlight { color: #008000; }
        #hero { color: #0000cc; }
        .forced { color: #aa00aa !important; }
    </style></head><body>
        <div id="wrap">
            <p id="hero" class="highlight">Spec test</p>
            <p class="forced" style="color: #00aaaa">Important wins</p>
            <p style="color: #cc6600">Inline wins</p>
            <span>Inherited</span>
        </div>
    </body></html>"#;

    let parsed = parse_html(html);
    let css_refs: Vec<&str> = parsed.inline_styles.iter().map(String::as_str).collect();
    let styles = compute_styles_from_css(
        &parsed.dom,
        &css_refs,
        Viewport {
            width: 1280.0,
            height: 800.0,
        },
        InteractionState::default(),
    );

    // Bloom filter should reject the unused class rules on non-matching elements.
    assert!(
        styles.stats.bloom_checks > 0 && styles.stats.bloom_reject_rate() > 0.5,
        "expected bloom fast-reject > 50%, got {:.2}% ({}/{})",
        styles.stats.bloom_reject_rate() * 100.0,
        styles.stats.bloom_rejects,
        styles.stats.bloom_checks
    );

    let dom = &parsed.dom;
    let mut hero_color = None;
    let mut forced_color = None;
    let mut inline_color = None;
    let mut span_inh = None;

    for i in 0..dom.len() {
        let id = NodeId(i as u32);
        if dom.kind(id) != NodeKind::Element {
            continue;
        }
        if dom.attr_id(id) == Some("hero") {
            hero_color = Some(styles.inherited(id).color);
        } else if dom.has_class(id, "forced") {
            forced_color = Some(styles.inherited(id).color);
        } else if dom.tag(id) == TagId::P && dom.attr_style(id).is_some() {
            inline_color = Some(styles.inherited(id).color);
        } else if dom.tag(id) == TagId::Span {
            span_inh = Some(*styles.inherited(id));
        }
    }

    assert_eq!(hero_color, Some(Color::rgb(0x00, 0x00, 0xcc)));
    assert_eq!(forced_color, Some(Color::rgb(0xaa, 0x00, 0xaa)));
    assert_eq!(inline_color, Some(Color::rgb(0xcc, 0x66, 0x00)));
    let span_inh = span_inh.expect("span element styled");
    assert_eq!(span_inh.color, Color::rgb(0x22, 0x22, 0x22));
    assert_eq!(span_inh.font_family, FontFamily::Sans);
}

#[test]
fn layout_geometry_centering_wrap_pre_lists_tables_and_hittest() {
    let html = r#"<!doctype html>
    <html><head><style>
        body { margin: 0; }
        #centered { width: 400px; margin: 0 auto; }
        #narrow { width: 120px; }
        .hidden { display: none; }
    </style></head><body>
        <div id="centered">Centered box</div>
        <div id="narrow">Supercalifragilistic words that definitely wrap across multiple lines in a narrow container</div>
        <pre id="code">col1	col2
line2</pre>
        <ul><li>Bullet A</li><li>Bullet B</li></ul>
        <ol><li>First</li><li>Second</li></ol>
        <table id="tbl">
            <tr><th colspan="2">Header</th></tr>
            <tr><td>Left</td><td>Right</td></tr>
        </table>
        <p><a id="lnk" href="https://laindex.net/">Click Laindex</a></p>
        <form action="/go" method="POST">
            <input id="q" type="text" name="query" value="wired">
            <input id="btn" type="submit" value="Send">
        </form>
        <div class="hidden">Should not render</div>
    </body></html>"#;

    let parsed = parse_html(html);
    let css_refs: Vec<&str> = parsed.inline_styles.iter().map(String::as_str).collect();
    let vp = Viewport {
        width: 1000.0,
        height: 800.0,
    };
    let styles = compute_styles_from_css(&parsed.dom, &css_refs, vp, InteractionState::default());
    let arena = layout_document(
        &parsed.dom,
        &styles,
        vp,
        FontSet::global(),
        &ImageSizes::new(),
    );

    let dom = &parsed.dom;
    let find_id = |target: &str| -> NodeId {
        (0..dom.len())
            .map(|i| NodeId(i as u32))
            .find(|&id| dom.kind(id) == NodeKind::Element && dom.attr_id(id) == Some(target))
            .unwrap_or_else(|| panic!("missing element #{target}"))
    };

    // 1. `margin: 0 auto` centers 400px block inside 1000px viewport -> x == 300.
    let centered_rect = arena.rect_of(find_id("centered"));
    assert!(
        (centered_rect[0] - 300.0).abs() < 2.0 && (centered_rect[2] - 400.0).abs() < 2.0,
        "expected centered box at x=300 w=400, got {centered_rect:?}"
    );

    // 2. Narrow box wraps onto multiple lines (height > 2 * single line).
    let narrow_rect = arena.rect_of(find_id("narrow"));
    assert!(
        narrow_rect[3] > 50.0,
        "expected wrapped multi-line height > 50px, got {narrow_rect:?}"
    );

    // 3. `<pre>` has at least 2 lines of height.
    let pre_rect = arena.rect_of(find_id("code"));
    assert!(pre_rect[3] >= 24.0, "expected 2-line pre, got {pre_rect:?}");

    // 4. Table has non-zero width and height.
    let tbl_rect = arena.rect_of(find_id("tbl"));
    assert!(tbl_rect[2] > 40.0 && tbl_rect[3] > 20.0, "table rect: {tbl_rect:?}");

    // 5. `display: none` element is excluded from display list text.
    for cmd in &arena.display_list {
        if let DrawCmd::DrawText { text, .. } = cmd {
            assert!(
                !text.contains("Should not render"),
                "display:none text leaked: {text}"
            );
        }
    }
    let hidden_id = (0..dom.len())
        .map(|i| NodeId(i as u32))
        .find(|&id| dom.kind(id) == NodeKind::Element && dom.has_class(id, "hidden"))
        .unwrap();
    assert_eq!(styles.box_style(hidden_id).display, Display::None);

    // 6. Hit-testing link and text input.
    let lnk_id = find_id("lnk");
    let lnk_rect = arena.rect_of(lnk_id);
    let hit = arena
        .hit_test(dom, lnk_rect[0] + 4.0, lnk_rect[1] + 4.0)
        .expect("hit on link");
    assert_eq!(hit.link_href.as_deref(), Some("https://laindex.net/"));
    assert!(matches!(hit.kind, HitKind::Link { .. }));

    let q_id = find_id("q");
    let q_rect = arena.rect_of(q_id);
    let q_hit = arena
        .hit_test(dom, q_rect[0] + 5.0, q_rect[1] + 5.0)
        .expect("hit on input");
    assert!(matches!(q_hit.kind, HitKind::TextInput { .. }));

    // 7. POST form submission resolution.
    let mut vals = FormValues::new();
    vals.insert(q_id, "present day".to_string());
    let sub = build_form_submission(dom, q_id, &vals, "https://example.org/app/")
        .expect("POST submission");
    assert!(sub.is_post);
    assert_eq!(sub.action_url, "https://example.org/go");
    assert_eq!(sub.fields, vec![("query".to_string(), "present day".to_string())]);
}

#[test]
fn full_pipeline_renders_non_blank_framebuffer() {
    let html = r#"<!doctype html>
    <html><head><style>
        body { background: #f6f6ef; color: #000000; }
        .banner { background: #ff6600; color: #000000; padding: 8px; }
    </style></head><body>
        <div class="banner"><b>pbrowser</b> integration test</div>
        <p>Hello from the software rasterizer.</p>
    </body></html>"#;

    let page = load_html_in_memory(html, 640, 480);
    let mut cache = GlyphCache::new();
    let (fb, _paint_us) = render_to_framebuffer(&page, 640, 480, false, &mut cache);

    assert_eq!(fb.width, 640);
    assert_eq!(fb.height, 480);

    // Check that the orange banner (#ff6600) and beige page background (#f6f6ef) were painted.
    let has_orange = fb.pixels.iter().any(|&px| px == 0xFF_FF6600);
    let has_beige = fb.pixels.iter().any(|&px| px == 0xFF_F6F6EF);
    let has_dark_text = fb
        .pixels
        .iter()
        .any(|&px| (px & 0xFF) < 0x40 && ((px >> 8) & 0xFF) < 0x40 && ((px >> 16) & 0xFF) < 0x40);

    assert!(has_orange, "expected #ff6600 banner pixels in framebuffer");
    assert!(has_beige, "expected #f6f6ef background pixels in framebuffer");
    assert!(has_dark_text, "expected dark rasterized text pixels in framebuffer");
}

#[test]
fn in_memory_pipeline_exposes_styles_and_layout_to_initial_scripts_and_dcl() {
    let html = r#"<!doctype html>
    <html><head><style>
        body { margin: 0; }
        #box { width: 240px; height: 80px; color: rgb(10, 20, 30); }
        #after { width: 120px; height: 40px; }
    </style></head><body>
        <div id="box">Box</div>
        <div id="out"></div>
        <script>
            var el = document.getElementById('box');
            var r = el.getBoundingClientRect();
            var c = getComputedStyle(el).color;
            var out = document.getElementById('out');
            out.setAttribute('data-init-w', String(r.width));
            out.setAttribute('data-init-color', c);
            var added = document.createElement('div');
            added.id = 'added';
            added.setAttribute('style', 'width: 150px; height: 30px;');
            document.body.appendChild(added);
            document.addEventListener('DOMContentLoaded', function() {
                var ar = document.getElementById('added').getBoundingClientRect();
                out.setAttribute('data-dcl-w', String(ar.width));
            });
        </script>
    </body></html>"#;

    let page = load_html_in_memory(html, 800, 600);
    let dom = &page.resources.parsed.dom;
    let out = (0..dom.len())
        .map(|i| NodeId(i as u32))
        .find(|&id| dom.kind(id) == NodeKind::Element && dom.attr_id(id) == Some("out"))
        .expect("#out element");

    assert_eq!(dom.attr(out, "data-init-w"), Some("240"));
    assert_eq!(dom.attr(out, "data-init-color"), Some("rgb(10, 20, 30)"));
    assert_eq!(dom.attr(out, "data-dcl-w"), Some("150"));
}

#[test]
fn pipeline_selects_picture_source_and_srcset_images() {
    let png_a = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIW2P4z8DwHwAFAAH/F1FwBgAAAABJRU5ErkJggg==";
    let png_b = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIW2NgaGD4DwAChAGAZM0bBgAAAABJRU5ErkJggg==";
    let html = format!(
        r#"<!doctype html><html><body>
            <picture>
                <source media="(min-width: 800px)" srcset="{png_a} 1x">
                <img id="pic" src="fallback.png" srcset="{png_b} 1x" width="40" height="40">
            </picture>
        </body></html>"#
    );

    let client = NetClient::new();
    let resp = HttpResponse {
        final_url: "https://test.example/".to_string(),
        status: 200,
        content_type: "text/html".to_string(),
        body: html.into_bytes(),
    };
    let page = load_response(&client, resp, 1024, 768, 0.0);
    let dom = &page.resources.parsed.dom;
    let img = (0..dom.len())
        .map(|i| NodeId(i as u32))
        .find(|&id| dom.kind(id) == NodeKind::Element && dom.attr_id(id) == Some("pic"))
        .expect("#pic img");

    assert_eq!(page.resources.image_sizes.selected_src(img), Some(png_a));
    assert!(page.resources.images.contains_key(png_a));

    let emitted = page.layout.display_list.iter().find_map(|cmd| match cmd {
        DrawCmd::DrawImage { src, node_id, .. } if *node_id == img => Some(src.as_str()),
        _ => None,
    });
    assert_eq!(emitted, Some(png_a));
}

#[test]
fn disabled_link_stylesheet_excluded_and_script_relayout_freshness() {
    // 1. Disabled <link> stylesheet (mdBook light/dark theme highlight pattern)
    // 2. Omitted <body> after <link> + script-to-script and in-script/DCL layout geometry freshness
    let light_css = "data:text/css,.hljs{background:rgb(246,247,246);}.narrow{width:120px;height:20px;}.wide{width:240px;}.dcl-added{width:180px;}";
    let dark_css = "data:text/css,.hljs{background:rgb(25,31,38);}";
    let html = format!(
        r#"<!doctype html>
        <link id="light" rel="stylesheet" href="{light_css}">
        <link id="dark" rel="stylesheet" href="{dark_css}">
        <div id="t" class="narrow"></div>
        <code id="c">let x = 1;</code>
        <div id="out"></div>
        <script>
            document.getElementById('dark').disabled = true;
            var code = document.getElementById('c');
            code.classList.add('hljs');
            var t = document.getElementById('t');
            var w0 = t.getBoundingClientRect().width;
            t.className = 'wide';
            var w1 = t.getBoundingClientRect().width;
            window._s1 = w0 + '|' + w1 + '|' + getComputedStyle(code).backgroundColor;
        </script>
        <script>
            var t2 = document.getElementById('t');
            var w2 = t2.getBoundingClientRect().width;
            document.addEventListener('DOMContentLoaded', function() {{
                var added = document.createElement('div');
                added.className = 'dcl-added';
                document.body.appendChild(added);
                var aw = added.getBoundingClientRect().width;
                t2.style.width = '300px';
                var w3 = t2.getBoundingClientRect().width;
                document.getElementById('out').setAttribute('data-res', window._s1 + '|' + w2 + '|' + aw + '|' + w3);
            }});
        </script>"#
    );

    let client = NetClient::new();
    let resp = HttpResponse {
        final_url: "https://test.example/".to_string(),
        status: 200,
        content_type: "text/html".to_string(),
        body: html.into_bytes(),
    };
    let page = load_response(&client, resp, 800, 600, 0.0);
    let dom = &page.resources.parsed.dom;

    let code_id = (0..dom.len())
        .map(|i| NodeId(i as u32))
        .find(|&id| dom.kind(id) == NodeKind::Element && dom.attr_id(id) == Some("c"))
        .expect("#c code");
    assert_eq!(
        page.styles.box_style(code_id).background_color,
        Color::rgb(246, 247, 246),
        "disabled dark stylesheet must not win over light stylesheet"
    );

    let out_id = (0..dom.len())
        .map(|i| NodeId(i as u32))
        .find(|&id| dom.kind(id) == NodeKind::Element && dom.attr_id(id) == Some("out"))
        .expect("#out");
    assert_eq!(
        dom.attr(out_id, "data-res"),
        Some("120|240|rgb(246, 247, 246)|240|180|300")
    );
}


fn find_by_id(dom: &core_arena::DomArena, id: &str) -> NodeId {
    (0..dom.len())
        .map(|i| NodeId(i as u32))
        .find(|&n| dom.kind(n) == NodeKind::Element && dom.attr(n, "id") == Some(id))
        .unwrap_or_else(|| panic!("#{id} not found"))
}

fn text_of(dom: &core_arena::DomArena, n: NodeId) -> String {
    dom.descendants(n)
        .filter(|&d| dom.kind(d) == NodeKind::Text)
        .map(|d| dom.text(d))
        .collect()
}

/// Legacy-page behaviours from the Palisade/Wayback audit: obfuscated `eval`+`unescape`
/// email writers, `document.write` split across calls, writes from `<head>`, written
/// scripts, stable `currentScript` handles across splices, `window.onload`, named forms.
#[test]
fn document_write_load_event_and_named_forms_in_pipeline() {
    let html = r#"<!doctype html>
    <html><head>
        <script>
            // Head loader: metadata stays in <head>, content goes to the top of <body>.
            document.write('<meta name="from-head" content="1"><p id="hp">head-written</p>');
            window.order = ['head'];
        </script>
    </head><body>
        <p id="foot">Send feedback to <script>
            function enk(){var i,j,x,y,x="__ENK__";while(x=eval(x));}
            enk();
        </script> | done</p>
        <div id="split"><script>
            document.write('<ul id="list"><li>a</li>');
            document.write('<li>b</li></ul>');
            document.writeln('<script>window.order.push("written-" + document.currentScript.tagName);<\/script>');
        </script></div>
        <script id="later">
            window.order.push('later:' + (document.currentScript && document.currentScript.id));
        </script>
        <form name="searchsite" action="/search/" method="post"><input name="search" value="q"></form>
        <div id="out"></div>
        <script>
            window.onload = function () {
                var out = document.getElementById('out');
                out.setAttribute('data-order', window.order.join(','));
                out.setAttribute('data-ready', document.readyState);
                out.setAttribute('data-form', document.searchsite.tagName + '|' + document.forms.length
                    + '|' + typeof document.searchsite.submit + '|' + typeof document.nosuchthing);
            };
        </script>
    </body></html>"#
    .replace("__ENK__", "x=\\\"783d223634366636333735366436353665373432653737373236393734363532383232336336313230363837323635363633643563323236643631363936633734366633613734363536313664343036353738363136643730366336353265373436353733373435633232336537343635363136643430363537383631366437303663363532653734363537333734336332663631336532323239336233303362223b793d27273b666f7228693d303b693c782e6c656e6774683b692b3d32297b792b3d756e657363617065282725272b782e73756273747228692c3229293b7d79\\\";y='';for(i=0;i<x.length;i+=2){y+=unescape('%'+x.substr(i,2));}y");

    let page = load_html_in_memory(&html, 800, 600);
    let dom = &page.resources.parsed.dom;
    dom.validate_invariants().expect("DOM invariants after document.write splices");

    // Obfuscated writer produced a real link, in place (inside the footer paragraph).
    let foot = find_by_id(dom, "foot");
    let link = dom
        .descendants(foot)
        .find(|&d| dom.kind(d) == NodeKind::Element && dom.tag(d) == TagId::A)
        .expect("written mailto link");
    assert_eq!(dom.attr(link, "href"), Some("mailto:team@example.test"));
    let foot_text = text_of(dom, foot);
    let link_pos = foot_text.find("team@example.test").unwrap();
    assert!(foot_text.find("Send feedback").unwrap() < link_pos);
    assert!(link_pos < foot_text.find("| done").unwrap(), "written after the script: {foot_text:?}");

    // Markup split across two write() calls balanced into one list.
    let list = find_by_id(dom, "list");
    assert_eq!(dom.children(list).filter(|&c| dom.kind(c) == NodeKind::Element).count(), 2);

    // Head-written content: metadata stays in <head>, the paragraph lands in <body>.
    let hp = find_by_id(dom, "hp");
    let in_body = std::iter::successors(dom.parent(hp), |&p| dom.parent(p))
        .any(|p| dom.kind(p) == NodeKind::Element && dom.tag(p) == TagId::Body);
    assert!(in_body, "head-written <p> must be routed into <body>");
    let meta_in_head = (0..dom.len()).map(|i| NodeId(i as u32)).any(|n| {
        dom.kind(n) == NodeKind::Element
            && dom.attr(n, "name") == Some("from-head")
            && dom.parent(n).is_some_and(|p| dom.tag(p) == TagId::Head)
    });
    assert!(meta_in_head);

    // Written script ran right after its writer; later currentScript still correct after splices;
    // window.onload ran with readyState complete; named form access works.
    let out = find_by_id(dom, "out");
    assert_eq!(dom.attr(out, "data-order"), Some("head,written-SCRIPT,later:later"));
    assert_eq!(dom.attr(out, "data-ready"), Some("complete"));
    assert_eq!(dom.attr(out, "data-form"), Some("FORM|1|function|undefined"));

    // Written content was laid out (no stale layout after the coalesced refresh).
    let r = page.layout.rect_of(link);
    assert!(r[2] > 0.0 && r[3] > 0.0, "written link must be laid out: {r:?}");
}

#[test]
fn document_write_after_load_is_ignored_and_form_submit_is_queued() {
    let html = r#"<!doctype html><html><body>
        <p id="p">kept</p>
        <form id="f" name="f" action="/s" method="get"><input name="q" value="x"></form>
    </body></html>"#;
    let mut page = load_html_in_memory(html, 800, 600);
    page.js
        .exec_script(
            &mut page.resources.parsed.dom,
            "document.write('<h1 id=\"wipe\">gone</h1>'); document.f.submit();",
        )
        .unwrap();
    let dom = &page.resources.parsed.dom;
    assert!(
        (0..dom.len()).all(|i| dom.attr(NodeId(i as u32), "id") != Some("wipe")),
        "post-load document.write must not modify the loaded document"
    );
    let form = page.js.take_pending_form_submit().expect("form.submit() queued");
    assert_eq!(dom.attr(form, "id"), Some("f"));
    assert!(page.js.take_pending_form_submit().is_none());
}
