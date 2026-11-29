//! Linear-scan HTML DOM auditor over `core_arena::DomArena`.

use std::collections::BTreeMap;

use core_arena::{DomArena, NodeId, NodeKind, TagId};

/// HTML compatibility telemetry extracted from a single `DomArena`.
#[derive(Clone, Debug, Default)]
pub struct HtmlAudit {
    pub total_nodes: usize,
    pub element_count: usize,
    pub text_node_count: usize,
    pub visible_text_bytes: usize,
    pub script_tags: usize,
    pub inline_script_tags: usize,
    pub external_script_tags: usize,
    pub module_script_tags: usize,
    pub inline_script_bytes: usize,
    pub inline_event_handlers: usize,
    /// Counts of missing/unimplemented HTML features keyed by canonical feature ID (e.g. `html:tag:<svg>`).
    pub feature_hits: BTreeMap<String, usize>,
    /// Extracted inline JS snippets (`<script>` text + `on*` attribute values) for `js_audit`.
    pub inline_js_snippets: Vec<String>,
    /// Extracted inline `style="..."` attribute values for `css_audit`.
    pub inline_style_attrs: Vec<String>,
}

/// HTML tags that `TagId` recognizes in the parser but `pbrowser` does not yet render natively.
fn unimplemented_media_or_widget_tag(tag: TagId) -> Option<&'static str> {
    match tag {
        TagId::Svg => Some("html:tag:<svg>"),
        TagId::Canvas => Some("html:tag:<canvas>"),
        TagId::Video => Some("html:tag:<video>"),
        TagId::Audio => Some("html:tag:<audio>"),
        TagId::Iframe => Some("html:tag:<iframe>"),
        TagId::Picture => Some("html:tag:<picture>"),
        TagId::Details => Some("html:tag:<details>"),
        TagId::Dialog => Some("html:tag:<dialog>"),
        TagId::Progress => Some("html:tag:<progress>"),
        TagId::Meter => Some("html:tag:<meter>"),
        TagId::Template => Some("html:tag:<template>"),
        TagId::Object | TagId::Embed => Some("html:tag:<object>/<embed>"),
        _ => None,
    }
}

/// Notable HTML attributes that impact layout, media, or interactivity when unhandled.
fn classify_unhandled_attr(attr_name: &str) -> Option<&'static str> {
    match attr_name {
        "srcset" => Some("html:attr:srcset"),
        "sizes" => Some("html:attr:sizes"),
        "hidden" => Some("html:attr:hidden"),
        "loading" => Some("html:attr:loading"),
        "contenteditable" => Some("html:attr:contenteditable"),
        "placeholder" => Some("html:attr:placeholder"),
        "required" => Some("html:attr:required"),
        "disabled" => Some("html:attr:disabled"),
        "checked" => Some("html:attr:checked"),
        "tabindex" => Some("html:attr:tabindex"),
        "role" => Some("html:attr:role"),
        "dir" => Some("html:attr:dir"),
        "download" => Some("html:attr:download"),
        "target" => Some("html:attr:target"),
        "defer" => Some("html:attr:script-defer"),
        "async" => Some("html:attr:script-async"),
        "integrity" => Some("html:attr:integrity"),
        "crossorigin" => Some("html:attr:crossorigin"),
        _ if attr_name.starts_with("aria-") => Some("html:attr:aria-*"),
        _ if attr_name.starts_with("data-") => Some("html:attr:data-*"),
        _ => None,
    }
}

/// Performs an O(N) linear scan over `DomArena` to collect HTML compatibility telemetry.
pub fn audit_html(dom: &DomArena) -> HtmlAudit {
    let mut out = HtmlAudit {
        total_nodes: dom.len(),
        ..Default::default()
    };

    // Track whether a node is inside a non-visible subtree (<head>, <script>, <style>, <noscript>, <template>).
    // Because `DomArena` is flat pre-order DFS, we can just maintain the max `subtree_end` of active hidden ancestors.
    let mut hidden_until: u32 = 0;

    for i in 0..dom.len() {
        let id = NodeId(i as u32);
        let kind = dom.kind(id);
        let in_hidden = (i as u32) < hidden_until;

        match kind {
            NodeKind::Element => {
                out.element_count += 1;
                let tag = dom.tag(id);
                let sub_end = dom.subtree_end(id);

                if matches!(
                    tag,
                    TagId::Head | TagId::Script | TagId::Style | TagId::Noscript | TagId::Template
                ) && sub_end > hidden_until
                {
                    hidden_until = sub_end;
                }

                if tag == TagId::Unknown {
                    let raw_name = dom.tag_name(id);
                    if !raw_name.is_empty() {
                        // Distinguish custom elements (`foo-bar`) from other unknown tags
                        let key = if raw_name.contains('-') {
                            "html:tag:custom-element".to_string()
                        } else {
                            format!("html:tag:<{raw_name}>")
                        };
                        *out.feature_hits.entry(key).or_insert(0) += 1;
                    }
                } else if let Some(feat) = unimplemented_media_or_widget_tag(tag) {
                    *out.feature_hits.entry(feat.to_string()).or_insert(0) += 1;
                }

                // Inspect attributes
                let mut script_has_src = false;
                let mut script_is_module = false;

                for attr in dom.attrs(id) {
                    let name = dom.atoms().resolve(attr.name);
                    let val = dom.text_slice(attr.value);

                    if name == "style" && !val.trim().is_empty() {
                        out.inline_style_attrs.push(val.to_string());
                    } else if name.len() > 2 && name.starts_with("on") && name.as_bytes()[2].is_ascii_alphabetic() {
                        out.inline_event_handlers += 1;
                        *out.feature_hits
                            .entry(format!("html:event:{name}"))
                            .or_insert(0) += 1;
                        if !val.trim().is_empty() {
                            out.inline_js_snippets.push(val.to_string());
                        }
                    } else if let Some(feat) = classify_unhandled_attr(name) {
                        *out.feature_hits.entry(feat.to_string()).or_insert(0) += 1;
                    }

                    if tag == TagId::Script {
                        if name == "src" && !val.trim().is_empty() {
                            script_has_src = true;
                        } else if name == "type" && val.trim().eq_ignore_ascii_case("module") {
                            script_is_module = true;
                        }
                    }
                }

                if tag == TagId::Script {
                    out.script_tags += 1;
                    if script_is_module {
                        out.module_script_tags += 1;
                        *out.feature_hits
                            .entry("html:script:type=module".to_string())
                            .or_insert(0) += 1;
                    }
                    if script_has_src {
                        out.external_script_tags += 1;
                    } else {
                        out.inline_script_tags += 1;
                    }
                }
            }
            NodeKind::Text => {
                out.text_node_count += 1;
                let text = dom.text(id);
                if let Some(parent) = dom.parent(id)
                    && dom.tag(parent) == TagId::Script
                {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        out.inline_script_bytes += trimmed.len();
                        out.inline_js_snippets.push(trimmed.to_string());
                    }
                } else if !in_hidden {
                    let non_ws: usize = text.bytes().filter(|b| !b.is_ascii_whitespace()).count();
                    out.visible_text_bytes += non_ws;
                }
            }
            NodeKind::Document | NodeKind::Comment => {}
        }
    }

    out
}
