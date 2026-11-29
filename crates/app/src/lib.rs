//! `pbrowser` application library: pipeline, CLI helpers, and desktop window.

pub mod bfcache;
pub mod cli;
pub mod liquid_resize;
pub mod pipeline;
pub mod prefetch;
pub mod reftest;
pub mod scroll;
pub mod template;
pub mod text_edit;
pub mod window;

#[cfg(test)]
mod tests {
    use core_arena::{NodeId, NodeKind, TagId};
    use layout::FormValues;
    use paint::GlyphCache;

    use crate::cli::{CliMode, normalize_url, parse_args};
    use crate::pipeline::{build_form_submission, load_html_in_memory, render_to_framebuffer};

    #[test]
    fn cli_parses_screenshot_and_bench_modes() {
        let mode = parse_args([
            "pbrowser".into(),
            "--screenshot".into(),
            "https://example.com".into(),
            "out.png".into(),
            "--width".into(),
            "1024".into(),
            "--height".into(),
            "768".into(),
            "--full-page".into(),
        ])
        .unwrap();
        match mode {
            CliMode::Screenshot {
                url,
                width,
                height,
                full_page,
                ..
            } => {
                assert_eq!(url, "https://example.com");
                assert_eq!(width, 1024);
                assert_eq!(height, 768);
                assert!(full_page);
            }
            _ => panic!("expected Screenshot mode"),
        }

        let bench = parse_args(["pbrowser".into(), "--bench".into(), "example.com".into()]).unwrap();
        match bench {
            CliMode::Bench { url, .. } => assert_eq!(url, "https://example.com"),
            _ => panic!("expected Bench mode"),
        }
        assert_eq!(normalize_url("laindex.net"), "https://laindex.net");
    }

    #[test]
    fn in_memory_pipeline_and_form_submission() {
        let html = r#"<!doctype html>
        <html><head><title>Form Test</title></head>
        <body>
            <h1>Search</h1>
            <form action="/search" method="GET">
                <input type="text" name="q" value="initial">
                <input type="hidden" name="lang" value="en">
                <input type="submit" value="Go">
            </form>
        </body></html>"#;

        let page = load_html_in_memory(html, 800, 600);
        assert!(page.timings.node_count > 5);
        assert!(page.layout.content_height > 0.0);

        let mut cache = GlyphCache::new();
        let (fb, _paint_us) = render_to_framebuffer(&page, 800, 600, false, &mut cache);
        assert_eq!(fb.width, 800);
        assert_eq!(fb.height, 600);

        // Find the text input node and test form submission with overridden value.
        let dom = &page.resources.parsed.dom;
        let mut input_id = None;
        for i in 0..dom.len() {
            let id = NodeId(i as u32);
            if dom.kind(id) == NodeKind::Element
                && dom.tag(id) == TagId::Input
                && dom.attr_name(id) == Some("q")
            {
                input_id = Some(id);
                break;
            }
        }
        let input_id = input_id.expect("input[name=q]");
        let mut form_values = FormValues::new();
        form_values.insert(input_id, "serial experiments lain".to_string());

        let sub = build_form_submission(dom, input_id, &form_values, "https://lite.duckduckgo.com/")
            .expect("form submission");
        assert_eq!(sub.action_url, "https://lite.duckduckgo.com/search");
        assert!(!sub.is_post);
        assert_eq!(
            sub.fields,
            vec![
                ("q".to_string(), "serial experiments lain".to_string()),
                ("lang".to_string(), "en".to_string()),
            ]
        );
    }

    #[test]
    fn in_memory_pipeline_executes_js_and_interactive_events() {
        let html = r#"<!doctype html>
        <html><body>
            <button id="btn">0</button>
            <input id="inp" type="text" value="">
            <script>
                const btn = document.getElementById("btn");
                const inp = document.getElementById("inp");
                let count = 0;
                btn.addEventListener("click", () => {
                    count += 1;
                    btn.textContent = "" + count;
                });
                inp.addEventListener("keydown", (e) => {
                    if (e.key === "Enter") {
                        btn.textContent = inp.value;
                        inp.value = "";
                    }
                });
                btn.textContent = "ready";
            </script>
        </body></html>"#;

        let text_of = |dom: &core_arena::DomArena, id: NodeId| -> String {
            let mut out = String::new();
            for d in dom.descendants(id) {
                if dom.kind(d) == NodeKind::Text {
                    out.push_str(dom.text(d));
                }
            }
            out
        };

        let mut page = load_html_in_memory(html, 800, 600);
        let dom = &mut page.resources.parsed.dom;
        let btn_id = css::query_selector(dom, NodeId(0), "#btn").expect("#btn");
        let inp_id = css::query_selector(dom, NodeId(0), "#inp").expect("#inp");
        assert_eq!(text_of(dom, btn_id), "ready");

        let click_res = page.js.dispatch_click(dom, btn_id);
        assert!(click_res.dom_dirty);
        assert_eq!(text_of(dom, btn_id), "1");

        let input_res = page.js.dispatch_input(dom, inp_id, "buy milk");
        assert!(input_res.dom_dirty);
        let key_res = page.js.dispatch_keydown(dom, inp_id, "Enter");
        assert!(key_res.dom_dirty);
        assert_eq!(text_of(dom, btn_id), "buy milk");
        assert_eq!(dom.attr_value(inp_id), Some(""));
    }
}
