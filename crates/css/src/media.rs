//! CSS `@media` query parser and evaluator against `Viewport` and color scheme.

use crate::style::Viewport;

/// Preferred color scheme for evaluating `(prefers-color-scheme: light | dark)`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum ColorScheme {
    #[default]
    Light,
    Dark,
}

/// Evaluates a CSS `@media` query list (comma-separated) against `viewport`
/// using the default light color scheme.
pub fn media_query_matches(prelude: &str, viewport: Viewport) -> bool {
    media_query_matches_with_scheme(prelude, viewport, ColorScheme::Light)
}

/// Evaluates a CSS `@media` query list (comma-separated) against `viewport` and `scheme`.
pub fn media_query_matches_with_scheme(
    prelude: &str,
    viewport: Viewport,
    scheme: ColorScheme,
) -> bool {
    let trimmed = prelude.trim();
    if trimmed.is_empty() {
        return true;
    }
    for raw_query in split_top_level_commas(trimmed) {
        let q = raw_query.trim();
        if !q.is_empty() && single_media_query_matches(q, viewport, scheme) {
            return true;
        }
    }
    false
}

pub(crate) fn split_top_level_commas(input: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let bytes = input.as_bytes();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                parts.push(&input[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&input[start..]);
    parts
}

fn single_media_query_matches(query: &str, viewport: Viewport, scheme: ColorScheme) -> bool {
    let lower = query.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }

    let (negated, mut rest) = if let Some(r) = strip_keyword_prefix(&lower, "not") {
        (true, r)
    } else if let Some(r) = strip_keyword_prefix(&lower, "only") {
        (false, r)
    } else {
        (false, lower.as_str())
    };

    if rest.is_empty() {
        return false;
    }

    let mut matched = true;
    let mut expect_and = false;

    // Optional leading media type when not starting with `(`.
    if !rest.starts_with('(') {
        let end = rest
            .find(|c: char| c.is_ascii_whitespace() || c == '(')
            .unwrap_or(rest.len());
        let media_type = &rest[..end];
        rest = rest[end..].trim_start();
        match media_type {
            "all" | "screen" => {}
            "print" | "speech" | "aural" | "braille" | "embossed" | "handheld" | "projection"
            | "tty" | "tv" => {
                matched = false;
            }
            _ => {
                matched = false;
            }
        }
        expect_and = true;
    }

    // Evaluate remaining `and (...)` / `and not (...)` media feature clauses.
    while !rest.is_empty() {
        if expect_and {
            if let Some(after_and) = strip_keyword_prefix(rest, "and") {
                rest = after_and;
            } else {
                matched = false;
                break;
            }
        }

        let clause_negated = if let Some(after_not) = strip_keyword_prefix(rest, "not") {
            rest = after_not;
            true
        } else {
            false
        };

        if !rest.starts_with('(') {
            matched = false;
            break;
        }

        let Some((inner, after)) = consume_paren_group(rest) else {
            matched = false;
            break;
        };
        rest = after.trim_start();
        expect_and = true;

        if matched {
            let expr_ok = eval_media_condition(inner.trim(), viewport, scheme);
            let clause_ok = if clause_negated { !expr_ok } else { expr_ok };
            if !clause_ok {
                matched = false;
            }
        }
    }

    if negated { !matched } else { matched }
}

/// Strips a leading ASCII keyword (`not`, `only`, `and`) if followed by whitespace or `(`.
fn strip_keyword_prefix<'a>(s: &'a str, kw: &str) -> Option<&'a str> {
    let rest = s.strip_prefix(kw)?;
    let first = rest.as_bytes().first().copied()?;
    if first.is_ascii_whitespace() || first == b'(' {
        Some(rest.trim_start())
    } else {
        None
    }
}

/// Consumes a balanced `(...)` group starting at `s[0] == '('`, returning `(inner, remainder)`.
fn consume_paren_group(s: &str) -> Option<(&str, &str)> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'(') {
        return None;
    }
    let mut depth = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'(' {
            depth += 1;
        } else if b == b')' {
            depth -= 1;
            if depth == 0 {
                return Some((&s[1..i], &s[i + 1..]));
            }
        }
    }
    None
}

/// Evaluates the inside of a parenthesized media condition, supporting nested `not (...)`,
/// compound `(...) and (...)`, and individual media features.
fn eval_media_condition(expr: &str, viewport: Viewport, scheme: ColorScheme) -> bool {
    let expr = expr.trim();
    if expr.is_empty() {
        return false;
    }
    if let Some(after_not) = strip_keyword_prefix(expr, "not") {
        if let Some((inner, tail)) = consume_paren_group(after_not)
            && tail.trim().is_empty()
        {
            return !eval_media_condition(inner, viewport, scheme);
        }
        return false;
    }
    if expr.starts_with('(')
        && let Some((inner, tail)) = consume_paren_group(expr)
    {
        let tail = tail.trim();
        let first_ok = eval_media_condition(inner, viewport, scheme);
        if tail.is_empty() {
            return first_ok;
        }
        if let Some(after_and) = strip_keyword_prefix(tail, "and") {
            return first_ok && eval_media_condition(after_and, viewport, scheme);
        }
        if let Some(after_or) = strip_keyword_prefix(tail, "or") {
            return first_ok || eval_media_condition(after_or, viewport, scheme);
        }
        return false;
    }
    eval_media_feature(expr, viewport, scheme)
}

fn eval_media_feature(expr: &str, viewport: Viewport, scheme: ColorScheme) -> bool {
    if let Some((feat, val)) = expr.split_once(':') {
        let feat = feat.trim();
        let val = val.trim();
        return match feat {
            "min-width" | "min-device-width" => {
                parse_media_px(val).is_some_and(|px| viewport.width >= px)
            }
            "max-width" | "max-device-width" => {
                parse_media_px(val).is_some_and(|px| viewport.width <= px)
            }
            "width" | "device-width" => {
                parse_media_px(val).is_some_and(|px| (viewport.width - px).abs() < 0.5)
            }
            "min-height" | "min-device-height" => {
                parse_media_px(val).is_some_and(|px| viewport.height >= px)
            }
            "max-height" | "max-device-height" => {
                parse_media_px(val).is_some_and(|px| viewport.height <= px)
            }
            "height" | "device-height" => {
                parse_media_px(val).is_some_and(|px| (viewport.height - px).abs() < 0.5)
            }
            "prefers-color-scheme" => match scheme {
                ColorScheme::Light => val == "light",
                ColorScheme::Dark => val == "dark",
            },
            "orientation" => match val {
                "landscape" => viewport.width >= viewport.height,
                "portrait" => viewport.height > viewport.width,
                _ => false,
            },
            "hover" | "any-hover" => val == "hover",
            "pointer" | "any-pointer" => val == "fine",
            "prefers-reduced-motion" => val == "no-preference",
            "prefers-contrast" => val == "no-preference",
            _ => false,
        };
    }

    // Media Queries Level 4 range syntax, e.g. `(width >= 800px)` or `(600px <= width <= 1200px)`.
    if let Some(res) = eval_media_range(expr, viewport) {
        return res;
    }

    // Boolean feature presence check like `(color)` or `(hover)`.
    matches!(expr.trim(), "color" | "hover" | "any-hover" | "pointer")
}

fn eval_media_range(expr: &str, viewport: Viewport) -> Option<bool> {
    // Split on comparison operators `<=`, `>=`, `<`, `>`, `=`
    let mut tokens: Vec<&str> = Vec::new();
    let mut ops: Vec<&str> = Vec::new();
    let bytes = expr.as_bytes();
    let n = bytes.len();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < n {
        if (bytes[i] == b'<' || bytes[i] == b'>') && i + 1 < n && bytes[i + 1] == b'=' {
            tokens.push(expr[start..i].trim());
            ops.push(&expr[i..i + 2]);
            i += 2;
            start = i;
        } else if bytes[i] == b'<' || bytes[i] == b'>' || bytes[i] == b'=' {
            tokens.push(expr[start..i].trim());
            ops.push(&expr[i..i + 1]);
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }
    if ops.is_empty() {
        return None;
    }
    tokens.push(expr[start..].trim());

    let resolve_term = |t: &str| -> Option<f32> {
        match t {
            "width" | "device-width" => Some(viewport.width),
            "height" | "device-height" => Some(viewport.height),
            _ => parse_media_px(t),
        }
    };

    let mut vals = Vec::with_capacity(tokens.len());
    for t in &tokens {
        vals.push(resolve_term(t)?);
    }

    for (idx, &op) in ops.iter().enumerate() {
        let lhs = vals[idx];
        let rhs = vals[idx + 1];
        let ok = match op {
            "<" => lhs < rhs,
            "<=" => lhs <= rhs,
            ">" => lhs > rhs,
            ">=" => lhs >= rhs,
            "=" => (lhs - rhs).abs() < 0.5,
            _ => return Some(false),
        };
        if !ok {
            return Some(false);
        }
    }
    Some(true)
}

fn parse_media_px(val: &str) -> Option<f32> {
    let v = val.trim();
    if let Some(n) = v.strip_suffix("px") {
        n.trim().parse::<f32>().ok().filter(|x| x.is_finite())
    } else if let Some(n) = v.strip_suffix("rem") {
        n.trim()
            .parse::<f32>()
            .ok()
            .filter(|x| x.is_finite())
            .map(|e| e * 16.0)
    } else if let Some(n) = v.strip_suffix("em") {
        n.trim()
            .parse::<f32>()
            .ok()
            .filter(|x| x.is_finite())
            .map(|e| e * 16.0)
    } else if let Some(n) = v.strip_suffix("pt") {
        n.trim()
            .parse::<f32>()
            .ok()
            .filter(|x| x.is_finite())
            .map(|p| p * (96.0 / 72.0))
    } else if let Some(n) = v.strip_suffix("cm") {
        n.trim()
            .parse::<f32>()
            .ok()
            .filter(|x| x.is_finite())
            .map(|c| c * (96.0 / 2.54))
    } else if let Some(n) = v.strip_suffix("mm") {
        n.trim()
            .parse::<f32>()
            .ok()
            .filter(|x| x.is_finite())
            .map(|m| m * (96.0 / 25.4))
    } else if let Some(n) = v.strip_suffix("in") {
        n.trim()
            .parse::<f32>()
            .ok()
            .filter(|x| x.is_finite())
            .map(|i| i * 96.0)
    } else {
        v.parse::<f32>()
            .ok()
            .filter(|x| x.is_finite() && *x == 0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DESKTOP: Viewport = Viewport {
        width: 1280.0,
        height: 800.0,
    };
    const MOBILE: Viewport = Viewport {
        width: 375.0,
        height: 667.0,
    };

    #[test]
    fn media_types() {
        assert!(media_query_matches("", DESKTOP));
        assert!(media_query_matches("all", DESKTOP));
        assert!(media_query_matches("screen", DESKTOP));
        assert!(media_query_matches("only screen", DESKTOP));
        assert!(!media_query_matches("print", DESKTOP));
        assert!(!media_query_matches("speech", DESKTOP));
        assert!(media_query_matches("not print", DESKTOP));
        assert!(!media_query_matches("not screen", DESKTOP));
        assert!(!media_query_matches("not all", DESKTOP));
    }

    #[test]
    fn width_and_height_queries() {
        assert!(media_query_matches("(min-width: 800px)", DESKTOP));
        assert!(!media_query_matches("(min-width: 800px)", MOBILE));
        assert!(!media_query_matches("(max-width: 600px)", DESKTOP));
        assert!(media_query_matches("(max-width: 600px)", MOBILE));
        assert!(media_query_matches(
            "screen and (min-width: 768px) and (max-width: 1440px)",
            DESKTOP
        ));
        assert!(!media_query_matches(
            "screen and (min-width: 768px) and (max-width: 1024px)",
            DESKTOP
        ));
        assert!(media_query_matches("(min-width: 50em)", DESKTOP)); // 800px
        assert!(!media_query_matches("(min-width: 100rem)", DESKTOP)); // 1600px
        assert!(media_query_matches("(width >= 1000px)", DESKTOP));
        assert!(media_query_matches("(600px <= width <= 1400px)", DESKTOP));
        assert!(!media_query_matches("(width <= 600px)", DESKTOP));
    }

    #[test]
    fn prefers_color_scheme_default_light() {
        assert!(media_query_matches(
            "(prefers-color-scheme: light)",
            DESKTOP
        ));
        assert!(!media_query_matches(
            "(prefers-color-scheme: dark)",
            DESKTOP
        ));
        assert!(media_query_matches(
            "not (prefers-color-scheme: dark)",
            DESKTOP
        ));
        assert!(media_query_matches_with_scheme(
            "(prefers-color-scheme: dark)",
            DESKTOP,
            ColorScheme::Dark
        ));
        assert!(!media_query_matches_with_scheme(
            "(prefers-color-scheme: light)",
            DESKTOP,
            ColorScheme::Dark
        ));
    }

    #[test]
    fn comma_separated_and_negation() {
        assert!(media_query_matches(
            "print, screen and (min-width: 1024px)",
            DESKTOP
        ));
        assert!(!media_query_matches(
            "print, screen and (max-width: 600px)",
            DESKTOP
        ));
        assert!(!media_query_matches("print, ", DESKTOP));
        assert!(media_query_matches(
            "screen and (not (max-width: 600px))",
            DESKTOP
        ));
        assert!(!media_query_matches(
            "screen and (not (min-width: 600px))",
            DESKTOP
        ));
    }
}
