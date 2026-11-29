//! Pure helper functions for HTML serialization, CSS/dataset name conversion,
//! inline style manipulation, URL parsing, and `matchMedia` evaluation.

use core_arena::{DomArena, NodeId, NodeKind};

/// Converts camelCase (e.g. `backgroundColor` or `todoId`) to kebab-case (`background-color`, `todo-id`).
pub fn camel_to_kebab(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    for ch in s.chars() {
        if ch.is_ascii_uppercase() {
            out.push('-');
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

/// Converts kebab-case (`todo-id`) to camelCase (`todoId`).
pub fn kebab_to_camel(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut upper_next = false;
    for ch in s.chars() {
        if ch == '-' {
            upper_next = true;
        } else if upper_next {
            out.push(ch.to_ascii_uppercase());
            upper_next = false;
        } else {
            out.push(ch);
        }
    }
    out
}

/// Parses an inline `style` attribute into `(property, value)` pairs.
pub fn parse_inline_style(style_attr: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    for decl in style_attr.split(';') {
        let decl = decl.trim();
        if decl.is_empty() {
            continue;
        }
        if let Some((k, v)) = decl.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if !key.is_empty() {
                if let Some(existing) = pairs.iter_mut().find(|(ek, _)| *ek == key) {
                    existing.1 = val;
                } else {
                    pairs.push((key, val));
                }
            }
        }
    }
    pairs
}

/// Serializes `(property, value)` pairs back into an inline `style` attribute string.
pub fn serialize_inline_style(pairs: &[(String, String)]) -> String {
    let mut out = String::new();
    for (i, (k, v)) in pairs.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(k);
        out.push_str(": ");
        out.push_str(v);
        out.push(';');
    }
    out
}

/// Gets a single CSS property from an element's inline `style` attribute.
pub fn get_inline_style_prop(dom: &DomArena, node: NodeId, prop: &str) -> String {
    let key = camel_to_kebab(prop);
    let Some(raw) = dom.attr_style(node) else {
        return String::new();
    };
    for (k, v) in parse_inline_style(raw) {
        if k == key {
            return v;
        }
    }
    String::new()
}

/// Sets or removes a single CSS property on an element's inline `style` attribute.
pub fn set_inline_style_prop(dom: &mut DomArena, node: NodeId, prop: &str, val: &str) {
    let key = camel_to_kebab(prop);
    let mut pairs = dom
        .attr_style(node)
        .map(parse_inline_style)
        .unwrap_or_default();
    let trimmed = val.trim();
    if trimmed.is_empty() {
        pairs.retain(|(k, _)| *k != key);
    } else if let Some(existing) = pairs.iter_mut().find(|(k, _)| *k == key) {
        existing.1 = trimmed.to_string();
    } else {
        pairs.push((key, trimmed.to_string()));
    }
    if pairs.is_empty() {
        dom.remove_attr(node, "style");
    } else {
        let serialized = serialize_inline_style(&pairs);
        dom.set_attr(node, "style", &serialized);
    }
}

/// Collects descendant text content of `node` (equivalent to `Node.textContent`).
pub fn collect_text_content(dom: &DomArena, node: NodeId) -> String {
    match dom.kind(node) {
        NodeKind::Text | NodeKind::Comment => dom.text(node).to_string(),
        NodeKind::Element | NodeKind::Document => {
            let mut out = String::new();
            for desc in dom.descendants(node) {
                if dom.kind(desc) == NodeKind::Text {
                    out.push_str(dom.text(desc));
                }
            }
            out
        }
    }
}

fn is_void_element(tag: &str) -> bool {
    matches!(
        tag,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn push_escaped_html(out: &mut String, s: &str, attr: bool) {
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' if !attr => out.push_str("&lt;"),
            '>' if !attr => out.push_str("&gt;"),
            '"' if attr => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
}

/// Serializes a node and its subtree (`outerHTML`), or its children (`innerHTML`).
pub fn serialize_inner_html(dom: &DomArena, node: NodeId) -> String {
    let mut out = String::new();
    for child in dom.children(node) {
        serialize_node_into(dom, child, &mut out);
    }
    out
}

pub fn serialize_outer_html(dom: &DomArena, node: NodeId) -> String {
    let mut out = String::new();
    serialize_node_into(dom, node, &mut out);
    out
}

fn serialize_node_into(dom: &DomArena, node: NodeId, out: &mut String) {
    match dom.kind(node) {
        NodeKind::Text => push_escaped_html(out, dom.text(node), false),
        NodeKind::Comment => {
            out.push_str("<!--");
            out.push_str(dom.text(node));
            out.push_str("-->");
        }
        NodeKind::Document => {
            for child in dom.children(node) {
                serialize_node_into(dom, child, out);
            }
        }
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
                push_escaped_html(out, val, true);
                out.push('"');
            }
            out.push('>');
            if !is_void_element(tag) {
                for child in dom.children(node) {
                    serialize_node_into(dom, child, out);
                }
                out.push_str("</");
                out.push_str(tag);
                out.push('>');
            }
        }
    }
}

/// Finds the first element with matching `tag` in `dom` (or `None`).
pub fn find_first_tag(dom: &DomArena, root: NodeId, tag: &str) -> Option<NodeId> {
    dom.descendants(root)
        .find(|&desc| dom.kind(desc) == NodeKind::Element && dom.tag_name(desc).eq_ignore_ascii_case(tag))
}

/// Finds an element by `id` attribute under `root`.
pub fn find_element_by_id(dom: &DomArena, root: NodeId, id: &str) -> Option<NodeId> {
    if id.is_empty() {
        return None;
    }
    let id_atom = dom.atoms.lookup(id)?;
    dom.descendants(root)
        .find(|&desc| dom.kind(desc) == NodeKind::Element && dom.id_atom[desc.index()] == id_atom)
}

/// Evaluates basic CSS media queries for `window.matchMedia(query)`.
pub fn eval_match_media(query: &str, viewport_w: f32, _viewport_h: f32) -> bool {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() || q == "all" || q == "screen" {
        return true;
    }
    if q.contains("prefers-color-scheme: dark") {
        return false;
    }
    if q.contains("prefers-color-scheme: light") {
        return true;
    }
    if let Some(px) = extract_media_px(&q, "min-width:") {
        return viewport_w >= px;
    }
    if let Some(px) = extract_media_px(&q, "max-width:") {
        return viewport_w <= px;
    }
    false
}

fn extract_media_px(q: &str, key: &str) -> Option<f32> {
    let idx = q.find(key)?;
    let rest = q[idx + key.len()..].trim_start();
    let end = rest
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(rest.len());
    rest[..end].parse::<f32>().ok()
}

/// Parsed URL parts for `window.location`.
#[derive(Clone, Debug, Default)]
pub struct LocationState {
    pub href: String,
    pub protocol: String,
    pub host: String,
    pub hostname: String,
    pub port: String,
    pub pathname: String,
    pub search: String,
    pub hash: String,
}

impl LocationState {
    pub fn from_url(url: &str) -> Self {
        let mut state = Self {
            href: url.to_string(),
            ..Default::default()
        };
        let (before_hash, hash) = match url.find('#') {
            Some(i) => (&url[..i], &url[i..]),
            None => (url, ""),
        };
        state.hash = hash.to_string();

        let (before_search, search) = match before_hash.find('?') {
            Some(i) => (&before_hash[..i], &before_hash[i..]),
            None => (before_hash, ""),
        };
        state.search = search.to_string();

        if let Some(scheme_end) = before_search.find("://") {
            state.protocol = format!("{}:", &before_search[..scheme_end]);
            let after_scheme = &before_search[scheme_end + 3..];
            let (authority, path) = match after_scheme.find('/') {
                Some(i) => (&after_scheme[..i], &after_scheme[i..]),
                None => (after_scheme, "/"),
            };
            state.host = authority.to_string();
            if let Some((hn, p)) = authority.split_once(':') {
                state.hostname = hn.to_string();
                state.port = p.to_string();
            } else {
                state.hostname = authority.to_string();
            }
            state.pathname = path.to_string();
        } else {
            state.pathname = before_search.to_string();
        }
        state
    }

    pub fn set_hash(&mut self, new_hash: &str) {
        let normalized = if new_hash.is_empty() || new_hash.starts_with('#') {
            new_hash.to_string()
        } else {
            format!("#{new_hash}")
        };
        self.hash = normalized;
        let base = match self.href.find('#') {
            Some(i) => &self.href[..i],
            None => &self.href,
        };
        self.href = format!("{base}{}", self.hash);
    }

    pub fn origin(&self) -> String {
        if self.protocol.is_empty() || self.host.is_empty() {
            "null".to_string()
        } else {
            format!("{}//{}", self.protocol, self.host)
        }
    }
}
