//! Resilient HTML tree builder that flattens into `core_arena::DomArena` in strict pre-order DFS.

use crate::tokenizer::{Token, tokenize_mode};
use core_arena::{AtomTable, DomArena, NodeId, NodeKind, TagId};

/// Extracted `<script>` element metadata in document order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptTag {
    pub src: Option<String>,
    pub inline: String,
    pub defer: bool,
    pub is_module: bool,
}

/// Result of parsing an HTML document.
#[derive(Clone, Debug)]
pub struct ParsedDocument {
    pub dom: DomArena,
    pub title: String,
    pub base_href: Option<String>,
    pub meta_refresh: Option<(u32, String)>,
    pub inline_styles: Vec<String>,
    pub stylesheet_hrefs: Vec<String>,
    pub scripts: Vec<ScriptTag>,
}

struct TempNode {
    kind: NodeKind,
    tag_name: String,
    tag_id: TagId,
    attrs: Vec<(String, String)>,
    text: String,
    children: Vec<usize>,
}

/// Parses an HTML string into a `ParsedDocument` with a strict pre-order DFS `DomArena`.
pub fn parse_html(html: &str) -> ParsedDocument {
    parse_html_with_atoms(html, None)
}

/// Parses an HTML fragment (e.g., for `innerHTML` / `insertAdjacentHTML`) into a
/// `ParsedDocument` whose `dom` root (`NodeId::ROOT`) holds the fragment's top-level nodes.
pub fn parse_html_fragment(html: &str) -> ParsedDocument {
    parse_html_inner(html, None, true, false)
}

/// Parses an HTML fragment into a `ParsedDocument`, optionally seeding `DomArena` with an
/// existing `AtomTable`.
pub fn parse_html_fragment_with_atoms(html: &str, seed_atoms: Option<AtomTable>) -> ParsedDocument {
    parse_html_inner(html, seed_atoms, true, false)
}

/// Parses an HTML string into a `ParsedDocument`, optionally seeding `DomArena` with an
/// origin-persistent `AtomTable` so `AtomId`s match cached `CompiledStylesheet`s.
pub fn parse_html_with_atoms(html: &str, seed_atoms: Option<AtomTable>) -> ParsedDocument {
    parse_html_inner(html, seed_atoms, false, false)
}

/// Parses an `application/xhtml+xml` document (e.g. `.xht`, used by most of the W3C CSS 2.1
/// test suite). Shares the HTML tree builder, whose self-closing handling and lack of implied
/// `<tbody>` already match XML; the tokenizer additionally unwraps CDATA in raw-text elements.
pub fn parse_xhtml_with_atoms(html: &str, seed_atoms: Option<AtomTable>) -> ParsedDocument {
    parse_html_inner(html, seed_atoms, false, true)
}

fn ensure_html_node(
    nodes: &mut Vec<TempNode>,
    stack: &mut Vec<usize>,
    html_idx: &mut Option<usize>,
) -> usize {
    if let Some(hi) = *html_idx {
        if !stack.contains(&hi) {
            stack.push(hi);
        }
        return hi;
    }
    let idx = nodes.len();
    nodes.push(TempNode {
        kind: NodeKind::Element,
        tag_name: "html".to_string(),
        tag_id: TagId::Html,
        attrs: Vec::new(),
        text: String::new(),
        children: Vec::new(),
    });
    nodes[0].children.push(idx);
    *html_idx = Some(idx);
    stack.push(idx);
    idx
}

fn ensure_head_node(
    nodes: &mut Vec<TempNode>,
    stack: &mut Vec<usize>,
    html_idx: &mut Option<usize>,
    head_idx: &mut Option<usize>,
) -> usize {
    if let Some(hi) = *head_idx {
        if !stack.contains(&hi) {
            stack.push(hi);
        }
        return hi;
    }
    let html = ensure_html_node(nodes, stack, html_idx);
    let idx = nodes.len();
    nodes.push(TempNode {
        kind: NodeKind::Element,
        tag_name: "head".to_string(),
        tag_id: TagId::Head,
        attrs: Vec::new(),
        text: String::new(),
        children: Vec::new(),
    });
    nodes[html].children.push(idx);
    *head_idx = Some(idx);
    stack.push(idx);
    idx
}

fn close_head_node(
    stack: &mut Vec<usize>,
    head_idx: Option<usize>,
    head_closed: &mut bool,
) {
    if let Some(hi) = head_idx
        && let Some(pos) = stack.iter().rposition(|&idx| idx == hi)
    {
        stack.truncate(pos);
    }
    *head_closed = true;
}

fn ensure_body_node(
    nodes: &mut Vec<TempNode>,
    stack: &mut Vec<usize>,
    html_idx: &mut Option<usize>,
    head_idx: &mut Option<usize>,
    body_idx: &mut Option<usize>,
    head_closed: &mut bool,
) -> usize {
    if let Some(bi) = *body_idx {
        if !stack.contains(&bi) {
            stack.push(bi);
        }
        return bi;
    }
    if head_idx.is_none() {
        ensure_head_node(nodes, stack, html_idx, head_idx);
    }
    close_head_node(stack, *head_idx, head_closed);
    let html = ensure_html_node(nodes, stack, html_idx);
    let idx = nodes.len();
    nodes.push(TempNode {
        kind: NodeKind::Element,
        tag_name: "body".to_string(),
        tag_id: TagId::Body,
        attrs: Vec::new(),
        text: String::new(),
        children: Vec::new(),
    });
    nodes[html].children.push(idx);
    *body_idx = Some(idx);
    stack.push(idx);
    idx
}

fn merge_missing_attrs(dst: &mut Vec<(String, String)>, src: Vec<(String, String)>) {
    for (k, v) in src {
        if !dst.iter().any(|(ek, _)| ek == &k) {
            dst.push((k, v));
        }
    }
}

fn parse_html_inner(
    html: &str,
    seed_atoms: Option<AtomTable>,
    is_fragment: bool,
    xml: bool,
) -> ParsedDocument {
    let tokens = tokenize_mode(html, xml);
    let mut nodes: Vec<TempNode> = Vec::with_capacity(tokens.len() / 2 + 8);

    // Node 0: Document root
    nodes.push(TempNode {
        kind: NodeKind::Document,
        tag_name: String::new(),
        tag_id: TagId::Unknown,
        attrs: Vec::new(),
        text: String::new(),
        children: Vec::new(),
    });

    // Stack of open node indices into `nodes` (always starts with 0 = Document)
    let mut stack: Vec<usize> = vec![0];
    let mut html_idx: Option<usize> = None;
    let mut head_idx: Option<usize> = None;
    let mut body_idx: Option<usize> = None;
    let mut head_closed = false;

    let mut title = String::new();
    let mut base_href: Option<String> = None;
    let mut meta_refresh: Option<(u32, String)> = None;
    let mut inline_styles: Vec<String> = Vec::new();
    let mut stylesheet_hrefs: Vec<String> = Vec::new();
    let mut scripts: Vec<ScriptTag> = Vec::new();
    let mut active_script: Option<usize> = None;

    for token in tokens {
        match token {
            Token::Doctype => {}
            Token::Comment(text) => {
                let parent = *stack.last().unwrap_or(&0);
                let idx = nodes.len();
                nodes.push(TempNode {
                    kind: NodeKind::Comment,
                    tag_name: String::new(),
                    tag_id: TagId::Unknown,
                    attrs: Vec::new(),
                    text,
                    children: Vec::new(),
                });
                nodes[parent].children.push(idx);
            }
            Token::Text(text) => {
                let mut parent = *stack.last().unwrap_or(&0);
                let parent_tag = nodes[parent].tag_id;
                let in_noscript = stack.iter().any(|&idx| nodes[idx].tag_id == TagId::Noscript);
                let in_svg = in_svg_scope(&stack, &nodes);
                if parent_tag == TagId::Style {
                    if !in_noscript && !in_svg {
                        inline_styles.push(text.clone());
                    }
                } else if parent_tag == TagId::Script {
                    if !in_noscript && let Some(si) = active_script {
                        scripts[si].inline.push_str(&text);
                    }
                } else if parent_tag == TagId::Title && title.is_empty() && !in_svg {
                    let trimmed = text.split_whitespace().collect::<Vec<_>>().join(" ");
                    if !trimmed.is_empty() {
                        title = trimmed;
                    }
                }
                if !is_fragment
                    && body_idx.is_none()
                    && (parent == 0 || html_idx == Some(parent) || head_idx == Some(parent))
                {
                    if text.bytes().all(|b| b.is_ascii_whitespace()) {
                        if parent == 0 {
                            continue;
                        }
                    } else {
                        parent = ensure_body_node(
                            &mut nodes,
                            &mut stack,
                            &mut html_idx,
                            &mut head_idx,
                            &mut body_idx,
                            &mut head_closed,
                        );
                    }
                }
                // Coalesce adjacent text nodes under the same parent
                if let Some(&last_child) = nodes[parent].children.last()
                    && nodes[last_child].kind == NodeKind::Text
                {
                    nodes[last_child].text.push_str(&text);
                    continue;
                }
                let idx = nodes.len();
                nodes.push(TempNode {
                    kind: NodeKind::Text,
                    tag_name: String::new(),
                    tag_id: TagId::Unknown,
                    attrs: Vec::new(),
                    text,
                    children: Vec::new(),
                });
                nodes[parent].children.push(idx);
            }
            Token::StartTag {
                name,
                attrs,
                self_closing,
            } => {
                let tag_id = TagId::from_ascii_lowercase(&name);

                // Extract <base href>, <meta http-equiv="refresh">, <link rel="stylesheet">, and <script>
                // (ignored inside <noscript> when scripting is enabled per HTML5 §13.2.6.4.4).
                let in_noscript = stack.iter().any(|&idx| nodes[idx].tag_id == TagId::Noscript);
                if in_noscript {
                    // Do not extract styles, meta-refresh, or scripts from <noscript>.
                } else if tag_id == TagId::Base && base_href.is_none() {
                    if let Some((_, href)) = attrs.iter().find(|(k, _)| k == "href")
                        && !href.is_empty()
                    {
                        base_href = Some(href.clone());
                    }
                } else if tag_id == TagId::Meta && meta_refresh.is_none() {
                    let is_refresh = attrs
                        .iter()
                        .any(|(k, v)| k == "http-equiv" && v.trim().eq_ignore_ascii_case("refresh"));
                    if is_refresh
                        && let Some((_, content)) = attrs.iter().find(|(k, _)| k == "content")
                    {
                        meta_refresh = parse_meta_refresh(content);
                    }
                } else if tag_id == TagId::Link {
                    let is_stylesheet = attrs.iter().any(|(k, v)| {
                        if k != "rel" {
                            return false;
                        }
                        let mut has_stylesheet = false;
                        let mut is_alternate = false;
                        for tok in v.split_ascii_whitespace() {
                            if tok.eq_ignore_ascii_case("stylesheet") {
                                has_stylesheet = true;
                            } else if tok.eq_ignore_ascii_case("alternate") {
                                is_alternate = true;
                            }
                        }
                        has_stylesheet && !is_alternate
                    });
                    let is_disabled = attrs.iter().any(|(k, _)| k == "disabled");
                    let is_print_only = attrs.iter().any(|(k, v)| {
                        k == "media" && v.trim().eq_ignore_ascii_case("print")
                    });
                    if is_stylesheet
                        && !is_disabled
                        && !is_print_only
                        && let Some((_, href)) = attrs.iter().find(|(k, _)| k == "href")
                        && !href.is_empty()
                    {
                        stylesheet_hrefs.push(href.clone());
                    }
                } else if tag_id == TagId::Script {
                    let script_type = attrs
                        .iter()
                        .find(|(k, _)| k == "type")
                        .map(|(_, v)| v.split(';').next().unwrap_or("").trim());
                    let is_js_type = match script_type {
                        None | Some("") => true,
                        Some(t) => {
                            t.eq_ignore_ascii_case("text/javascript")
                                || t.eq_ignore_ascii_case("application/javascript")
                                || t.eq_ignore_ascii_case("application/ecmascript")
                                || t.eq_ignore_ascii_case("text/ecmascript")
                                || t.eq_ignore_ascii_case("module")
                        }
                    };
                    if is_js_type {
                        let src = attrs
                            .iter()
                            .find(|(k, _)| k == "src")
                            .map(|(_, v)| v.clone())
                            .filter(|s| !s.is_empty());
                        let defer = attrs.iter().any(|(k, _)| k == "defer");
                        let is_module =
                            script_type.is_some_and(|t| t.eq_ignore_ascii_case("module"));
                        let si = scripts.len();
                        scripts.push(ScriptTag {
                            src,
                            inline: String::new(),
                            defer,
                            is_module,
                        });
                        active_script = if !self_closing { Some(si) } else { None };
                    } else {
                        active_script = None;
                    }
                }

                // HTML5 §13.2.6.5 foreign-content breakout when an HTML-only breakout tag
                // appears directly inside <svg> (not inside <foreignObject>/<desc>/<title>).
                if in_svg_foreign_content(&stack, &nodes) && is_svg_breakout_tag(&name, &attrs) {
                    while stack.len() > 1 {
                        let top = stack[stack.len() - 1];
                        if is_html_integration_point(&nodes[top]) || !in_svg_scope(&stack, &nodes) {
                            break;
                        }
                        stack.pop();
                    }
                }

                if !is_fragment && !in_svg_foreign_content(&stack, &nodes) {
                    match tag_id {
                        TagId::Html => {
                            if let Some(hi) = html_idx {
                                merge_missing_attrs(&mut nodes[hi].attrs, attrs);
                            } else {
                                let idx = nodes.len();
                                nodes.push(TempNode {
                                    kind: NodeKind::Element,
                                    tag_name: name,
                                    tag_id,
                                    attrs,
                                    text: String::new(),
                                    children: Vec::new(),
                                });
                                nodes[0].children.push(idx);
                                html_idx = Some(idx);
                                if !self_closing {
                                    stack.push(idx);
                                }
                            }
                            continue;
                        }
                        TagId::Head => {
                            if head_idx.is_some() || body_idx.is_some() {
                                if let Some(hi) = head_idx
                                    && body_idx.is_none()
                                {
                                    merge_missing_attrs(&mut nodes[hi].attrs, attrs);
                                }
                            } else {
                                let html_parent = ensure_html_node(&mut nodes, &mut stack, &mut html_idx);
                                let idx = nodes.len();
                                nodes.push(TempNode {
                                    kind: NodeKind::Element,
                                    tag_name: name,
                                    tag_id,
                                    attrs,
                                    text: String::new(),
                                    children: Vec::new(),
                                });
                                nodes[html_parent].children.push(idx);
                                head_idx = Some(idx);
                                if !self_closing {
                                    stack.push(idx);
                                }
                            }
                            continue;
                        }
                        TagId::Body => {
                            if let Some(bi) = body_idx {
                                merge_missing_attrs(&mut nodes[bi].attrs, attrs);
                            } else {
                                if head_idx.is_none() {
                                    ensure_head_node(&mut nodes, &mut stack, &mut html_idx, &mut head_idx);
                                }
                                close_head_node(&mut stack, head_idx, &mut head_closed);
                                let html_parent = ensure_html_node(&mut nodes, &mut stack, &mut html_idx);
                                let idx = nodes.len();
                                nodes.push(TempNode {
                                    kind: NodeKind::Element,
                                    tag_name: name,
                                    tag_id,
                                    attrs,
                                    text: String::new(),
                                    children: Vec::new(),
                                });
                                nodes[html_parent].children.push(idx);
                                body_idx = Some(idx);
                                if !self_closing {
                                    stack.push(idx);
                                }
                            }
                            continue;
                        }
                        _ if body_idx.is_none() => {
                            if matches!(
                                tag_id,
                                TagId::Base
                                    | TagId::Link
                                    | TagId::Meta
                                    | TagId::Noscript
                                    | TagId::Script
                                    | TagId::Style
                                    | TagId::Title
                            ) {
                                let hi = ensure_head_node(
                                    &mut nodes,
                                    &mut stack,
                                    &mut html_idx,
                                    &mut head_idx,
                                );
                                if head_closed && !stack.contains(&hi) {
                                    stack.push(hi);
                                }
                            } else {
                                ensure_body_node(
                                    &mut nodes,
                                    &mut stack,
                                    &mut html_idx,
                                    &mut head_idx,
                                    &mut body_idx,
                                    &mut head_closed,
                                );
                            }
                        }
                        _ => {}
                    }
                }

                // Auto-closing rules for real-world HTML
                if !in_svg_foreign_content(&stack, &nodes) {
                    apply_auto_close(&mut stack, &nodes, tag_id);
                }

                let parent = *stack.last().unwrap_or(&0);
                let idx = nodes.len();
                nodes.push(TempNode {
                    kind: NodeKind::Element,
                    tag_name: name,
                    tag_id,
                    attrs,
                    text: String::new(),
                    children: Vec::new(),
                });
                nodes[parent].children.push(idx);

                if !self_closing && !tag_id.is_void() {
                    stack.push(idx);
                }
            }
            Token::EndTag { name } => {
                let tag_id = TagId::from_ascii_lowercase(&name);
                if tag_id == TagId::Script {
                    active_script = None;
                }
                if tag_id.is_void() {
                    continue;
                }
                if !is_fragment {
                    if tag_id == TagId::Head {
                        close_head_node(&mut stack, head_idx, &mut head_closed);
                        continue;
                    }
                    if tag_id == TagId::Body || tag_id == TagId::Html {
                        continue;
                    }
                }
                // Find matching open tag on stack, respecting table/body scope boundaries
                if let Some(pos) = find_matching_open_tag(&stack, &nodes, &name, tag_id) {
                    stack.truncate(pos);
                }
            }
        }
    }

    if !is_fragment {
        if head_idx.is_none() {
            ensure_head_node(&mut nodes, &mut stack, &mut html_idx, &mut head_idx);
        }
        if body_idx.is_none() {
            ensure_body_node(
                &mut nodes,
                &mut stack,
                &mut html_idx,
                &mut head_idx,
                &mut body_idx,
                &mut head_closed,
            );
        }
    }

    // Flatten `nodes` into `DomArena` in strict pre-order DFS
    let mut dom = match seed_atoms {
        Some(atoms) => DomArena::with_atoms(atoms, nodes.len()),
        None => DomArena::with_capacity(nodes.len()),
    };
    flatten_into_arena(&nodes, 0, NodeId::NONE, &mut dom);
    dom.finalize_tree();

    ParsedDocument {
        dom,
        title,
        base_href,
        meta_refresh,
        inline_styles,
        stylesheet_hrefs,
        scripts,
    }
}

/// Parses `<meta http-equiv="refresh" content="0; url=https://example.com">` into `(delay_secs, url)`.
fn parse_meta_refresh(content: &str) -> Option<(u32, String)> {
    let trimmed = content.trim();
    let (delay_part, rest) = trimmed.split_once(';')?;
    let delay: u32 = delay_part.trim().parse().ok()?;
    let rest = rest.trim();
    let url_part = if let Some((k, v)) = rest.split_once('=') {
        if k.trim().eq_ignore_ascii_case("url") {
            v.trim()
        } else {
            return None;
        }
    } else {
        rest
    };
    let unquoted = url_part
        .trim_matches('"')
        .trim_matches('\'')
        .trim()
        .to_string();
    if unquoted.is_empty() {
        None
    } else {
        Some((delay, unquoted))
    }
}

fn apply_auto_close(stack: &mut Vec<usize>, nodes: &[TempNode], incoming: TagId) {
    match incoming {
        // Opening <body> closes <head>
        TagId::Body => {
            pop_if_in_scope(stack, nodes, &[TagId::Head], &[TagId::Html]);
        }
        // Block-level elements auto-close an open <p>
        TagId::Address
        | TagId::Article
        | TagId::Aside
        | TagId::Blockquote
        | TagId::Details
        | TagId::Dialog
        | TagId::Div
        | TagId::Dl
        | TagId::Fieldset
        | TagId::Figcaption
        | TagId::Figure
        | TagId::Footer
        | TagId::Form
        | TagId::H1
        | TagId::H2
        | TagId::H3
        | TagId::H4
        | TagId::H5
        | TagId::H6
        | TagId::Header
        | TagId::Hr
        | TagId::Main
        | TagId::Nav
        | TagId::Ol
        | TagId::P
        | TagId::Pre
        | TagId::Section
        | TagId::Table
        | TagId::Ul => {
            pop_if_in_scope(
                stack,
                nodes,
                &[TagId::P],
                &[TagId::Table, TagId::Td, TagId::Th, TagId::Body, TagId::Html],
            );
        }
        // <li> auto-closes open <li> within the current list
        TagId::Li => {
            pop_if_in_scope(
                stack,
                nodes,
                &[TagId::Li],
                &[TagId::Ul, TagId::Ol, TagId::Menu, TagId::Table, TagId::Body],
            );
        }
        // <dt>/<dd> auto-close open <dt>/<dd> within current <dl>
        TagId::Dt | TagId::Dd => {
            pop_if_in_scope(
                stack,
                nodes,
                &[TagId::Dt, TagId::Dd],
                &[TagId::Dl, TagId::Table, TagId::Body],
            );
        }
        // <option> auto-closes open <option>
        TagId::Option => {
            pop_if_in_scope(
                stack,
                nodes,
                &[TagId::Option],
                &[TagId::Select, TagId::Optgroup, TagId::Body],
            );
        }
        // <optgroup> auto-closes <option> and <optgroup>
        TagId::Optgroup => {
            pop_if_in_scope(
                stack,
                nodes,
                &[TagId::Option, TagId::Optgroup],
                &[TagId::Select, TagId::Body],
            );
        }
        // <td>/<th> auto-close open <td>/<th> within current <tr>/<table>
        TagId::Td | TagId::Th => {
            pop_if_in_scope(
                stack,
                nodes,
                &[TagId::Td, TagId::Th],
                &[TagId::Tr, TagId::Table, TagId::Body],
            );
        }
        // <tr> auto-closes open <tr> (and any unclosed <td>/<th> inside it) within current <table>
        TagId::Tr => {
            pop_if_in_scope(
                stack,
                nodes,
                &[TagId::Tr],
                &[TagId::Tbody, TagId::Thead, TagId::Tfoot, TagId::Table, TagId::Body],
            );
        }
        // Table sections auto-close sibling table sections within current <table>
        TagId::Thead | TagId::Tbody | TagId::Tfoot => {
            pop_if_in_scope(
                stack,
                nodes,
                &[TagId::Thead, TagId::Tbody, TagId::Tfoot],
                &[TagId::Table, TagId::Body],
            );
        }
        _ => {}
    }
}

fn in_svg_scope(stack: &[usize], nodes: &[TempNode]) -> bool {
    stack.iter().any(|&idx| nodes[idx].tag_id == TagId::Svg)
}

#[inline]
fn is_html_integration_point(node: &TempNode) -> bool {
    matches!(node.tag_name.as_str(), "foreignobject" | "desc" | "title")
}

/// Returns `true` when the parser's current insertion mode is SVG foreign content
/// (inside `<svg>` without an intervening HTML integration point like `<foreignObject>`,
/// `<desc>`, or `<title>`).
fn in_svg_foreign_content(stack: &[usize], nodes: &[TempNode]) -> bool {
    for &idx in stack[1..].iter().rev() {
        let node = &nodes[idx];
        if is_html_integration_point(node) {
            return false;
        }
        if node.tag_id == TagId::Svg {
            return true;
        }
        if matches!(node.tag_id, TagId::Body | TagId::Html) {
            return false;
        }
    }
    false
}

/// HTML5 §13.2.6.5 start-tag names that break out of SVG foreign content.
fn is_svg_breakout_tag(name: &str, attrs: &[(String, String)]) -> bool {
    if name == "font" {
        return attrs
            .iter()
            .any(|(k, _)| k == "color" || k == "face" || k == "size");
    }
    matches!(
        name,
        "b" | "big"
            | "blockquote"
            | "body"
            | "br"
            | "center"
            | "code"
            | "dd"
            | "div"
            | "dl"
            | "dt"
            | "em"
            | "embed"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "head"
            | "hr"
            | "i"
            | "img"
            | "li"
            | "menu"
            | "meta"
            | "nobr"
            | "ol"
            | "p"
            | "pre"
            | "ruby"
            | "s"
            | "small"
            | "span"
            | "strong"
            | "strike"
            | "sub"
            | "sup"
            | "table"
            | "tt"
            | "u"
            | "ul"
            | "var"
    )
}

fn pop_if_in_scope(
    stack: &mut Vec<usize>,
    nodes: &[TempNode],
    targets: &[TagId],
    barriers: &[TagId],
) {
    for pos in (1..stack.len()).rev() {
        let node = &nodes[stack[pos]];
        let tag = node.tag_id;
        if targets.contains(&tag) {
            stack.truncate(pos);
            return;
        }
        if barriers.contains(&tag) || tag == TagId::Svg || node.tag_name == "foreignobject" {
            return;
        }
    }
}

fn find_matching_open_tag(
    stack: &[usize],
    nodes: &[TempNode],
    name: &str,
    tag_id: TagId,
) -> Option<usize> {
    let is_table_closing = matches!(
        tag_id,
        TagId::Table | TagId::Thead | TagId::Tbody | TagId::Tfoot | TagId::Tr | TagId::Td | TagId::Th
    );

    for pos in (1..stack.len()).rev() {
        let node = &nodes[stack[pos]];
        if node.tag_name == name {
            return Some(pos);
        }
        // Don't let stray closing tags inside <svg> or <foreignObject> escape their boundary
        if tag_id != TagId::Svg && (node.tag_id == TagId::Svg || node.tag_name == "foreignobject") {
            return None;
        }
        // Don't let stray inline/div closing tags cross out of table cells or tables
        if tag_id != TagId::Svg
            && !is_table_closing
            && matches!(node.tag_id, TagId::Table | TagId::Td | TagId::Th | TagId::Html)
        {
            return None;
        }
        if tag_id != TagId::Table
            && tag_id != TagId::Body
            && tag_id != TagId::Html
            && tag_id != TagId::Svg
            && node.tag_id == TagId::Table
        {
            return None;
        }
    }
    None
}

fn flatten_into_arena(
    nodes: &[TempNode],
    root_idx: usize,
    root_parent: NodeId,
    dom: &mut DomArena,
) {
    // Iterative DFS stack to avoid stack overflow on deeply nested adversarial HTML
    let mut work: Vec<(usize, NodeId)> = Vec::with_capacity(64);
    work.push((root_idx, root_parent));

    let mut attr_refs: Vec<(&str, &str)> = Vec::new();

    while let Some((idx, parent_id)) = work.pop() {
        let node = &nodes[idx];
        let my_id = match node.kind {
            NodeKind::Document => dom.push_document(),
            NodeKind::Element => {
                attr_refs.clear();
                for (k, v) in &node.attrs {
                    attr_refs.push((k.as_str(), v.as_str()));
                }
                dom.push_element(parent_id, &node.tag_name, &attr_refs)
            }
            NodeKind::Text => dom.push_text(parent_id, &node.text),
            NodeKind::Comment => dom.push_comment(parent_id, &node.text),
        };

        // Push children in reverse so the first child is popped first (pre-order DFS)
        for &child_idx in node.children.iter().rev() {
            work.push((child_idx, my_id));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_world_html_with_auto_closing_and_metadata() {
        let html = r#"<!DOCTYPE html>
<html>
<head>
  <title>Test &amp; Demo &#x2014; Page</title>
  <base href="https://example.com/sub/">
  <link rel="stylesheet" href="style.css">
  <style>body { color: #111; } a > b { font-weight: bold; }</style>
  <script>if (a < b && c > d) { document.write("<p>not a tag</p>"); }</script>
</head>
<body>
  <div id="app" class="container main">
    <p>First paragraph
    <p>Second paragraph with <br>break and &nbsp;entity&#169;
    <ul>
      <li>Item 1
      <li>Item 2
    </ul>
    <table>
      <tr><td>Cell 1<td>Cell 2
      <tr><td>Cell 3<td>Cell 4
    </table>
    <a href="https://example.com/?a=1&copy=2&amp;b=3">Link</a>
  </div>
</body>
</html>"#;

        let parsed = parse_html(html);
        parsed.dom.validate_invariants().expect("DFS invariants must hold");
        assert_eq!(parsed.title, "Test & Demo \u{2014} Page");
        assert_eq!(parsed.base_href.as_deref(), Some("https://example.com/sub/"));
        assert_eq!(parsed.stylesheet_hrefs, vec!["style.css"]);
        assert_eq!(parsed.inline_styles.len(), 1);
        assert!(parsed.inline_styles[0].contains("a > b"));

        // Verify <script> text did not create a <p> element
        let p_count = (0..parsed.dom.len())
            .filter(|&i| parsed.dom.tag(NodeId(i as u32)) == TagId::P)
            .count();
        assert_eq!(p_count, 2);

        // Verify <li> auto-closing created 2 sibling <li> under <ul>
        let li_count = (0..parsed.dom.len())
            .filter(|&i| parsed.dom.tag(NodeId(i as u32)) == TagId::Li)
            .count();
        assert_eq!(li_count, 2);

        // Verify table auto-closing: 2 <tr> and 4 <td>
        let tr_count = (0..parsed.dom.len())
            .filter(|&i| parsed.dom.tag(NodeId(i as u32)) == TagId::Tr)
            .count();
        let td_count = (0..parsed.dom.len())
            .filter(|&i| parsed.dom.tag(NodeId(i as u32)) == TagId::Td)
            .count();
        assert_eq!(tr_count, 2);
        assert_eq!(td_count, 4);

        // Verify href entity decoding did NOT corrupt `&copy=2`
        let link_id = (0..parsed.dom.len())
            .map(|i| NodeId(i as u32))
            .find(|&id| parsed.dom.tag(id) == TagId::A)
            .expect("link element");
        assert_eq!(
            parsed.dom.attr_href(link_id),
            Some("https://example.com/?a=1&copy=2&b=3")
        );
    }

    #[test]
    fn handles_malformed_and_deeply_nested_html() {
        let html = "<div><span><b>unclosed</div><p>after</p></td></tr>";
        let parsed = parse_html(html);
        parsed.dom.validate_invariants().expect("DFS invariants must hold");
    }

    #[test]
    fn extracts_scripts_in_document_order_and_parses_fragments() {
        let html = r#"<!DOCTYPE html>
<html>
<head>
  <script src="app.js" defer></script>
  <script type="module" src="mod.mjs"></script>
</head>
<body>
  <script>console.log("inline 1");</script>
  <script type="MODULE">import x from "./x.js";</script>
</body>
</html>"#;
        let parsed = parse_html(html);
        parsed.dom.validate_invariants().expect("DFS invariants must hold");
        assert_eq!(
            parsed.scripts,
            vec![
                ScriptTag {
                    src: Some("app.js".to_string()),
                    inline: String::new(),
                    defer: true,
                    is_module: false,
                },
                ScriptTag {
                    src: Some("mod.mjs".to_string()),
                    inline: String::new(),
                    defer: false,
                    is_module: true,
                },
                ScriptTag {
                    src: None,
                    inline: "console.log(\"inline 1\");".to_string(),
                    defer: false,
                    is_module: false,
                },
                ScriptTag {
                    src: None,
                    inline: "import x from \"./x.js\";".to_string(),
                    defer: false,
                    is_module: true,
                },
            ]
        );

        let frag = parse_html_fragment("<li class='done'>Buy milk</li><li>Walk dog</li>");
        frag.dom.validate_invariants().expect("fragment invariants");
        let root = frag.dom.root().unwrap();
        assert_eq!(frag.dom.children(root).count(), 2);
    }

    #[test]
    fn svg_foreign_content_self_closing_breakout_and_no_metadata_leak() {
        let html = r##"<!DOCTYPE html>
<html>
<head><style>body { margin: 0; }</style></head>
<body>
  <div id="outer">
    <p id="para">
      <svg viewBox="0 0 100 100" preserveAspectRatio="xMidYMid meet">
        <title>Icon Title</title>
        <style>.svg-only { fill: red; }</style>
        <defs><linearGradient id="g"><stop offset="0%"/></linearGradient></defs>
        <g>
          <path d="M0 0 L10 10"/>
          <circle r=5/>
          <rect x="0" y="0" width="10" height="10"/>
          <line x1="0" y1="0" x2="10" y2="10"/>
          <ellipse cx="5" cy="5" rx="3" ry="2"/>
          <polygon points="0,0 10,0 5,10"/>
          <polyline points="0,0 5,5 10,0"/>
          <use href="#g"/>
          <svg><rect width="2" height="2"/></svg>
        </g>
        <foreignObject width="50" height="50">
          <div id="fo-inner">inner</div>
        </foreignObject>
        <!-- stray closing div inside svg must not pop outer div -->
        </div>
      </svg>
    </p>
    <svg id="unclosed"><path d="M0 0">
    <div id="after-breakout">after</div>
  </div>
</body>
</html>"##;

        let parsed = parse_html(html);
        parsed.dom.validate_invariants().expect("DFS invariants must hold");

        // SVG <title> and <style> must NOT leak into document metadata
        assert_eq!(parsed.title, "");
        assert_eq!(parsed.inline_styles, vec!["body { margin: 0; }"]);

        // Both <style> and <title> remain inside <svg> in the DOM for SVG rasterization
        let svg_count = (0..parsed.dom.len())
            .filter(|&i| parsed.dom.tag(NodeId(i as u32)) == TagId::Svg)
            .count();
        assert_eq!(svg_count, 3);

        // <path/>, <circle/>, <rect/> etc. are siblings under <g>, not nested inside each other
        let path_id = (0..parsed.dom.len())
            .map(|i| NodeId(i as u32))
            .find(|&id| parsed.dom.tag_name(id) == "path")
            .expect("path element");
        let circle_id = (0..parsed.dom.len())
            .map(|i| NodeId(i as u32))
            .find(|&id| parsed.dom.tag_name(id) == "circle")
            .expect("circle element");
        assert_eq!(parsed.dom.parent(path_id), parsed.dom.parent(circle_id));

        // Mixed-case attributes are preserved (lowercased)
        let first_svg = (0..parsed.dom.len())
            .map(|i| NodeId(i as u32))
            .find(|&id| parsed.dom.tag(id) == TagId::Svg)
            .expect("first svg");
        assert_eq!(parsed.dom.attr(first_svg, "viewbox"), Some("0 0 100 100"));
        assert_eq!(
            parsed.dom.attr(first_svg, "preserveaspectratio"),
            Some("xMidYMid meet")
        );

        // <p id="para"> was NOT broken by <foreignObject><div id="fo-inner">
        let fo_inner = (0..parsed.dom.len())
            .map(|i| NodeId(i as u32))
            .find(|&id| parsed.dom.attr_id(id) == Some("fo-inner"))
            .expect("fo-inner");
        let fo_parent = parsed.dom.parent(fo_inner).unwrap();
        assert_eq!(parsed.dom.tag_name(fo_parent), "foreignobject");
        let svg_parent = parsed.dom.parent(fo_parent).unwrap();
        assert_eq!(parsed.dom.tag(svg_parent), TagId::Svg);
        let para_parent = parsed.dom.parent(svg_parent).unwrap();
        assert_eq!(parsed.dom.attr_id(para_parent), Some("para"));

        // <div id="after-breakout"> broke out of <svg id="unclosed"> and sits inside <div id="outer">
        let after_breakout = (0..parsed.dom.len())
            .map(|i| NodeId(i as u32))
            .find(|&id| parsed.dom.attr_id(id) == Some("after-breakout"))
            .expect("after-breakout");
        let outer = parsed.dom.parent(after_breakout).unwrap();
        assert_eq!(parsed.dom.attr_id(outer), Some("outer"));
    }

    #[test]
    fn noscript_wip_preserved() {
        let html = r#"<head><noscript><style>.no { display: none; }</style><link rel="stylesheet" href="no.css"></noscript></head>"#;
        let parsed = parse_html(html);
        assert!(parsed.inline_styles.is_empty());
        assert!(parsed.stylesheet_hrefs.is_empty());
    }

    #[test]
    fn implicit_html_head_body_synthesized_for_documents_only() {
        let parsed = parse_html("<!doctype html><link rel='stylesheet' href='a.css'><div id='d'>hi</div>");
        parsed.dom.validate_invariants().expect("DFS invariants must hold");
        let root_children: Vec<TagId> = parsed
            .dom
            .children(NodeId::ROOT)
            .map(|id| parsed.dom.tag(id))
            .collect();
        assert_eq!(root_children, vec![TagId::Html]);
        let html_id = parsed.dom.children(NodeId::ROOT).next().unwrap();
        let html_children: Vec<TagId> = parsed
            .dom
            .children(html_id)
            .map(|id| parsed.dom.tag(id))
            .collect();
        assert_eq!(html_children, vec![TagId::Head, TagId::Body]);
        let head_id = parsed.dom.children(html_id).next().unwrap();
        let body_id = parsed.dom.children(html_id).nth(1).unwrap();
        assert_eq!(
            parsed.dom.children(head_id).map(|id| parsed.dom.tag(id)).collect::<Vec<_>>(),
            vec![TagId::Link]
        );
        assert_eq!(
            parsed.dom.children(body_id).map(|id| parsed.dom.tag(id)).collect::<Vec<_>>(),
            vec![TagId::Div]
        );

        let frag = parse_html_fragment("<li class='done'>Buy milk</li><li>Walk dog</li>");
        assert_eq!(frag.dom.children(NodeId::ROOT).count(), 2);
    }
}
