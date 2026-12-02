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

/// Converts a CSSOM style property name to kebab-case, mapping `cssFloat`/`css-float` to `float`
/// and preserving exact casing for `--*` CSS custom properties.
pub fn style_prop_to_kebab(prop: &str) -> String {
    if prop.starts_with("--") {
        return prop.to_string();
    }
    let kebab = camel_to_kebab(prop);
    if kebab == "css-float" {
        "float".to_string()
    } else {
        kebab
    }
}

/// Returns `true` if `kebab_prop` is a recognized CSS property name for `CSSStyleDeclaration`.
pub fn is_known_css_style_prop(kebab_prop: &str) -> bool {
    if kebab_prop.starts_with("--") {
        return kebab_prop.len() > 2;
    }
    matches!(
        kebab_prop,
        "display"
            | "width"
            | "inline-size"
            | "min-width"
            | "min-inline-size"
            | "max-width"
            | "max-inline-size"
            | "height"
            | "block-size"
            | "min-height"
            | "min-block-size"
            | "max-height"
            | "max-block-size"
            | "margin"
            | "margin-top"
            | "margin-right"
            | "margin-bottom"
            | "margin-left"
            | "margin-inline"
            | "margin-inline-start"
            | "margin-inline-end"
            | "margin-block"
            | "margin-block-start"
            | "margin-block-end"
            | "padding"
            | "padding-top"
            | "padding-right"
            | "padding-bottom"
            | "padding-left"
            | "padding-inline"
            | "padding-inline-start"
            | "padding-inline-end"
            | "padding-block"
            | "padding-block-start"
            | "padding-block-end"
            | "border"
            | "border-top"
            | "border-right"
            | "border-bottom"
            | "border-left"
            | "border-block"
            | "border-block-start"
            | "border-block-end"
            | "border-inline"
            | "border-inline-start"
            | "border-inline-end"
            | "border-width"
            | "border-top-width"
            | "border-right-width"
            | "border-bottom-width"
            | "border-left-width"
            | "border-block-start-width"
            | "border-block-end-width"
            | "border-inline-start-width"
            | "border-inline-end-width"
            | "border-style"
            | "border-top-style"
            | "border-right-style"
            | "border-bottom-style"
            | "border-left-style"
            | "border-block-start-style"
            | "border-block-end-style"
            | "border-inline-start-style"
            | "border-inline-end-style"
            | "border-color"
            | "border-top-color"
            | "border-right-color"
            | "border-bottom-color"
            | "border-left-color"
            | "border-radius"
            | "border-top-left-radius"
            | "border-top-right-radius"
            | "border-bottom-right-radius"
            | "border-bottom-left-radius"
            | "border-collapse"
            | "border-spacing"
            | "color"
            | "background"
            | "background-color"
            | "background-image"
            | "background-size"
            | "background-position"
            | "background-repeat"
            | "background-clip"
            | "background-origin"
            | "background-attachment"
            | "font"
            | "font-size"
            | "font-weight"
            | "font-style"
            | "font-family"
            | "font-variant"
            | "line-height"
            | "letter-spacing"
            | "word-spacing"
            | "text-align"
            | "text-decoration"
            | "text-decoration-line"
            | "text-decoration-color"
            | "text-decoration-style"
            | "text-transform"
            | "text-indent"
            | "text-shadow"
            | "text-overflow"
            | "text-underline-offset"
            | "text-wrap"
            | "white-space"
            | "vertical-align"
            | "list-style"
            | "list-style-type"
            | "list-style-position"
            | "list-style-image"
            | "overflow"
            | "overflow-x"
            | "overflow-y"
            | "overflow-wrap"
            | "word-wrap"
            | "word-break"
            | "quotes"
            | "isolation"
            | "mix-blend-mode"
            | "backdrop-filter"
            | "filter"
            | "visibility"
            | "float"
            | "clear"
            | "box-sizing"
            | "box-shadow"
            | "position"
            | "opacity"
            | "z-index"
            | "top"
            | "right"
            | "bottom"
            | "left"
            | "inset"
            | "inset-inline"
            | "inset-inline-start"
            | "inset-inline-end"
            | "inset-block"
            | "inset-block-start"
            | "inset-block-end"
            | "flex"
            | "flex-direction"
            | "flex-wrap"
            | "flex-flow"
            | "flex-grow"
            | "flex-shrink"
            | "flex-basis"
            | "order"
            | "justify-content"
            | "align-items"
            | "align-self"
            | "justify-self"
            | "justify-items"
            | "align-content"
            | "place-items"
            | "place-content"
            | "place-self"
            | "gap"
            | "row-gap"
            | "column-gap"
            | "grid"
            | "grid-gap"
            | "grid-row-gap"
            | "grid-column-gap"
            | "grid-template"
            | "grid-template-columns"
            | "grid-template-rows"
            | "grid-template-areas"
            | "grid-area"
            | "grid-column"
            | "grid-column-start"
            | "grid-column-end"
            | "grid-row"
            | "grid-row-start"
            | "grid-row-end"
            | "grid-auto-flow"
            | "grid-auto-columns"
            | "grid-auto-rows"
            | "outline"
            | "outline-width"
            | "outline-style"
            | "outline-color"
            | "outline-offset"
            | "cursor"
            | "color-scheme"
            | "clip"
            | "clip-path"
            | "mask"
            | "mask-image"
            | "-webkit-mask-image"
            | "transform"
            | "-webkit-transform"
            | "transform-origin"
            | "transition"
            | "transition-property"
            | "transition-duration"
            | "transition-timing-function"
            | "transition-delay"
            | "animation"
            | "animation-name"
            | "animation-duration"
            | "animation-timing-function"
            | "animation-delay"
            | "animation-iteration-count"
            | "animation-direction"
            | "animation-fill-mode"
            | "animation-play-state"
            | "content"
            | "pointer-events"
            | "user-select"
            | "-webkit-user-select"
            | "resize"
            | "table-layout"
            | "empty-cells"
            | "caption-side"
            | "aspect-ratio"
            | "object-fit"
            | "object-position"
            | "fill"
            | "stroke"
            | "stroke-width"
            | "will-change"
            | "contain"
            | "appearance"
            | "-webkit-appearance"
            | "direction"
            | "unicode-bidi"
            | "writing-mode"
            | "scroll-behavior"
            | "accent-color"
            | "caret-color"
            | "tab-size"
    )
}

/// Converts kebab-case (`todo-id`) to camelCase (`todoId`) per HTML DOMStringMap rules
/// (only `'-'` followed by ASCII lowercase `[a-z]` is uppercased).
pub fn kebab_to_camel(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '-' && chars.peek().is_some_and(|c| c.is_ascii_lowercase()) {
            if let Some(next_ch) = chars.next() {
                out.push(next_ch.to_ascii_uppercase());
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Parses a canonical non-negative array/collection index (`"0"`, `"1"`, ...).
pub fn parse_canonical_index(s: &str) -> Option<usize> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let idx = s.parse::<usize>().ok()?;
    if idx.to_string() == s {
        Some(idx)
    } else {
        None
    }
}

/// Splits an optional trailing `!important` priority from a CSS declaration value.
pub fn split_style_important(val: &str) -> (&str, bool) {
    let trimmed = val.trim();
    if let Some(bang_idx) = trimmed.rfind('!') {
        let after = trimmed[bang_idx + 1..].trim();
        if after.eq_ignore_ascii_case("important") {
            return (trimmed[..bang_idx].trim_end(), true);
        }
    }
    (trimmed, false)
}

/// Splits an inline `style` attribute on top-level `;` (respecting quotes and parentheses).
fn split_inline_declarations_top_level(style_attr: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = style_attr.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut quote: u8 = 0;
    let mut paren_depth = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if quote != 0 {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' => quote = b,
            b'(' => paren_depth += 1,
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b';' if paren_depth == 0 => {
                out.push(&style_attr[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if start < style_attr.len() {
        out.push(&style_attr[start..]);
    }
    out
}

/// Parses an inline `style` attribute into `(property, value)` pairs.
pub fn parse_inline_style(style_attr: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    for decl in split_inline_declarations_top_level(style_attr) {
        let decl = decl.trim();
        if decl.is_empty() {
            continue;
        }
        if let Some((k, v)) = decl.split_once(':') {
            let k_trimmed = k.trim();
            let key = if k_trimmed.starts_with("--") {
                k_trimmed.to_string()
            } else {
                k_trimmed.to_ascii_lowercase()
            };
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

/// Gets a single CSS property from an element's inline `style` attribute (without `!important`).
pub fn get_inline_style_prop(dom: &DomArena, node: NodeId, prop: &str) -> String {
    let key = style_prop_to_kebab(prop);
    let Some(raw) = dom.attr_style(node) else {
        return String::new();
    };
    for (k, v) in parse_inline_style(raw) {
        if k == key {
            return split_style_important(&v).0.to_string();
        }
    }
    String::new()
}

/// Gets the priority (`"important"` or `""`) for a CSS property in an element's inline `style` attribute.
pub fn get_inline_style_priority(dom: &DomArena, node: NodeId, prop: &str) -> &'static str {
    let key = style_prop_to_kebab(prop);
    let Some(raw) = dom.attr_style(node) else {
        return "";
    };
    for (k, v) in parse_inline_style(raw) {
        if k == key && split_style_important(&v).1 {
            return "important";
        }
    }
    ""
}

/// Sets or removes a single CSS property on an element's inline `style` attribute.
pub fn set_inline_style_prop(dom: &mut DomArena, node: NodeId, prop: &str, val: &str) {
    let key = style_prop_to_kebab(prop);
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

/// Evaluates CSS media queries for `window.matchMedia(query)` using `css::media`.
pub fn eval_match_media(query: &str, viewport_w: f32, viewport_h: f32) -> bool {
    css::media::media_query_matches(
        query,
        css::Viewport {
            width: viewport_w,
            height: viewport_h,
        },
    )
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
            state.protocol = format!("{}:", before_search[..scheme_end].to_ascii_lowercase());
            let after_scheme = &before_search[scheme_end + 3..];
            let (authority, path) = match after_scheme.find('/') {
                Some(i) => (&after_scheme[..i], &after_scheme[i..]),
                None => (after_scheme, "/"),
            };
            let host_part = match authority.rfind('@') {
                Some(at) => &authority[at + 1..],
                None => authority,
            };
            state.host = host_part.to_string();
            if let Some((hn, p)) = host_part.split_once(':') {
                state.hostname = hn.to_string();
                state.port = p.to_string();
            } else {
                state.hostname = host_part.to_string();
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

    pub fn rebuild_href(&mut self) {
        let origin_part = if !self.protocol.is_empty() && !self.host.is_empty() {
            format!("{}//{}", self.protocol, self.host)
        } else if self.protocol == "file:" {
            "file://".to_string()
        } else if !self.protocol.is_empty() {
            self.protocol.clone()
        } else {
            String::new()
        };
        self.href = format!("{origin_part}{}{}{}", self.pathname, self.search, self.hash);
    }
}

/// Parsed `document.cookie = "..."` assignment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedJsCookie {
    pub name: String,
    pub value: String,
    pub path: String,
    pub expired: bool,
}

/// Computes the default cookie path per RFC 6265 §5.1.4.
pub fn default_cookie_path(req_path: &str) -> String {
    if !req_path.starts_with('/') || req_path == "/" {
        return "/".to_string();
    }
    match req_path.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(idx) => req_path[..idx].to_string(),
    }
}

/// Checks whether a cookie with `cookie_path` matches `req_path` per RFC 6265 §5.1.4.
pub fn cookie_path_matches(req_path: &str, cookie_path: &str) -> bool {
    let req = if req_path.is_empty() { "/" } else { req_path };
    let cpath = if cookie_path.is_empty() { "/" } else { cookie_path };
    if req == cpath {
        return true;
    }
    if req.starts_with(cpath) {
        return cpath.ends_with('/') || req.as_bytes().get(cpath.len()) == Some(&b'/');
    }
    false
}

fn month_from_abbr(s: &str) -> Option<i64> {
    match s.to_ascii_lowercase().as_str() {
        "jan" => Some(1),
        "feb" => Some(2),
        "mar" => Some(3),
        "apr" => Some(4),
        "may" => Some(5),
        "jun" => Some(6),
        "jul" => Some(7),
        "aug" => Some(8),
        "sep" => Some(9),
        "oct" => Some(10),
        "nov" => Some(11),
        "dec" => Some(12),
        _ => None,
    }
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn parse_hms(s: &str) -> Option<(i64, i64, i64)> {
    let mut it = s.split(':');
    let hh = it.next()?.parse::<i64>().ok()?;
    let mm = it.next()?.parse::<i64>().ok()?;
    let ss = it.next()?.parse::<i64>().ok()?;
    if it.next().is_some() || !(0..=23).contains(&hh) || !(0..=59).contains(&mm) || !(0..=60).contains(&ss) {
        return None;
    }
    Some((hh, mm, ss))
}

/// Parses an HTTP-date (RFC 1123, RFC 850, or ANSI C asctime) into Unix epoch seconds.
pub fn parse_http_date_epoch(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    let without_wd = match trimmed.split_once(',') {
        Some((_, rest)) => rest.trim(),
        None => trimmed,
    };
    let parts: Vec<&str> = without_wd.split_whitespace().collect();
    let (day, month, year, hms) = if parts.len() >= 4 && parts[0].bytes().all(|b| b.is_ascii_digit()) {
        // RFC 1123: 01 Jan 1970 00:00:00 GMT
        let d = parts[0].parse::<i64>().ok()?;
        let m = month_from_abbr(parts[1])?;
        let y = parts[2].parse::<i64>().ok()?;
        let t = parse_hms(parts[3])?;
        (d, m, y, t)
    } else if parts.len() >= 2 && parts[0].contains('-') {
        // RFC 850: 01-Jan-70 00:00:00 GMT
        let mut dmy = parts[0].split('-');
        let d = dmy.next()?.parse::<i64>().ok()?;
        let m = month_from_abbr(dmy.next()?)?;
        let ys = dmy.next()?;
        let mut y = ys.parse::<i64>().ok()?;
        if ys.len() <= 2 {
            y += if y <= 69 { 2000 } else { 1900 };
        }
        let t = parse_hms(parts[1])?;
        (d, m, y, t)
    } else if parts.len() == 5 {
        // asctime: Thu Jan  1 00:00:00 1970
        let m = month_from_abbr(parts[1])?;
        let d = parts[2].parse::<i64>().ok()?;
        let t = parse_hms(parts[3])?;
        let y = parts[4].parse::<i64>().ok()?;
        (d, m, y, t)
    } else {
        return None;
    };

    if !(1..=31).contains(&day) || year < 1601 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hms.0 * 3600 + hms.1 * 60 + hms.2)
}

/// Parses a `document.cookie = "..."` string into a cookie record + expiration flag.
pub fn parse_js_cookie(
    raw: &str,
    req_path: &str,
    current_host: &str,
    now_epoch: i64,
) -> Option<ParsedJsCookie> {
    let mut parts = raw.split(';');
    let first = parts.next()?.trim();
    let (raw_name, raw_val) = first.split_once('=')?;
    let name = raw_name.trim().to_string();
    if name.is_empty() {
        return None;
    }
    let value = raw_val.trim().to_string();
    let mut path = default_cookie_path(req_path);
    let mut has_max_age = false;
    let mut max_age_expired = false;
    let mut expires_expired = false;
    let host_lower = current_host.to_ascii_lowercase();

    for attr in parts {
        let attr = attr.trim();
        if attr.is_empty() {
            continue;
        }
        let Some((ak, av)) = attr.split_once('=') else {
            if attr.eq_ignore_ascii_case("httponly") {
                return None;
            }
            continue;
        };
        let ak = ak.trim();
        let av = av.trim();
        if ak.eq_ignore_ascii_case("httponly") {
            return None;
        } else if ak.eq_ignore_ascii_case("path") {
            if av.starts_with('/') {
                path = av.to_string();
            }
        } else if ak.eq_ignore_ascii_case("domain") {
            let d = av.trim_start_matches('.').to_ascii_lowercase();
            if d.is_empty() || host_lower.is_empty() {
                return None;
            }
            let valid = host_lower == d
                || (host_lower.len() > d.len()
                    && host_lower.ends_with(&d)
                    && host_lower.as_bytes()[host_lower.len() - d.len() - 1] == b'.');
            if !valid {
                return None;
            }
        } else if ak.eq_ignore_ascii_case("max-age") {
            if let Ok(secs) = av.parse::<i64>() {
                has_max_age = true;
                max_age_expired = secs <= 0;
            }
        } else if ak.eq_ignore_ascii_case("expires")
            && let Some(exp_epoch) = parse_http_date_epoch(av)
        {
            expires_expired = exp_epoch <= now_epoch;
        }
    }

    let expired = if has_max_age {
        max_age_expired
    } else {
        expires_expired
    };
    Some(ParsedJsCookie {
        name,
        value,
        path,
        expired,
    })
}
