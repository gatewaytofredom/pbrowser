//! CSS 1 + practical CSS 2.1 tokenizer, stylesheet parser, inline declaration parser,
//! selector parser, and `@media` screen/all filtering with graceful error recovery.

use crate::media::media_query_matches;
use crate::properties::{PropertyValue, expand_declaration};
use crate::style::Viewport;

/// A parsed CSS stylesheet.
#[derive(Clone, Debug, Default)]
pub struct Stylesheet {
    pub rules: Vec<StyleRule>,
}

/// A single CSS style rule (`selectors { declarations }`).
#[derive(Clone, Debug)]
pub struct StyleRule {
    pub selectors: Vec<ComplexSelector>,
    pub declarations: Vec<Declaration>,
}

/// A raw CSS declaration (`name: value [!important]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Declaration {
    pub name: String,
    pub value: String,
    pub important: bool,
}

/// Combinator between compound selectors in a `ComplexSelector`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Combinator {
    /// `A B`
    Descendant,
    /// `A > B`
    Child,
    /// `A + B`
    AdjacentSibling,
    /// `A ~ B`
    GeneralSibling,
}

/// Attribute selector operator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttrOp {
    /// `[attr]`
    Exists,
    /// `[attr=val]`
    Exact(String),
    /// `[attr~=val]`
    Includes(String),
    /// `[attr|=val]`
    DashMatch(String),
    /// `[attr^=val]`
    Prefix(String),
    /// `[attr$=val]`
    Suffix(String),
    /// `[attr*=val]`
    Substring(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttrSelector {
    pub name: String,
    pub op: AttrOp,
    pub case_insensitive: bool,
}

/// Supported CSS pseudo-classes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PseudoClass {
    Link,
    AnyLink,
    Visited,
    Hover,
    Active,
    Focus,
    FocusWithin,
    FocusVisible,
    FirstChild,
    LastChild,
    OnlyChild,
    FirstOfType,
    LastOfType,
    OnlyOfType,
    Root,
    Empty,
    Checked,
    Disabled,
    Enabled,
    /// `:nth-child(An+B)` (1-based element index `i` matches if `(i - b) == a * k` for integer `k >= 0`).
    NthChild(i32, i32),
    /// `:nth-last-child(An+B)`
    NthLastChild(i32, i32),
    /// `:nth-of-type(An+B)`
    NthOfType(i32, i32),
    /// `:nth-last-of-type(An+B)`
    NthLastOfType(i32, i32),
    Not(Vec<ComplexSelector>),
    Is(Vec<ComplexSelector>),
    Where(Vec<ComplexSelector>),
    Has(Vec<(Option<Combinator>, ComplexSelector)>),
    LocalLink,
    Open,
    Closed,
    PlaceholderShown,
    ReadOnly,
    ReadWrite,
    Lang(Vec<String>),
    /// Unsupported pseudo-class or pseudo-element (e.g. `::before`)
    /// which should never match an element.
    Unsupported,
}

/// Supported CSS pseudo-elements (`::before` / `::after`, including legacy `:before` / `:after`,
/// and `::first-letter` / `:first-letter`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum PseudoElement {
    Before,
    After,
    FirstLetter,
}

/// A single compound selector (e.g. `a.btn.primary#main[href]:first-child`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompoundSelector {
    /// Lowercase tag name, or `None` for universal / omitted tag.
    pub tag: Option<String>,
    /// Explicit `*` was present (informational; zero specificity).
    pub universal: bool,
    /// IDs (`#foo`), case-sensitive.
    pub ids: Vec<String>,
    /// Classes (`.bar`), case-sensitive.
    pub classes: Vec<String>,
    /// Attribute selectors (`[type="submit"]`, `[href]`).
    pub attrs: Vec<AttrSelector>,
    /// Pseudo-classes (`:link`, `:hover`, `:first-child`, etc.).
    pub pseudos: Vec<PseudoClass>,
    /// Optional trailing pseudo-element (`::before` / `::after`).
    pub pseudo_element: Option<PseudoElement>,
}

/// A complex selector represented as a sequence of compound selectors joined by combinators.
///
/// Stored left-to-right: `parts[0]` is leftmost, `parts.last()` is the subject (rightmost).
/// `combinators[i]` connects `parts[i]` to `parts[i + 1]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComplexSelector {
    pub parts: Vec<CompoundSelector>,
    pub combinators: Vec<Combinator>,
    pub specificity: Specificity,
    pub pseudo_element: Option<PseudoElement>,
}

/// CSS selector specificity `(inline, id, class_attr_pseudo, tag)`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Specificity {
    pub inline: u8,
    pub id: u16,
    pub class_attr_pseudo: u16,
    pub tag: u16,
}

impl Specificity {
    pub const ZERO: Specificity = Specificity {
        inline: 0,
        id: 0,
        class_attr_pseudo: 0,
        tag: 0,
    };

    pub const INLINE: Specificity = Specificity {
        inline: 1,
        id: 0,
        class_attr_pseudo: 0,
        tag: 0,
    };
}

/// Advances past a backslash escape at `bytes[i] == b'\\'`, preserving UTF-8 char boundaries.
#[inline]
fn advance_escaped(input: &str, i: usize) -> usize {
    let bytes = input.as_bytes();
    if i + 1 < bytes.len() {
        if bytes[i + 1] < 128 {
            i + 2
        } else {
            let ch_len = input[i + 1..].chars().next().map_or(1, char::len_utf8);
            i + 1 + ch_len
        }
    } else {
        i + 1
    }
}

/// Strips `/* ... */` comments from CSS input while preserving quoted strings.
fn strip_comments(input: &str) -> String {
    let bytes = input.as_bytes();
    let n = bytes.len();
    let mut out = String::with_capacity(n);
    let mut i = 0;
    let mut in_quote: u8 = 0;

    while i < n {
        let b = bytes[i];
        if in_quote != 0 {
            if b == b'\\' && i + 1 < n {
                out.push('\\');
                i += 1;
                let ch = input[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            } else if b == in_quote {
                out.push(b as char);
                in_quote = 0;
                i += 1;
            } else if b < 128 {
                out.push(b as char);
                i += 1;
            } else {
                let ch = input[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
            continue;
        }
        if b == b'\\' && i + 1 < n {
            out.push('\\');
            i += 1;
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if b == b'"' || b == b'\'' {
            in_quote = b;
            out.push(b as char);
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < n && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(n);
            out.push(' ');
            continue;
        }
        // Preserve multi-byte UTF-8 characters safely
        if b < 128 {
            out.push(b as char);
            i += 1;
        } else {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Parses a CSS stylesheet using the given `Viewport` for `@media` filtering.
pub fn parse_stylesheet(css: &str, viewport: Viewport) -> Stylesheet {
    let clean = strip_comments(css);
    let mut rules = Vec::new();
    KEYFRAMES_SC.with(|k| k.borrow_mut().clear());
    parse_rule_list(&clean, viewport, &mut rules);
    // An element running a CSS animation whose `@keyframes` animate a property that creates a
    // stacking context (opacity, transform, filter, ...) creates one itself, including during the
    // animation's delay phase (CSS Transforms 2 / Compositing 1). Expose that as the internal
    // `-pb-animation-sc` declaration so the cascade can mark the box.
    let sc_names = KEYFRAMES_SC.with(|k| std::mem::take(&mut *k.borrow_mut()));
    if !sc_names.is_empty() {
        for rule in &mut rules {
            let hit = rule.declarations.iter().any(|d| {
                (d.name == "animation-name" || d.name == "animation")
                    && d.value
                        .split(|c: char| c.is_whitespace() || c == ',')
                        .any(|t| sc_names.contains(t))
            });
            if hit {
                rule.declarations.push(Declaration {
                    name: "-pb-animation-sc".to_string(),
                    value: "1".to_string(),
                    important: false,
                });
            }
        }
    }
    Stylesheet { rules }
}

thread_local! {
    /// Names of `@keyframes` blocks (current parse) that animate a stacking-context property.
    static KEYFRAMES_SC: std::cell::RefCell<std::collections::HashSet<String>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
}

fn keyframes_animate_stacking_property(block: &str) -> bool {
    block
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .any(|t| {
            matches!(
                t.to_ascii_lowercase().as_str(),
                "opacity" | "transform" | "scale" | "rotate" | "translate" | "filter"
                    | "backdrop-filter" | "perspective" | "clip-path" | "mask" | "mask-image"
            )
        })
}

/// Extracts active `@import` URLs from a CSS stylesheet, filtering any trailing `@media`
/// condition against `viewport`.
pub fn extract_stylesheet_imports(css: &str, viewport: Viewport) -> Vec<String> {
    let clean = strip_comments(css);
    let bytes = clean.as_bytes();
    let n = bytes.len();
    let mut i = 0;
    let mut imports = Vec::new();

    while i < n {
        skip_ws_and_cdo(bytes, &mut i);
        if i >= n {
            break;
        }
        if bytes[i] != b'@' {
            // Per CSS spec, `@import` rules must precede all regular style rules.
            break;
        }
        i += 1;
        let name_start = i;
        while i < n && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-' || bytes[i] == b'_') {
            i += 1;
        }
        let name = clean[name_start..i].to_ascii_lowercase();
        let prelude_start = i;
        let mut in_quote: u8 = 0;
        let mut ended_with_semi = false;
        while i < n {
            let b = bytes[i];
            if in_quote != 0 {
                if b == b'\\' {
                    i = advance_escaped(&clean, i);
                    continue;
                }
                if b == in_quote {
                    in_quote = 0;
                }
                i += 1;
                continue;
            }
            if b == b'\\' {
                i = advance_escaped(&clean, i);
                continue;
            }
            match b {
                b'"' | b'\'' => in_quote = b,
                b';' => {
                    ended_with_semi = true;
                    break;
                }
                b'{' => break,
                _ => {}
            }
            i += 1;
        }
        let prelude = clean[prelude_start..i].trim();
        if i < n && bytes[i] == b'{' {
            let _ = consume_braced_block(&clean, &mut i);
            // Non-import block at-rule (`@media`, etc.) stops leading `@import` section.
            if name != "charset" && name != "layer" {
                break;
            }
            continue;
        }
        if ended_with_semi && i < n {
            i += 1;
        }
        if name == "import"
            && let Some((url, media_cond)) = parse_import_prelude(prelude)
            && (media_cond.is_empty() || media_query_matches(media_cond, viewport))
        {
            imports.push(url);
        } else if name != "charset" && name != "layer" && name != "import" {
            break;
        }
    }
    imports
}

fn parse_import_prelude(prelude: &str) -> Option<(String, &str)> {
    let s = prelude.trim();
    if s.is_empty() {
        return None;
    }
    let (url, rest) = if s.starts_with('"') || s.starts_with('\'') {
        let q = s.as_bytes()[0] as char;
        let end = s[1..].find(q)?;
        (s[1..1 + end].trim().to_string(), s[2 + end..].trim())
    } else if s.len() >= 4 && s[..4].eq_ignore_ascii_case("url(") {
        let after_url = s[4..].trim_start();
        if after_url.starts_with('"') || after_url.starts_with('\'') {
            let q = after_url.as_bytes()[0] as char;
            let end = after_url[1..].find(q)?;
            let url_str = after_url[1..1 + end].trim().to_string();
            let after_q = after_url[2 + end..].trim_start();
            let close = after_q.find(')')?;
            (url_str, after_q[close + 1..].trim())
        } else {
            let close = after_url.find(')')?;
            (
                after_url[..close].trim().to_string(),
                after_url[close + 1..].trim(),
            )
        }
    } else {
        return None;
    };
    if url.is_empty() {
        return None;
    }
    // Strip optional `layer(...)` / `layer` / `supports(...)` tokens before media query
    let mut media = rest;
    loop {
        let trimmed = media.trim_start();
        if trimmed.len() >= 5
            && trimmed[..5].eq_ignore_ascii_case("layer")
            && (trimmed.len() == 5
                || trimmed.as_bytes()[5].is_ascii_whitespace()
                || trimmed.as_bytes()[5] == b'(')
        {
            let after = &trimmed[5..];
            if let Some(after_paren) = after.strip_prefix('(') {
                let close = after_paren.find(')')?;
                media = after_paren[close + 1..].trim_start();
            } else {
                media = after.trim_start();
            }
            continue;
        }
        break;
    }
    Some((url, media.trim()))
}

/// Parses inline `style="..."` attribute declarations.
pub fn parse_inline_declarations(input: &str) -> Vec<Declaration> {
    let clean = strip_comments(input);
    parse_declarations(&clean)
}

fn parse_rule_list(input: &str, viewport: Viewport, out: &mut Vec<StyleRule>) {
    let bytes = input.as_bytes();
    let n = bytes.len();
    let mut i = 0;

    while i < n {
        skip_ws_and_cdo(bytes, &mut i);
        if i >= n {
            break;
        }
        if bytes[i] == b'@' {
            parse_at_rule(input, &mut i, viewport, out);
            continue;
        }
        // Read selector prelude up to '{' (or ';' / '}' on malformed input)
        let prelude_start = i;
        let mut in_quote: u8 = 0;
        let mut paren_depth: i32 = 0;
        let mut bracket_depth: i32 = 0;
        while i < n {
            let b = bytes[i];
            if in_quote != 0 {
                if b == b'\\' {
                    i = advance_escaped(input, i);
                    continue;
                }
                if b == in_quote {
                    in_quote = 0;
                }
                i += 1;
                continue;
            }
            if b == b'\\' {
                i = advance_escaped(input, i);
                continue;
            }
            match b {
                b'"' | b'\'' => in_quote = b,
                b'(' => paren_depth += 1,
                b')' => paren_depth = (paren_depth - 1).max(0),
                b'[' => bracket_depth += 1,
                b']' => bracket_depth = (bracket_depth - 1).max(0),
                b'{' | b';' | b'}' if paren_depth == 0 && bracket_depth == 0 => break,
                _ => {}
            }
            i += 1;
        }
        if i >= n {
            break;
        }
        if bytes[i] != b'{' {
            // Malformed prelude without block: skip separator and recover.
            i += 1;
            continue;
        }
        let prelude = input[prelude_start..i].trim();
        let block = consume_braced_block(input, &mut i);
        if prelude.is_empty() {
            continue;
        }
        let selectors = parse_selector_list(prelude);
        if selectors.is_empty() {
            continue;
        }
        let (decls_text, nested_rules) = split_declarations_and_nested(block);
        let declarations = parse_declarations(&decls_text);
        if !declarations.is_empty() {
            out.push(StyleRule {
                selectors,
                declarations,
            });
        }
        if !nested_rules.is_empty() {
            let mut desugared = String::new();
            for (n_sel, n_body) in nested_rules {
                let expanded_sel = desugar_nested_selector(prelude, &n_sel);
                desugared.push_str(&expanded_sel);
                desugared.push('{');
                desugared.push_str(&n_body);
                desugared.push('}');
            }
            parse_rule_list(&desugared, viewport, out);
        }
    }
}

fn split_declarations_and_nested(block: &str) -> (String, Vec<(String, String)>) {
    if !block.contains('{') {
        return (block.to_string(), Vec::new());
    }
    let bytes = block.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    let mut decls = String::new();
    let mut nested = Vec::new();
    let mut stmt_start = 0usize;
    let mut in_quote: u8 = 0;
    let mut paren_depth: i32 = 0;
    let mut bracket_depth: i32 = 0;

    while i < n {
        let b = bytes[i];
        if in_quote != 0 {
            if b == b'\\' {
                i = advance_escaped(block, i);
                continue;
            }
            if b == in_quote {
                in_quote = 0;
            }
            i += 1;
            continue;
        }
        if b == b'\\' {
            i = advance_escaped(block, i);
            continue;
        }
        match b {
            b'"' | b'\'' => in_quote = b,
            b'(' => paren_depth += 1,
            b')' => paren_depth = (paren_depth - 1).max(0),
            b'[' => bracket_depth += 1,
            b']' => bracket_depth = (bracket_depth - 1).max(0),
            b';' if paren_depth == 0 && bracket_depth == 0 => {
                decls.push_str(&block[stmt_start..=i]);
                stmt_start = i + 1;
            }
            b'{' if paren_depth == 0 && bracket_depth == 0 => {
                let sel = block[stmt_start..i].trim().to_string();
                let body = consume_braced_block(block, &mut i).to_string();
                if !sel.is_empty() {
                    nested.push((sel, body));
                }
                stmt_start = i;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    if stmt_start < n {
        decls.push_str(&block[stmt_start..]);
    }
    (decls, nested)
}

fn desugar_nested_selector(parent_prelude: &str, nested_prelude: &str) -> String {
    let replacement = format!(":is({parent_prelude})");
    let mut out = Vec::new();
    for part in split_selector_top_level_commas(nested_prelude) {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.contains('&') {
            out.push(trimmed.replace('&', &replacement));
        } else {
            out.push(format!("{replacement} {trimmed}"));
        }
    }
    out.join(", ")
}

fn split_selector_top_level_commas(s: &str) -> Vec<&str> {
    let bytes = s.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut in_quote: u8 = 0;
    let mut paren_depth: i32 = 0;
    let mut bracket_depth: i32 = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_quote != 0 {
            if b == b'\\' {
                i = advance_escaped(s, i);
                continue;
            }
            if b == in_quote {
                in_quote = 0;
            }
            i += 1;
            continue;
        }
        if b == b'\\' {
            i = advance_escaped(s, i);
            continue;
        }
        match b {
            b'"' | b'\'' => in_quote = b,
            b'(' => paren_depth += 1,
            b')' => paren_depth = (paren_depth - 1).max(0),
            b'[' => bracket_depth += 1,
            b']' => bracket_depth = (bracket_depth - 1).max(0),
            b',' if paren_depth == 0 && bracket_depth == 0 => {
                parts.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    parts.push(&s[start..]);
    parts
}

fn skip_ws_and_cdo(bytes: &[u8], i: &mut usize) {
    let n = bytes.len();
    while *i < n {
        let b = bytes[*i];
        if b.is_ascii_whitespace() {
            *i += 1;
        } else if *i + 4 <= n && &bytes[*i..*i + 4] == b"<!--" {
            *i += 4;
        } else if *i + 3 <= n && &bytes[*i..*i + 3] == b"-->" {
            *i += 3;
        } else {
            break;
        }
    }
}

/// Consumes a `{ ... }` block starting at `bytes[*i] == b'{'` and returns the inner slice.
fn consume_braced_block<'a>(input: &'a str, i: &mut usize) -> &'a str {
    let bytes = input.as_bytes();
    let n = bytes.len();
    if *i >= n || bytes[*i] != b'{' {
        return "";
    }
    *i += 1;
    let start = *i;
    let mut depth = 1usize;
    let mut in_quote: u8 = 0;
    while *i < n && depth > 0 {
        let b = bytes[*i];
        if in_quote != 0 {
            if b == b'\\' {
                *i = advance_escaped(input, *i);
                continue;
            }
            if b == in_quote {
                in_quote = 0;
            }
            *i += 1;
            continue;
        }
        if b == b'\\' {
            *i = advance_escaped(input, *i);
            continue;
        }
        match b {
            b'"' | b'\'' => in_quote = b,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    let end = *i;
                    *i += 1;
                    return &input[start..end];
                }
            }
            _ => {}
        }
        *i += 1;
    }
    &input[start..*i]
}

fn parse_at_rule(input: &str, i: &mut usize, viewport: Viewport, out: &mut Vec<StyleRule>) {
    let bytes = input.as_bytes();
    let n = bytes.len();
    // Skip '@'
    *i += 1;
    let name_start = *i;
    while *i < n && (bytes[*i].is_ascii_alphanumeric() || bytes[*i] == b'-' || bytes[*i] == b'_') {
        *i += 1;
    }
    let name = input[name_start..*i].to_ascii_lowercase();

    let prelude_start = *i;
    let mut in_quote: u8 = 0;
    while *i < n {
        let b = bytes[*i];
        if in_quote != 0 {
            if b == b'\\' {
                *i = advance_escaped(input, *i);
                continue;
            }
            if b == in_quote {
                in_quote = 0;
            }
            *i += 1;
            continue;
        }
        if b == b'\\' {
            *i = advance_escaped(input, *i);
            continue;
        }
        match b {
            b'"' | b'\'' => in_quote = b,
            b';' => {
                *i += 1;
                return;
            }
            b'{' => break,
            _ => {}
        }
        *i += 1;
    }
    if *i >= n || bytes[*i] != b'{' {
        return;
    }
    let prelude = input[prelude_start..*i].trim();
    let block = consume_braced_block(input, i);

    // Handle `@media`, `@supports`, and `@layer` blocks.
    // Gracefully skip `@keyframes`, `@font-face`, `@page`, etc.
    if name == "media" {
        if media_query_matches(prelude, viewport) {
            parse_rule_list(block, viewport, out);
        }
    } else if name == "supports" {
        if supports_condition_matches(prelude) {
            parse_rule_list(block, viewport, out);
        }
    } else if name == "layer" {
        parse_rule_list(block, viewport, out);
    } else if (name == "keyframes" || name == "-webkit-keyframes")
        && keyframes_animate_stacking_property(block)
    {
        let kf_name = prelude.trim().trim_matches(|c| c == '"' || c == '\'').to_string();
        KEYFRAMES_SC.with(|k| {
            k.borrow_mut().insert(kf_name);
        });
    }
}

/// Evaluates a CSS `@supports (...)` condition against `pbrowser`'s real declaration & selector parsers.
pub fn supports_condition_matches(cond: &str) -> bool {
    let s = cond.trim();
    if s.is_empty() {
        return false;
    }

    // Handle top-level `or` (lowest precedence)
    if let Some(parts) = split_supports_keyword(s, "or") {
        return parts.iter().any(|p| supports_condition_matches(p));
    }
    // Handle top-level `and`
    if let Some(parts) = split_supports_keyword(s, "and") {
        return parts.iter().all(|p| supports_condition_matches(p));
    }

    // Leading `not`
    if s.len() > 3
        && s[..3].eq_ignore_ascii_case("not")
        && s.as_bytes()[3..].first().is_some_and(|b| b.is_ascii_whitespace() || *b == b'(')
    {
        return !supports_condition_matches(s[3..].trim());
    }

    // `selector(...)` function
    if s.len() > 9 && s[..8].eq_ignore_ascii_case("selector") && s.as_bytes()[8] == b'(' && s.ends_with(')') {
        let inner = s[9..s.len() - 1].trim();
        return parse_complex_selector(inner).is_some_and(|sel| {
            !sel.parts
                .iter()
                .any(|p| p.pseudos.iter().any(|ps| matches!(ps, PseudoClass::Unsupported)))
        });
    }

    // Parenthesized group or `(property: value)` declaration check
    if s.starts_with('(') && s.ends_with(')') && is_single_outer_paren(s) {
        let inner = s[1..s.len() - 1].trim();
        // If it contains nested logical operators or another paren group, recurse
        if inner.starts_with('(')
            || (inner.len() > 3 && inner[..3].eq_ignore_ascii_case("not") && inner.as_bytes()[3..].first().is_some_and(|b| b.is_ascii_whitespace() || *b == b'('))
            || split_supports_keyword(inner, "and").is_some()
            || split_supports_keyword(inner, "or").is_some()
        {
            return supports_condition_matches(inner);
        }
        if let Some((raw_prop, raw_val)) = inner.split_once(':') {
            let prop = raw_prop.trim().to_ascii_lowercase();
            let val = raw_val.trim();
            if prop.is_empty() || val.is_empty() {
                return false;
            }
            if prop.starts_with("--") {
                return true;
            }
            if prop == "mask-image" || prop == "-webkit-mask-image" {
                return false;
            }
            if prop == "display" {
                let v = val.to_ascii_lowercase();
                if v == "subgrid" {
                    return false;
                }
            }
            if val.to_ascii_lowercase().contains("var(") {
                return true;
            }
            let mut tmp: Vec<PropertyValue> = Vec::with_capacity(4);
            expand_declaration(&prop, val, &mut tmp);
            return !tmp.is_empty();
        }
        return false;
    }

    false
}

fn is_single_outer_paren(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut depth = 0i32;
    for (idx, &b) in bytes.iter().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 && idx + 1 < bytes.len() {
                    return false;
                }
            }
            _ => {}
        }
    }
    depth == 0
}

fn split_supports_keyword<'a>(s: &'a str, kw: &str) -> Option<Vec<&'a str>> {
    let bytes = s.as_bytes();
    let kw_len = kw.len();
    let mut depth = 0i32;
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        match bytes[i] {
            b'(' => depth += 1,
            b')' => depth = (depth - 1).max(0),
            _ if depth == 0 && i + kw_len <= bytes.len() => {
                let prev_ok = i > 0 && (bytes[i - 1].is_ascii_whitespace() || bytes[i - 1] == b')');
                let next_ok = i + kw_len < bytes.len()
                    && (bytes[i + kw_len].is_ascii_whitespace() || bytes[i + kw_len] == b'(');
                if prev_ok && next_ok && s[i..i + kw_len].eq_ignore_ascii_case(kw) {
                    parts.push(s[start..i].trim());
                    start = i + kw_len;
                    i += kw_len;
                    continue;
                }
            }
            _ => {}
        }
        i += 1;
    }
    if parts.is_empty() {
        None
    } else {
        parts.push(s[start..].trim());
        Some(parts)
    }
}

/// Parses a semicolon-separated declaration block.
pub fn parse_declarations(block: &str) -> Vec<Declaration> {
    let mut decls = Vec::new();
    let bytes = block.as_bytes();
    let n = bytes.len();
    let mut i = 0;

    while i < n {
        // Split on `;` outside quotes and parentheses
        let start = i;
        let mut in_quote: u8 = 0;
        let mut paren_depth: i32 = 0;
        while i < n {
            let b = bytes[i];
            if in_quote != 0 {
                if b == b'\\' {
                    i = advance_escaped(block, i);
                    continue;
                }
                if b == in_quote {
                    in_quote = 0;
                }
                i += 1;
                continue;
            }
            if b == b'\\' {
                i = advance_escaped(block, i);
                continue;
            }
            match b {
                b'"' | b'\'' => in_quote = b,
                b'(' => paren_depth += 1,
                b')' => paren_depth = (paren_depth - 1).max(0),
                b';' if paren_depth == 0 => break,
                _ => {}
            }
            i += 1;
        }
        let item = block[start..i].trim();
        if i < n && bytes[i] == b';' {
            i += 1;
        }
        if item.is_empty() {
            continue;
        }
        if let Some((raw_name, raw_val)) = item.split_once(':') {
            let raw_trimmed = raw_name.trim();
            if raw_trimmed.is_empty() {
                continue;
            }
            // Custom properties (`--*`) are case-sensitive per CSS Custom Properties Level 1;
            // standard CSS property names are ASCII case-insensitive.
            let name = if raw_trimmed.starts_with("--") {
                if raw_trimmed.len() <= 2 {
                    continue;
                }
                raw_trimmed.to_string()
            } else {
                raw_trimmed.to_ascii_lowercase()
            };
            let (val_trimmed, important) = strip_important(raw_val.trim());
            if !val_trimmed.is_empty() {
                decls.push(Declaration {
                    name,
                    value: val_trimmed.to_string(),
                    important,
                });
            }
        }
    }
    decls
}

fn strip_important(val: &str) -> (&str, bool) {
    // Check for trailing `!important` (case-insensitive, optional spaces after `!`)
    if let Some(bang_idx) = val.rfind('!') {
        let after = val[bang_idx + 1..].trim();
        if after.eq_ignore_ascii_case("important") {
            return (val[..bang_idx].trim(), true);
        }
    }
    (val, false)
}

/// Parses a comma-separated selector list. Invalid individual selectors are skipped cleanly.
pub fn parse_selector_list(input: &str) -> Vec<ComplexSelector> {
    let mut out = Vec::new();
    let bytes = input.as_bytes();
    let n = bytes.len();
    let mut start = 0;
    let mut i = 0;
    let mut in_quote: u8 = 0;
    let mut bracket_depth: i32 = 0;
    let mut paren_depth: i32 = 0;

    while i <= n {
        let at_end = i == n;
        let is_comma = if !at_end {
            let b = bytes[i];
            if in_quote != 0 {
                if b == b'\\' {
                    i = advance_escaped(input, i);
                    continue;
                }
                if b == in_quote {
                    in_quote = 0;
                }
                false
            } else if b == b'\\' {
                i = advance_escaped(input, i);
                continue;
            } else {
                match b {
                    b'"' | b'\'' => {
                        in_quote = b;
                        false
                    }
                    b'[' => {
                        bracket_depth += 1;
                        false
                    }
                    b']' => {
                        bracket_depth = (bracket_depth - 1).max(0);
                        false
                    }
                    b'(' => {
                        paren_depth += 1;
                        false
                    }
                    b')' => {
                        paren_depth = (paren_depth - 1).max(0);
                        false
                    }
                    b',' if bracket_depth == 0 && paren_depth == 0 => true,
                    _ => false,
                }
            }
        } else {
            false
        };

        if at_end || is_comma {
            let slice = input[start..i].trim();
            if !slice.is_empty()
                && let Some(sel) = parse_complex_selector(slice)
            {
                out.push(sel);
            }
            start = i + 1;
        }
        i += 1;
    }
    out
}

/// Parses a single complex selector (e.g. `div.main > ul li.item + li a[href]:hover`).
pub fn parse_complex_selector(input: &str) -> Option<ComplexSelector> {
    let bytes = input.as_bytes();
    let n = bytes.len();
    let mut i = 0;
    let mut parts: Vec<CompoundSelector> = Vec::new();
    let mut combinators: Vec<Combinator> = Vec::new();

    while i < n && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= n {
        return None;
    }

    let first = parse_compound_selector(input, &mut i)?;
    parts.push(first);

    while i < n {
        let mut saw_ws = false;
        while i < n && bytes[i].is_ascii_whitespace() {
            saw_ws = true;
            i += 1;
        }
        if i >= n {
            break;
        }
        let comb = match bytes[i] {
            b'>' => {
                i += 1;
                while i < n && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                Combinator::Child
            }
            b'+' => {
                i += 1;
                while i < n && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                Combinator::AdjacentSibling
            }
            b'~' => {
                i += 1;
                while i < n && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                Combinator::GeneralSibling
            }
            _ if saw_ws => Combinator::Descendant,
            _ => return None,
        };
        if i >= n {
            return None;
        }
        let next = parse_compound_selector(input, &mut i)?;
        combinators.push(comb);
        parts.push(next);
    }

    // Pseudo-elements are only valid on the rightmost (subject) compound selector.
    if parts[..parts.len().saturating_sub(1)]
        .iter()
        .any(|p| p.pseudo_element.is_some())
    {
        return None;
    }
    let pseudo_element = parts.last().and_then(|p| p.pseudo_element);
    let mut specificity = compute_specificity(&parts);
    if pseudo_element.is_some() {
        specificity.tag = specificity.tag.saturating_add(1);
    }
    Some(ComplexSelector {
        parts,
        combinators,
        specificity,
        pseudo_element,
    })
}

fn compute_specificity(parts: &[CompoundSelector]) -> Specificity {
    let mut id: u16 = 0;
    let mut class_attr_pseudo: u16 = 0;
    let mut tag: u16 = 0;
    for p in parts {
        if p.tag.is_some() {
            tag = tag.saturating_add(1);
        }
        id = id.saturating_add(p.ids.len() as u16);
        class_attr_pseudo = class_attr_pseudo
            .saturating_add(p.classes.len() as u16)
            .saturating_add(p.attrs.len() as u16);
        for pseudo in &p.pseudos {
            match pseudo {
                PseudoClass::Where(_) => {
                    // CSS Selectors Level 4: `:where(...)` always has zero specificity.
                }
                PseudoClass::Not(sels) | PseudoClass::Is(sels) => {
                    if let Some(best) = sels.iter().map(|s| s.specificity).max() {
                        id = id.saturating_add(best.id);
                        class_attr_pseudo =
                            class_attr_pseudo.saturating_add(best.class_attr_pseudo);
                        tag = tag.saturating_add(best.tag);
                    }
                }
                PseudoClass::Has(sels) => {
                    if let Some(best) = sels.iter().map(|(_, s)| s.specificity).max() {
                        id = id.saturating_add(best.id);
                        class_attr_pseudo =
                            class_attr_pseudo.saturating_add(best.class_attr_pseudo);
                        tag = tag.saturating_add(best.tag);
                    }
                }
                _ => {
                    class_attr_pseudo = class_attr_pseudo.saturating_add(1);
                }
            }
        }
    }
    Specificity {
        inline: 0,
        id,
        class_attr_pseudo,
        tag,
    }
}

fn parse_an_plus_b(raw: &str) -> Option<(i32, i32)> {
    // Strip optional `of <selector>` clause not yet evaluated, or reject if present
    let s: String = raw
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if s.is_empty() {
        return None;
    }
    if s == "odd" {
        return Some((2, 1));
    }
    if s == "even" {
        return Some((2, 0));
    }
    if let Ok(b) = s.parse::<i32>() {
        return Some((0, b));
    }
    let n_pos = s.find('n')?;
    let a_str = &s[..n_pos];
    let b_str = &s[n_pos + 1..];
    let a = match a_str {
        "" | "+" => 1,
        "-" => -1,
        other => other.parse::<i32>().ok()?,
    };
    let b = if b_str.is_empty() {
        0
    } else {
        b_str.parse::<i32>().ok()?
    };
    Some((a, b))
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b >= 128
}

fn consume_css_escape(input: &str, i: &mut usize) -> Option<char> {
    let bytes = input.as_bytes();
    let n = bytes.len();
    if *i >= n || bytes[*i] != b'\\' || *i + 1 >= n {
        return None;
    }
    let next = bytes[*i + 1];
    if matches!(next, b'\n' | b'\r' | b'\x0C') {
        return None;
    }
    *i += 1;
    if bytes[*i].is_ascii_hexdigit() {
        let hex_start = *i;
        let mut count = 0usize;
        while *i < n && count < 6 && bytes[*i].is_ascii_hexdigit() {
            *i += 1;
            count += 1;
        }
        let code = u32::from_str_radix(&input[hex_start..*i], 16).unwrap_or(0);
        // Optional single ASCII whitespace after hex escape per CSS Syntax §4.3.7
        if *i < n {
            if bytes[*i] == b'\r' && *i + 1 < n && bytes[*i + 1] == b'\n' {
                *i += 2;
            } else if matches!(bytes[*i], b' ' | b'\t' | b'\n' | b'\r' | b'\x0C') {
                *i += 1;
            }
        }
        let ch = if code == 0 || code > 0x10FFFF || (0xD800..=0xDFFF).contains(&code) {
            '\u{FFFD}'
        } else {
            char::from_u32(code).unwrap_or('\u{FFFD}')
        };
        Some(ch)
    } else {
        let ch = input[*i..].chars().next()?;
        *i += ch.len_utf8();
        Some(ch)
    }
}

fn consume_ident(input: &str, i: &mut usize) -> String {
    let bytes = input.as_bytes();
    let n = bytes.len();
    let mut out = String::new();
    while *i < n {
        let b = bytes[*i];
        if b == b'\\' {
            if let Some(ch) = consume_css_escape(input, i) {
                out.push(ch);
            } else {
                break;
            }
        } else if is_ident_char(b) {
            let ch = input[*i..].chars().next().unwrap();
            out.push(ch);
            *i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn parse_compound_selector(input: &str, i: &mut usize) -> Option<CompoundSelector> {
    let bytes = input.as_bytes();
    let n = bytes.len();
    let mut sel = CompoundSelector::default();
    let mut consumed_any = false;

    // Optional leading type selector or `*`
    if *i < n {
        if bytes[*i] == b'*' {
            sel.universal = true;
            *i += 1;
            consumed_any = true;
        } else if bytes[*i] == b'&' {
            sel.pseudos.push(PseudoClass::Root);
            *i += 1;
            consumed_any = true;
        } else if bytes[*i].is_ascii_alphabetic() || bytes[*i] == b'_' || bytes[*i] == b'-' {
            let tag = consume_ident(input, i);
            if !tag.is_empty() {
                sel.tag = Some(tag.to_ascii_lowercase());
                consumed_any = true;
            }
        }
    }

    // Zero or more simple selectors: `#id`, `.class`, `[attr]`, `:pseudo`
    while *i < n {
        match bytes[*i] {
            b'#' => {
                *i += 1;
                let id = consume_ident(input, i);
                if id.is_empty() {
                    return None;
                }
                sel.ids.push(id);
                consumed_any = true;
            }
            b'.' => {
                *i += 1;
                let cls = consume_ident(input, i);
                if cls.is_empty() {
                    return None;
                }
                sel.classes.push(cls);
                consumed_any = true;
            }
            b'[' => {
                let attr = parse_attr_selector(input, i)?;
                sel.attrs.push(attr);
                consumed_any = true;
            }
            b':' => {
                *i += 1;
                let is_pseudo_elem = if *i < n && bytes[*i] == b':' {
                    *i += 1;
                    true
                } else {
                    false
                };
                let name = consume_ident(input, i).to_ascii_lowercase();
                if name.is_empty() {
                    return None;
                }
                // Consume optional functional argument `(...)`
                let paren_arg = if *i < n && bytes[*i] == b'(' {
                    *i += 1;
                    let arg_start = *i;
                    let mut depth = 1usize;
                    let mut in_quote: u8 = 0;
                    while *i < n && depth > 0 {
                        let b = bytes[*i];
                        if in_quote != 0 {
                            if b == b'\\' {
                                *i = advance_escaped(input, *i);
                                continue;
                            }
                            if b == in_quote {
                                in_quote = 0;
                            }
                        } else if b == b'\\' {
                            *i = advance_escaped(input, *i);
                            continue;
                        } else if b == b'"' || b == b'\'' {
                            in_quote = b;
                        } else if b == b'(' {
                            depth += 1;
                        } else if b == b')' {
                            depth -= 1;
                            if depth == 0 {
                                *i += 1;
                                break;
                            }
                        }
                        *i += 1;
                    }
                    let arg_end = if depth == 0 { *i - 1 } else { *i };
                    Some(&input[arg_start..arg_end])
                } else {
                    None
                };
                if is_pseudo_elem {
                    if paren_arg.is_none() && name == "before" {
                        sel.pseudo_element = Some(PseudoElement::Before);
                        consumed_any = true;
                        continue;
                    } else if paren_arg.is_none() && name == "after" {
                        sel.pseudo_element = Some(PseudoElement::After);
                        consumed_any = true;
                        continue;
                    } else if paren_arg.is_none() && name == "first-letter" {
                        sel.pseudo_element = Some(PseudoElement::FirstLetter);
                        consumed_any = true;
                        continue;
                    }
                    sel.pseudos.push(PseudoClass::Unsupported);
                    consumed_any = true;
                    continue;
                }
                if paren_arg.is_none() && name == "before" {
                    sel.pseudo_element = Some(PseudoElement::Before);
                    consumed_any = true;
                    continue;
                }
                if paren_arg.is_none() && name == "after" {
                    sel.pseudo_element = Some(PseudoElement::After);
                    consumed_any = true;
                    continue;
                }
                if paren_arg.is_none() && name == "first-letter" {
                    sel.pseudo_element = Some(PseudoElement::FirstLetter);
                    consumed_any = true;
                    continue;
                }
                let pseudo = if let Some(arg) = paren_arg {
                    match name.as_str() {
                        "not" => {
                            let inner = parse_selector_list(arg);
                            if inner.is_empty() {
                                PseudoClass::Unsupported
                            } else {
                                PseudoClass::Not(inner)
                            }
                        }
                        "is" => {
                            let inner = parse_selector_list(arg);
                            if inner.is_empty() {
                                PseudoClass::Unsupported
                            } else {
                                PseudoClass::Is(inner)
                            }
                        }
                        "where" => {
                            let inner = parse_selector_list(arg);
                            if inner.is_empty() {
                                PseudoClass::Unsupported
                            } else {
                                PseudoClass::Where(inner)
                            }
                        }
                        "has" => {
                            let inner = parse_has_selector_list(arg);
                            if inner.is_empty()
                                || inner.iter().any(|(_, sel)| complex_selector_has_nested_has_or_pseudo_element(sel))
                            {
                                PseudoClass::Unsupported
                            } else {
                                PseudoClass::Has(inner)
                            }
                        }
                        "lang" => {
                            let langs = parse_lang_arg_list(arg);
                            if langs.is_empty() {
                                PseudoClass::Unsupported
                            } else {
                                PseudoClass::Lang(langs)
                            }
                        }
                        "nth-child" => match parse_an_plus_b(arg) {
                            Some((a, b)) => PseudoClass::NthChild(a, b),
                            None => PseudoClass::Unsupported,
                        },
                        "nth-last-child" => match parse_an_plus_b(arg) {
                            Some((a, b)) => PseudoClass::NthLastChild(a, b),
                            None => PseudoClass::Unsupported,
                        },
                        "nth-of-type" => match parse_an_plus_b(arg) {
                            Some((a, b)) => PseudoClass::NthOfType(a, b),
                            None => PseudoClass::Unsupported,
                        },
                        "nth-last-of-type" => match parse_an_plus_b(arg) {
                            Some((a, b)) => PseudoClass::NthLastOfType(a, b),
                            None => PseudoClass::Unsupported,
                        },
                        _ => PseudoClass::Unsupported,
                    }
                } else {
                    match name.as_str() {
                        "link" => PseudoClass::Link,
                        "any-link" => PseudoClass::AnyLink,
                        "local-link" => PseudoClass::LocalLink,
                        "open" => PseudoClass::Open,
                        "closed" => PseudoClass::Closed,
                        "visited" => PseudoClass::Visited,
                        "hover" => PseudoClass::Hover,
                        "active" => PseudoClass::Active,
                        "focus" => PseudoClass::Focus,
                        "focus-within" => PseudoClass::FocusWithin,
                        "focus-visible" => PseudoClass::FocusVisible,
                        "first-child" => PseudoClass::FirstChild,
                        "last-child" => PseudoClass::LastChild,
                        "only-child" => PseudoClass::OnlyChild,
                        "first-of-type" => PseudoClass::FirstOfType,
                        "last-of-type" => PseudoClass::LastOfType,
                        "only-of-type" => PseudoClass::OnlyOfType,
                        "root" => PseudoClass::Root,
                        "empty" => PseudoClass::Empty,
                        "checked" => PseudoClass::Checked,
                        "disabled" => PseudoClass::Disabled,
                        "enabled" => PseudoClass::Enabled,
                        "placeholder-shown" => PseudoClass::PlaceholderShown,
                        "read-only" => PseudoClass::ReadOnly,
                        "read-write" => PseudoClass::ReadWrite,
                        // Legacy single-colon pseudo-elements (`:before`, `:after`, `:first-line`)
                        _ => PseudoClass::Unsupported,
                    }
                };
                sel.pseudos.push(pseudo);
                consumed_any = true;
            }
            b' ' | b'\t' | b'\n' | b'\r' | b'>' | b'+' | b'~' => break,
            _ => return None,
        }
    }

    if consumed_any { Some(sel) } else { None }
}

fn parse_attr_selector(input: &str, i: &mut usize) -> Option<AttrSelector> {
    let bytes = input.as_bytes();
    let n = bytes.len();
    if *i >= n || bytes[*i] != b'[' {
        return None;
    }
    *i += 1;
    while *i < n && bytes[*i].is_ascii_whitespace() {
        *i += 1;
    }
    // Optional CSS namespace prefix: `*|attr`, `|attr`, or unsupported `ns|attr` (distinct from `|=`).
    if *i < n && bytes[*i] == b'*' && bytes.get(*i + 1) == Some(&b'|') {
        *i += 2;
    } else if *i < n && bytes[*i] == b'|' && bytes.get(*i + 1) != Some(&b'=') {
        *i += 1;
    }
    let first = consume_ident(input, i);
    if first.is_empty() {
        return None;
    }
    let name = if *i < n && bytes[*i] == b'|' && bytes.get(*i + 1) != Some(&b'=') {
        // Explicit named namespace prefix `ns|attr`: no @namespace support in HTML -> reject match.
        return None;
    } else {
        first.to_ascii_lowercase()
    };
    while *i < n && bytes[*i].is_ascii_whitespace() {
        *i += 1;
    }
    if *i >= n {
        return None;
    }
    if bytes[*i] == b']' {
        *i += 1;
        return Some(AttrSelector {
            name,
            op: AttrOp::Exists,
            case_insensitive: false,
        });
    }
    // Operator: =, ~=, |=, ^=, $=, *=
    let op_kind = if bytes[*i] == b'=' {
        *i += 1;
        b'='
    } else if *i + 1 < n
        && bytes[*i + 1] == b'='
        && matches!(bytes[*i], b'~' | b'|' | b'^' | b'$' | b'*')
    {
        let k = bytes[*i];
        *i += 2;
        k
    } else {
        return None;
    };

    while *i < n && bytes[*i].is_ascii_whitespace() {
        *i += 1;
    }
    let val = if *i < n && (bytes[*i] == b'"' || bytes[*i] == b'\'') {
        let q = bytes[*i];
        *i += 1;
        let mut s = String::new();
        while *i < n && bytes[*i] != q {
            if bytes[*i] == b'\\' {
                if let Some(ch) = consume_css_escape(input, i) {
                    s.push(ch);
                    continue;
                }
                return None;
            }
            let ch = input[*i..].chars().next().unwrap();
            s.push(ch);
            *i += ch.len_utf8();
        }
        if *i >= n || bytes[*i] != q {
            return None;
        }
        *i += 1;
        s
    } else {
        let mut s = String::new();
        while *i < n && !bytes[*i].is_ascii_whitespace() && bytes[*i] != b']' {
            if bytes[*i] == b'\\' {
                if let Some(ch) = consume_css_escape(input, i) {
                    s.push(ch);
                    continue;
                }
                return None;
            }
            if matches!(bytes[*i], b'"' | b'\'' | b'(' | b')' | b'[' | b'=') {
                return None;
            }
            let ch = input[*i..].chars().next().unwrap();
            s.push(ch);
            *i += ch.len_utf8();
        }
        if s.is_empty() {
            return None;
        }
        s
    };

    while *i < n && bytes[*i].is_ascii_whitespace() {
        *i += 1;
    }
    let mut case_insensitive = is_html_case_insensitive_attr(&name);
    if *i < n && (bytes[*i] == b'i' || bytes[*i] == b'I') {
        case_insensitive = true;
        *i += 1;
        while *i < n && bytes[*i].is_ascii_whitespace() {
            *i += 1;
        }
    } else if *i < n && (bytes[*i] == b's' || bytes[*i] == b'S') {
        case_insensitive = false;
        *i += 1;
        while *i < n && bytes[*i].is_ascii_whitespace() {
            *i += 1;
        }
    }
    if *i >= n || bytes[*i] != b']' {
        return None;
    }
    *i += 1;

    let op = match op_kind {
        b'=' => AttrOp::Exact(val),
        b'~' => AttrOp::Includes(val),
        b'|' => AttrOp::DashMatch(val),
        b'^' => AttrOp::Prefix(val),
        b'$' => AttrOp::Suffix(val),
        b'*' => AttrOp::Substring(val),
        _ => return None,
    };
    Some(AttrSelector {
        name,
        op,
        case_insensitive,
    })
}

fn complex_selector_has_nested_has_or_pseudo_element(sel: &ComplexSelector) -> bool {
    if sel.pseudo_element.is_some() {
        return true;
    }
    sel.parts.iter().any(|part| {
        part.pseudo_element.is_some()
            || part.pseudos.iter().any(|p| match p {
                PseudoClass::Has(_) => true,
                PseudoClass::Not(inner) | PseudoClass::Is(inner) | PseudoClass::Where(inner) => {
                    inner.iter().any(complex_selector_has_nested_has_or_pseudo_element)
                }
                PseudoClass::Unsupported => true,
                _ => false,
            })
    })
}

fn parse_lang_arg_list(arg: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in split_selector_top_level_commas(arg) {
        let mut s = part.trim();
        if s.is_empty() {
            continue;
        }
        if ((s.starts_with('"') && s.ends_with('"'))
            || (s.starts_with('\'') && s.ends_with('\'')))
            && s.len() >= 2
        {
            s = &s[1..s.len() - 1];
        }
        let cleaned = s.trim().to_ascii_lowercase();
        if !cleaned.is_empty() {
            out.push(cleaned);
        }
    }
    out
}

fn parse_has_selector_list(arg: &str) -> Vec<(Option<Combinator>, ComplexSelector)> {
    let mut out = Vec::new();
    for part in split_selector_top_level_commas(arg) {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (comb, rest) = if let Some(r) = trimmed.strip_prefix('>') {
            (Some(Combinator::Child), r.trim())
        } else if let Some(r) = trimmed.strip_prefix('+') {
            (Some(Combinator::AdjacentSibling), r.trim())
        } else if let Some(r) = trimmed.strip_prefix('~') {
            (Some(Combinator::GeneralSibling), r.trim())
        } else {
            (None, trimmed)
        };
        if let Some(sel) = parse_complex_selector(rest) {
            out.push((comb, sel));
        } else {
            return Vec::new();
        }
    }
    out
}

fn is_html_case_insensitive_attr(name: &str) -> bool {
    matches!(
        name,
        "accept"
            | "accept-charset"
            | "align"
            | "alink"
            | "axis"
            | "bgcolor"
            | "charset"
            | "checked"
            | "clear"
            | "codetype"
            | "color"
            | "compact"
            | "declare"
            | "defer"
            | "dir"
            | "direction"
            | "disabled"
            | "enctype"
            | "face"
            | "frame"
            | "hreflang"
            | "http-equiv"
            | "lang"
            | "language"
            | "link"
            | "media"
            | "method"
            | "multiple"
            | "nohref"
            | "noresize"
            | "noshade"
            | "nowrap"
            | "readonly"
            | "rel"
            | "rev"
            | "rules"
            | "scope"
            | "scrolling"
            | "selected"
            | "shape"
            | "target"
            | "text"
            | "type"
            | "valign"
            | "valuetype"
            | "vlink"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_wave1_pseudo_classes_and_specificity() {
        let root = parse_complex_selector(":root").unwrap();
        assert_eq!(root.parts[0].pseudos, vec![PseudoClass::Root]);
        assert_eq!(
            root.specificity,
            Specificity {
                inline: 0,
                id: 0,
                class_attr_pseudo: 1,
                tag: 0,
            }
        );

        let checked = parse_complex_selector("input:checked").unwrap();
        assert_eq!(checked.parts[0].pseudos, vec![PseudoClass::Checked]);

        let disabled = parse_complex_selector("button:disabled").unwrap();
        assert_eq!(disabled.parts[0].pseudos, vec![PseudoClass::Disabled]);

        let empty = parse_complex_selector("div:empty").unwrap();
        assert_eq!(empty.parts[0].pseudos, vec![PseudoClass::Empty]);

        // `:not(...)` adds the highest specificity of its argument, 0 for `:not` itself.
        let not_cls = parse_complex_selector("p:not(.hidden)").unwrap();
        assert_eq!(
            not_cls.specificity,
            Specificity {
                inline: 0,
                id: 0,
                class_attr_pseudo: 1,
                tag: 1,
            }
        );

        let not_list = parse_complex_selector("div:not(.a, #main)").unwrap();
        assert_eq!(
            not_list.specificity,
            Specificity {
                inline: 0,
                id: 1,
                class_attr_pseudo: 0,
                tag: 1,
            }
        );
    }

    #[test]
    fn supports_display_contents_hex_escapes_and_attr_selector_edge_cases() {
        // @supports (display: contents) must match
        assert!(supports_condition_matches("(display: contents)"));
        assert!(!supports_condition_matches("(display: subgrid)"));

        // Tailwind CSS hex escape `.\32 xl\:flex` -> class `"2xl:flex"`
        let tw = parse_complex_selector(r".\32 xl\:flex").unwrap();
        assert_eq!(tw.parts[0].classes, vec!["2xl:flex"]);

        // Namespace prefixes `*|attr` and `|attr` work; `ns|attr` is rejected; `|=` still works
        let star_ns = parse_complex_selector("[*|href]").unwrap();
        assert_eq!(star_ns.parts[0].attrs[0].name, "href");
        let empty_ns = parse_complex_selector("[|data-x='1']").unwrap();
        assert_eq!(empty_ns.parts[0].attrs[0].name, "data-x");
        assert!(parse_complex_selector("[xml|lang]").is_none());
        let dash = parse_complex_selector("[lang|=en]").unwrap();
        assert_eq!(dash.parts[0].attrs[0].op, AttrOp::DashMatch("en".to_string()));

        // Empty unquoted `[data-x=]` is rejected, escaped unquoted `[data-x=a\]b]` works
        assert!(parse_complex_selector("[data-x=]").is_none());
        let esc_unquoted = parse_complex_selector(r"[data-x=a\]b]").unwrap();
        assert_eq!(
            esc_unquoted.parts[0].attrs[0].op,
            AttrOp::Exact("a]b".to_string())
        );

        // Explicit `i` and `s` flags
        let ci_flag = parse_complex_selector(r#"[data-mode="Dark" i]"#).unwrap();
        assert!(ci_flag.parts[0].attrs[0].case_insensitive);
        let cs_flag = parse_complex_selector(r#"[type="TEXT"s]"#).unwrap();
        assert!(!cs_flag.parts[0].attrs[0].case_insensitive);
    }

    #[test]
    fn stylesheet_unquoted_attr_escapes_preserve_brackets_braces_and_commas() {
        let sheet1 = parse_stylesheet(
            r#"[attr=a\],b], .other { color: #ff0000; }"#,
            Viewport::default(),
        );
        assert_eq!(sheet1.rules.len(), 1);
        assert_eq!(sheet1.rules[0].selectors.len(), 2);
        assert_eq!(
            sheet1.rules[0].selectors[0].parts[0].attrs[0].op,
            AttrOp::Exact("a],b".to_string())
        );
        assert_eq!(sheet1.rules[0].selectors[1].parts[0].classes, vec!["other"]);

        let sheet2 = parse_stylesheet(
            r#"[attr=a\]\{b] { color: #123456; } .after { color: #654321; }"#,
            Viewport::default(),
        );
        assert_eq!(sheet2.rules.len(), 2);
        assert_eq!(
            sheet2.rules[0].selectors[0].parts[0].attrs[0].op,
            AttrOp::Exact("a]{b".to_string())
        );
        assert_eq!(sheet2.rules[1].selectors[0].parts[0].classes, vec!["after"]);

        // Multi-byte UTF-8 after backslash outside quotes must remain char-boundary safe
        let sheet3 = parse_stylesheet(
            r#"[attr=a\é], :is([attr=a\)b], .ok) { color: #111111; }"#,
            Viewport::default(),
        );
        assert_eq!(sheet3.rules.len(), 1);
        assert_eq!(sheet3.rules[0].selectors.len(), 2);
        assert_eq!(
            sheet3.rules[0].selectors[0].parts[0].attrs[0].op,
            AttrOp::Exact("aé".to_string())
        );
    }
}
