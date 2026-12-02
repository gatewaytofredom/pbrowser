//! CSS compatibility auditor backed by `css::properties::expand_declaration` and
//! `css::parser::parse_complex_selector` so telemetry never drifts from `pbrowser`'s real engine.

use std::collections::BTreeMap;

use css::parser::{ComplexSelector, PseudoClass, parse_complex_selector};
use css::properties::{PropertyValue, expand_declaration};

/// CSS compatibility telemetry extracted from stylesheets + inline `style="..."` attributes.
#[derive(Clone, Debug, Default)]
pub struct CssAudit {
    pub stylesheet_count: usize,
    pub total_css_bytes: usize,
    pub total_rules: usize,
    pub total_declarations: usize,
    pub supported_declarations: usize,
    pub unsupported_declarations: usize,
    pub total_selectors: usize,
    pub unsupported_selectors: usize,
    /// Counts of missing/unimplemented CSS features keyed by canonical feature ID (e.g. `css:prop:gap`).
    pub feature_hits: BTreeMap<String, usize>,
}

/// Audits all page stylesheets (`css_sources`) plus inline `style="..."` attribute strings.
pub fn audit_css(css_sources: &[&str], inline_style_attrs: &[String]) -> CssAudit {
    let mut out = CssAudit {
        stylesheet_count: css_sources.len(),
        ..Default::default()
    };
    let mut scratch: Vec<PropertyValue> = Vec::with_capacity(8);

    for &src in css_sources {
        out.total_css_bytes += src.len();
        let cleaned = strip_css_comments(src);
        scan_stylesheet(&cleaned, &mut out, &mut scratch);
    }

    for inline in inline_style_attrs {
        out.total_css_bytes += inline.len();
        let cleaned = strip_css_comments(inline);
        scan_declarations(&cleaned, &mut out, &mut scratch);
    }

    out
}

/// Strips `/* ... */` comments while preserving string literals.
fn strip_css_comments(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' || b == b'\'' {
            let quote = b;
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push_str(&input[start..i]);
        } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            if i + 1 < bytes.len() {
                i += 2;
            } else {
                i = bytes.len();
            }
            out.push(' ');
        } else {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Recursively scans top-level rules and nested `@`-rule blocks.
fn scan_stylesheet(src: &str, out: &mut CssAudit, scratch: &mut Vec<PropertyValue>) {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        // Skip whitespace and stray semicolons
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b';') {
            i += 1;
        }
        if i >= len {
            break;
        }

        if bytes[i] == b'@' {
            // Parse at-rule name
            let name_start = i + 1;
            let mut j = name_start;
            while j < len && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'-' || bytes[j] == b'_') {
                j += 1;
            }
            let at_name = src[name_start..j].to_ascii_lowercase();
            let at_key = normalize_at_rule(&at_name);

            // Find either `;` or `{`
            let mut k = j;
            while k < len && bytes[k] != b';' && bytes[k] != b'{' {
                k = advance_past_string(bytes, k);
                if k < len && bytes[k] != b';' && bytes[k] != b'{' {
                    k += 1;
                }
            }

            if k >= len {
                break;
            }

            if bytes[k] == b';' {
                if let Some(key) = at_key {
                    *out.feature_hits.entry(key.to_string()).or_insert(0) += 1;
                }
                i = k + 1;
            } else {
                // Find matching `}`
                let block_start = k + 1;
                let block_end = find_matching_brace(bytes, k);
                if let Some(key) = at_key {
                    *out.feature_hits.entry(key.to_string()).or_insert(0) += 1;
                }
                let inner = &src[block_start..block_end];
                // Recurse into conditional grouping at-rules so we still see all rules inside `@media`, `@supports`, `@layer`, `@container`
                if matches!(
                    at_name.as_str(),
                    "media" | "supports" | "layer" | "container" | "document" | "scope"
                ) {
                    scan_stylesheet(inner, out, scratch);
                }
                i = (block_end + 1).min(len);
            }
            continue;
        }

        // Regular style rule: header up to `{`, body up to matching `}`
        let header_start = i;
        let mut k = i;
        while k < len && bytes[k] != b'{' {
            k = advance_past_string(bytes, k);
            if k < len && bytes[k] != b'{' {
                k += 1;
            }
        }
        if k >= len {
            break;
        }

        let header = src[header_start..k].trim();
        let block_start = k + 1;
        let block_end = find_matching_brace(bytes, k);
        let body = &src[block_start..block_end];

        if !header.is_empty() {
            out.total_rules += 1;
            audit_selector_list(header, out);
        }
        scan_declarations(body, out, scratch);

        i = (block_end + 1).min(len);
    }
}

fn normalize_at_rule(name: &str) -> Option<&'static str> {
    match name {
        "media" | "supports" | "layer" | "charset" | "namespace" | "import" => None,
        "keyframes" | "-webkit-keyframes" | "-moz-keyframes" => Some("css:at:@keyframes"),
        "font-face" => Some("css:at:@font-face"),
        "container" => Some("css:at:@container"),
        "property" => Some("css:at:@property"),
        "page" => Some("css:at:@page"),
        _ => Some("css:at:@other"),
    }
}

fn pseudo_list_has_unsupported(pseudos: &[PseudoClass]) -> bool {
    pseudos.iter().any(|p| match p {
        PseudoClass::Unsupported => true,
        PseudoClass::Not(list) | PseudoClass::Is(list) | PseudoClass::Where(list) => {
            list.iter().any(selector_has_unsupported_pseudo)
        }
        PseudoClass::Has(list) => list.iter().any(|(_, s)| selector_has_unsupported_pseudo(s)),
        _ => false,
    })
}

fn selector_has_unsupported_pseudo(sel: &ComplexSelector) -> bool {
    sel.parts
        .iter()
        .any(|part| pseudo_list_has_unsupported(&part.pseudos))
}

fn audit_selector_list(header: &str, out: &mut CssAudit) {
    for raw_sel in split_top_level(header, b',') {
        let sel = raw_sel.trim();
        if sel.is_empty() {
            continue;
        }
        out.total_selectors += 1;

        let lower = sel.to_ascii_lowercase();
        let mut classified = false;

        if lower.contains("::placeholder") {
            *out.feature_hits
                .entry("css:sel:::placeholder".to_string())
                .or_insert(0) += 1;
            classified = true;
        }
        if lower.contains("::selection") {
            *out.feature_hits
                .entry("css:sel:::selection".to_string())
                .or_insert(0) += 1;
            classified = true;
        }

        // Ground-truth check against `pbrowser`'s own selector parser
        let parsed = parse_complex_selector(sel);
        if parsed.as_ref().is_none_or(selector_has_unsupported_pseudo) {
            out.unsupported_selectors += 1;
            if !classified {
                if sel.contains('~') {
                    *out.feature_hits
                        .entry("css:sel:combinator-~".to_string())
                        .or_insert(0) += 1;
                } else if sel.contains('+') {
                    *out.feature_hits
                        .entry("css:sel:combinator-+".to_string())
                        .or_insert(0) += 1;
                } else if sel.contains('[') {
                    *out.feature_hits
                        .entry("css:sel:attr-[...]".to_string())
                        .or_insert(0) += 1;
                } else {
                    *out.feature_hits
                        .entry("css:sel:other-unsupported".to_string())
                        .or_insert(0) += 1;
                }
            }
        }
    }
}

fn scan_declarations(block: &str, out: &mut CssAudit, scratch: &mut Vec<PropertyValue>) {
    for raw_decl in split_top_level(block, b';') {
        let decl = raw_decl.trim();
        if decl.is_empty() {
            continue;
        }
        let Some((raw_name, raw_val)) = decl.split_once(':') else {
            continue;
        };
        let name = raw_name.trim().to_ascii_lowercase();
        let val_no_imp = raw_val
            .trim()
            .strip_suffix("!important")
            .or_else(|| raw_val.trim().strip_suffix("!IMPORTANT"))
            .unwrap_or(raw_val.trim())
            .trim();

        if name.is_empty() || val_no_imp.is_empty() {
            continue;
        }
        out.total_declarations += 1;

        // Custom properties (`--foo: ...`) are supported in Wave 1
        if name.starts_with("--") && name.len() > 2 {
            out.supported_declarations += 1;
            continue;
        }

        let val_lower = val_no_imp.to_ascii_lowercase();

        // Detect CSS value functions
        let uses_var = val_lower.contains("var(");
        let uses_calc = val_lower.contains("calc(")
            || val_lower.contains("min(")
            || val_lower.contains("max(")
            || val_lower.contains("clamp(");
        if val_lower.contains("conic-gradient(") {
            *out.feature_hits
                .entry("css:val:conic-gradient()".to_string())
                .or_insert(0) += 1;
        }

        // Check against `pbrowser`'s real declaration expander!
        scratch.clear();
        expand_declaration(&name, val_no_imp, scratch);

        if !scratch.is_empty() {
            // `display: flow-root` currently maps to `Display::Block` in stylesheets without establishing a BFC.
            if name == "display" && val_lower == "flow-root" {
                *out.feature_hits
                    .entry("css:display:flow-root".to_string())
                    .or_insert(0) += 1;
                out.unsupported_declarations += 1;
                continue;
            }
            // These 5 properties parse in `expand_declaration` but are cascade/paint no-ops.
            if matches!(
                name.as_str(),
                "quotes" | "text-underline-offset" | "isolation" | "mix-blend-mode" | "backdrop-filter"
            ) {
                *out.feature_hits
                    .entry(group_css_property(&name))
                    .or_insert(0) += 1;
                out.unsupported_declarations += 1;
                continue;
            }
            out.supported_declarations += 1;
        } else if (uses_var || uses_calc) && is_supported_property_name(&name) {
            // `var()` values (and math expressions using `var()`) are resolved during cascade
            // before `expand_declaration`, so a supported property using `var()` / `calc()` is supported.
            out.supported_declarations += 1;
        } else {
            out.unsupported_declarations += 1;

            // Classify unsupported declaration cleanly
            if name == "display" {
                match val_lower.as_str() {
                    "grid" | "inline-grid" => {
                        *out.feature_hits.entry("css:display:grid".to_string()).or_insert(0) += 1;
                    }
                    other => {
                        let first_tok = other.split_ascii_whitespace().next().unwrap_or(other);
                        *out.feature_hits
                            .entry(format!("css:display:{first_tok}"))
                            .or_insert(0) += 1;
                    }
                }
            } else if name == "position" {
                let first_tok = val_lower.split_ascii_whitespace().next().unwrap_or(&val_lower);
                *out.feature_hits
                    .entry(format!("css:position:{first_tok}"))
                    .or_insert(0) += 1;
            } else {
                // Group vendor-prefixed properties so they don't flood the top rankings
                let key = if name.starts_with("-webkit-")
                    || name.starts_with("-moz-")
                    || name.starts_with("-ms-")
                    || name.starts_with("-o-")
                {
                    "css:prop:vendor-prefixed".to_string()
                } else {
                    group_css_property(&name)
                };
                *out.feature_hits.entry(key).or_insert(0) += 1;
            }
        }
    }
}

/// Returns `true` if `name` is a CSS property supported by `pbrowser` (including Wave 1
/// logical box properties, flexbox, box-alignment, inset offsets, and `clip`).
fn is_supported_property_name(name: &str) -> bool {
    matches!(
        name,
        "display"
            | "width"
            | "min-width"
            | "max-width"
            | "height"
            | "min-height"
            | "max-height"
            | "inline-size"
            | "min-inline-size"
            | "max-inline-size"
            | "block-size"
            | "min-block-size"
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
            | "border-block-color"
            | "border-block-start-color"
            | "border-block-end-color"
            | "border-inline-color"
            | "border-inline-start-color"
            | "border-inline-end-color"
            | "border-radius"
            | "color"
            | "background-color"
            | "background"
            | "background-image"
            | "background-size"
            | "background-position"
            | "background-repeat"
            | "font"
            | "font-size"
            | "font-weight"
            | "font-style"
            | "font-family"
            | "line-height"
            | "text-align"
            | "text-decoration"
            | "text-decoration-line"
            | "text-overflow"
            | "overflow-wrap"
            | "word-wrap"
            | "word-break"
            | "white-space"
            | "text-transform"
            | "text-indent"
            | "letter-spacing"
            | "vertical-align"
            | "list-style"
            | "list-style-type"
            | "border-collapse"
            | "border-spacing"
            | "overflow"
            | "overflow-x"
            | "overflow-y"
            | "visibility"
            | "float"
            | "clear"
            | "content"
            | "box-sizing"
            | "position"
            | "z-index"
            | "opacity"
            | "flex"
            | "flex-direction"
            | "flex-wrap"
            | "flex-flow"
            | "flex-grow"
            | "flex-shrink"
            | "flex-basis"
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
            | "grid-gap"
            | "grid-row-gap"
            | "grid-column-gap"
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
            | "outline"
            | "outline-width"
            | "outline-style"
            | "outline-color"
            | "outline-offset"
            | "cursor"
            | "color-scheme"
            | "transform"
            | "-webkit-transform"
            | "clip"
            | "clip-path"
            | "mask-image"
            | "-webkit-mask-image"
    )
}

/// Groups closely related CSS properties into actionable engineering work items.
fn group_css_property(name: &str) -> String {
    match name {
        "flex" | "flex-direction" | "flex-wrap" | "flex-flow" | "flex-grow" | "flex-shrink"
        | "flex-basis" | "order" => "css:prop:flex-*".to_string(),
        "justify-content" | "align-items" | "align-self" | "align-content" | "place-items"
        | "place-content" | "justify-items" | "justify-self" => {
            "css:prop:box-alignment".to_string()
        }
        "gap" | "row-gap" | "column-gap" | "grid-gap" => "css:prop:gap".to_string(),
        "grid" | "grid-template" | "grid-template-columns" | "grid-template-rows"
        | "grid-template-areas" | "grid-column" | "grid-row" | "grid-area" | "grid-auto-flow"
        | "grid-auto-columns" | "grid-auto-rows" => "css:prop:grid-*".to_string(),
        "top" | "right" | "bottom" | "left" | "inset" | "inset-block" | "inset-inline" => {
            "css:prop:inset-offsets(top/right/bottom/left)".to_string()
        }
        "margin-inline" | "margin-inline-start" | "margin-inline-end" | "margin-block"
        | "margin-block-start" | "margin-block-end" | "padding-inline"
        | "padding-inline-start" | "padding-inline-end" | "padding-block"
        | "padding-block-start" | "padding-block-end" | "inline-size" | "block-size" => {
            "css:prop:logical-box-props".to_string()
        }
        "background-image" | "background-position" | "background-size" | "background-repeat"
        | "background-clip" | "background-origin" | "background-attachment" => {
            "css:prop:background-image/pos/size".to_string()
        }
        "transition" | "transition-property" | "transition-duration"
        | "transition-timing-function" | "transition-delay" => "css:prop:transition".to_string(),
        "animation" | "animation-name" | "animation-duration" | "animation-timing-function"
        | "animation-iteration-count" | "animation-fill-mode" => "css:prop:animation".to_string(),
        "transform" | "transform-origin" | "translate" | "rotate" | "scale" => {
            "css:prop:transform".to_string()
        }
        "overflow-x" | "overflow-y" => "css:prop:overflow-x/y".to_string(),
        "outline" | "outline-offset" | "outline-color" | "outline-width" | "outline-style" => {
            "css:prop:outline".to_string()
        }
        "clip" | "clip-path" => "css:prop:clip/clip-path".to_string(),
        other => format!("css:prop:{other}"),
    }
}

fn advance_past_string(bytes: &[u8], i: usize) -> usize {
    if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
        let quote = bytes[i];
        let mut j = i + 1;
        while j < bytes.len() {
            if bytes[j] == b'\\' && j + 1 < bytes.len() {
                j += 2;
                continue;
            }
            if bytes[j] == quote {
                return j + 1;
            }
            j += 1;
        }
        return bytes.len();
    }
    i
}

fn find_matching_brace(bytes: &[u8], open_pos: usize) -> usize {
    let mut depth = 0usize;
    let mut i = open_pos;
    while i < bytes.len() {
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            i = advance_past_string(bytes, i);
            continue;
        }
        if bytes[i] == b'{' {
            depth += 1;
        } else if bytes[i] == b'}' {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return i;
            }
        }
        i += 1;
    }
    bytes.len()
}

/// Splits `s` by `delim` at parenthesis/bracket/string nesting depth 0.
fn split_top_level(s: &str, delim: u8) -> Vec<&str> {
    let bytes = s.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' || b == b'\'' {
            i = advance_past_string(bytes, i);
            continue;
        }
        match b {
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            x if x == delim && paren == 0 && bracket == 0 => {
                parts.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if start <= bytes.len() {
        parts.push(&s[start..]);
    }
    parts
}
