//! Automated Feature-Gap Discovery & ROI Ranking Framework for `pbrowser`.
//!
//! Performs zero-runtime-overhead (offline/CLI-only) telemetry passes over:
//! - `core_arena::DomArena` (HTML tags, attributes, `<script>` & `on*` handlers, SSR text density)
//! - Stylesheets + inline `style="..."` attrs (checked directly against `css::properties::expand_declaration`
//!   and `css::parser::parse_complex_selector`)
//! - `layout::LayoutArena` (horizontal overflow, collapsed containers, sibling overlap)
//! - Inline JS / event handlers (ECMAScript syntax + WebAPI/DOM surface frequency)

pub mod css_audit;
pub mod html_audit;
pub mod js_audit;
pub mod layout_audit;
pub mod ranker;

pub use css_audit::{CssAudit, audit_css};
pub use html_audit::{HtmlAudit, audit_html};
pub use js_audit::{JsAudit, JsDependencyClass, audit_js};
pub use layout_audit::{LayoutAudit, audit_layout};
pub use ranker::{
    CorpusAudit, RankedFeature, Subsystem, render_json_report, render_markdown_report,
};

use core_arena::DomArena;
use layout::LayoutArena;

/// Complete compatibility audit for a single loaded page.
#[derive(Clone, Debug)]
pub struct PageAudit {
    pub url: String,
    pub html: HtmlAudit,
    pub css: CssAudit,
    pub layout: LayoutAudit,
    pub js: JsAudit,
}

/// Runs all four compatibility auditors (HTML, CSS, Layout, JS/WebAPI) on a loaded page.
pub fn audit_page(
    url: impl Into<String>,
    dom: &DomArena,
    css_sources: &[&str],
    layout: &LayoutArena,
) -> PageAudit {
    let html = audit_html(dom);
    let css = audit_css(css_sources, &html.inline_style_attrs);
    let layout_res = audit_layout(dom, layout);
    let js = audit_js(
        &html.inline_js_snippets,
        html.script_tags,
        html.visible_text_bytes,
    );

    PageAudit {
        url: url.into(),
        html,
        css,
        layout: layout_res,
        js,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use css::{InteractionState, Viewport, compute_styles_from_css};
    use html::parse_html;
    use layout::{FontSet, ImageSizes, layout_document_with_forms};

    #[test]
    fn audits_html_css_layout_and_js_end_to_end() {
        let doc_html = r#"<!doctype html>
<html>
<head>
  <style>
    :root { --bg: #fff; }
    .nav { display: flex; gap: 12px; background: var(--bg); backdrop-filter: blur(4px); }
    .nav > a:not(.active)::after { content: " / "; }
    input::placeholder { color: #888; }
    .grad { background-image: conic-gradient(red, blue); }
    .flow { display: flow-root; }
    @keyframes spin { from { opacity: 0; } }
    @media (min-width: 800px) { .grid { display: grid; grid-template-columns: 1fr 1fr; } }
  </style>
</head>
<body>
  <nav class="nav"><a href="/">Home</a><svg viewBox="0 0 24 24"><path d="M0 0h24v24H0z"/></svg></nav>
  <picture><source srcset="img-2x.png 2x"><img srcset="img-1x.png 1x" sizes="100vw" src="img.png"></picture>
  <div hidden data-test="1" onclick="document.querySelector('.nav').classList.toggle('open')">Hi</div>
  <canvas width="10" height="10"></canvas>
  <script>
    const btn = document.getElementById('go');
    btn?.addEventListener('click', async () => {
      const res = await fetch('/api');
      localStorage.setItem('k', JSON.stringify(res));
    });
  </script>
</body>
</html>"#;

        let parsed = parse_html(doc_html);
        let css_refs: Vec<&str> = parsed.inline_styles.iter().map(String::as_str).collect();
        let vp = Viewport {
            width: 1024.0,
            height: 768.0,
        };
        let styles = compute_styles_from_css(&parsed.dom, &css_refs, vp, InteractionState::default());
        let layout = layout_document_with_forms(
            &parsed.dom,
            &styles,
            vp,
            FontSet::global(),
            &ImageSizes::new(),
            None,
        );

        let page = audit_page("https://test.example/", &parsed.dom, &css_refs, &layout);

        // HTML assertions: SVG, SVG children, <picture>/srcset/sizes, hidden, and data-* are supported;
        // genuinely partial/unimplemented tags like <canvas> remain flagged.
        assert!(!page.html.feature_hits.contains_key("html:tag:<svg>"));
        assert!(!page.html.feature_hits.contains_key("html:tag:<path>"));
        assert!(!page.html.feature_hits.contains_key("html:tag:<picture>"));
        assert!(!page.html.feature_hits.contains_key("html:attr:srcset"));
        assert!(!page.html.feature_hits.contains_key("html:attr:sizes"));
        assert!(!page.html.feature_hits.contains_key("html:attr:hidden"));
        assert!(!page.html.feature_hits.contains_key("html:attr:data-*"));
        assert!(page.html.feature_hits.contains_key("html:tag:<canvas>"));
        assert_eq!(page.html.script_tags, 1);
        assert_eq!(page.html.inline_event_handlers, 1);

        // CSS assertions: implemented features are not flagged; genuine gaps & cascade no-ops are flagged.
        assert!(!page.css.feature_hits.contains_key("css:var:custom-property-decl"));
        assert!(!page.css.feature_hits.contains_key("css:val:var()"));
        assert!(!page.css.feature_hits.contains_key("css:display:flex"));
        assert!(!page.css.feature_hits.contains_key("css:display:grid"));
        assert!(!page.css.feature_hits.contains_key("css:at:@media"));
        assert!(!page.css.feature_hits.contains_key("css:sel::not()"));
        assert!(!page.css.feature_hits.contains_key("css:sel::root"));
        assert!(!page.css.feature_hits.contains_key("css:sel:::after"));
        assert!(page.css.feature_hits.contains_key("css:sel:::placeholder"));
        assert!(page.css.feature_hits.contains_key("css:at:@keyframes"));
        assert!(page.css.feature_hits.contains_key("css:val:conic-gradient()"));
        assert!(page.css.feature_hits.contains_key("css:prop:backdrop-filter"));
        assert!(page.css.feature_hits.contains_key("css:display:flow-root"));

        // JS/WebAPI assertions: implemented surfaces are in `supported_feature_hits`;
        // stubbed/unimplemented surfaces (like `fetch`) remain in `feature_hits`.
        assert!(page.js.feature_hits.contains_key("webapi:net:fetch"));
        assert!(!page.js.feature_hits.contains_key("js:syntax:const/let"));
        assert!(!page.js.feature_hits.contains_key("webapi:dom:querySelector"));
        assert!(page.js.supported_feature_hits.contains_key("js:syntax:const/let"));
        assert!(page.js.supported_feature_hits.contains_key("js:syntax:arrow-fn"));
        assert!(page.js.supported_feature_hits.contains_key("js:syntax:async/await"));
        assert!(page.js.supported_feature_hits.contains_key("js:syntax:optional-chaining"));
        assert!(page.js.supported_feature_hits.contains_key("webapi:dom:querySelector"));
        assert!(page.js.supported_feature_hits.contains_key("webapi:dom:getElementById"));
        assert!(page.js.supported_feature_hits.contains_key("webapi:dom:classList"));
        assert!(page.js.supported_feature_hits.contains_key("webapi:events:addEventListener"));
        assert!(page.js.supported_feature_hits.contains_key("webapi:storage:WebStorage"));

        // Ranker & report rendering
        let corpus = CorpusAudit::from_pages(vec![page]);
        assert!(!corpus.ranked.is_empty());
        let md = render_markdown_report(&corpus);
        assert!(md.contains("pbrowser Automated Compatibility & Feature-Gap Backlog"));
        let json = render_json_report(&corpus);
        assert!(json.contains("\"ranked_features\""));
    }
}
