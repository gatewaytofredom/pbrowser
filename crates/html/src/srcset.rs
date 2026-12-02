//! HTML5 `srcset`, `sizes`, and `<picture>` / `<source>` / `<img>` resource selection.

use core_arena::{DomArena, NodeId, NodeKind, TagId};

/// Descriptor attached to a `srcset` image candidate.
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum SrcsetDescriptor {
    /// Pixel density descriptor (e.g. `1x`, `2x`).
    Density(f32),
    /// Width descriptor in physical pixels (e.g. `400w`).
    Width(u32),
}

/// A single parsed candidate from an HTML5 `srcset` attribute.
#[derive(Clone, Debug, PartialEq)]
pub struct SrcsetCandidate {
    pub url: String,
    pub descriptor: SrcsetDescriptor,
}

/// Parses an HTML5 `srcset` attribute into ordered candidates per HTML5 §4.8.4.2.1.
/// Preserves commas inside URLs (e.g. CDN transforms `/w=400,f=auto/img.jpg` and `data:` URIs).
pub fn parse_srcset(input: &str) -> Vec<SrcsetCandidate> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut out = Vec::new();

    while i < len {
        // Skip leading ASCII whitespace and separator commas.
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
            i += 1;
        }
        if i >= len {
            break;
        }

        // Collect URL up to first ASCII whitespace.
        let url_start = i;
        while i < len && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut url = &input[url_start..i];
        let mut had_trailing_comma = false;
        while let Some(stripped) = url.strip_suffix(',') {
            url = stripped;
            had_trailing_comma = true;
        }

        if had_trailing_comma {
            if !url.is_empty() {
                out.push(SrcsetCandidate {
                    url: url.to_string(),
                    descriptor: SrcsetDescriptor::Density(1.0),
                });
            }
            continue;
        }

        // Skip ASCII whitespace between URL and descriptors.
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }

        // Collect descriptor tokens until top-level ',' or EOF.
        let desc_start = i;
        let mut paren_depth = 0usize;
        let mut desc_end = i;
        while i < len {
            let b = bytes[i];
            if b == b'(' {
                paren_depth += 1;
                i += 1;
                desc_end = i;
            } else if b == b')' {
                paren_depth = paren_depth.saturating_sub(1);
                i += 1;
                desc_end = i;
            } else if b == b',' && paren_depth == 0 {
                i += 1;
                break;
            } else {
                i += 1;
                desc_end = i;
            }
        }

        if url.is_empty() {
            continue;
        }

        let desc_str = input[desc_start..desc_end].trim();
        if let Some(descriptor) = parse_srcset_descriptors(desc_str) {
            out.push(SrcsetCandidate {
                url: url.to_string(),
                descriptor,
            });
        }
    }

    out
}

fn parse_srcset_descriptors(desc_str: &str) -> Option<SrcsetDescriptor> {
    if desc_str.is_empty() {
        return Some(SrcsetDescriptor::Density(1.0));
    }

    let mut width: Option<u32> = None;
    let mut density: Option<f32> = None;
    let mut height: Option<u32> = None;

    for tok in desc_str.split_ascii_whitespace() {
        if let Some(num) = tok.strip_suffix('w') {
            if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let w = num.parse::<u32>().ok()?;
            if w == 0 || width.is_some() || density.is_some() {
                return None;
            }
            width = Some(w);
        } else if let Some(num) = tok.strip_suffix('x') {
            if num.is_empty() || num.starts_with('+') {
                return None;
            }
            let d = num.parse::<f32>().ok()?;
            if !d.is_finite() || d <= 0.0 || density.is_some() || width.is_some() || height.is_some()
            {
                return None;
            }
            density = Some(d);
        } else {
            let num = tok.strip_suffix('h')?;
            if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let h = num.parse::<u32>().ok()?;
            if h == 0 || height.is_some() || density.is_some() {
                return None;
            }
            height = Some(h);
        }
    }

    if height.is_some() && width.is_none() {
        return None;
    }

    if let Some(w) = width {
        Some(SrcsetDescriptor::Width(w))
    } else if let Some(d) = density {
        Some(SrcsetDescriptor::Density(d))
    } else {
        Some(SrcsetDescriptor::Density(1.0))
    }
}

/// Resolves an HTML5 `sizes` attribute against `viewport_width` (in CSS px).
/// Falls back to `viewport_width.max(1.0)` (`100vw`) when `sizes` is `None` or no entry matches.
pub fn parse_sizes(sizes: Option<&str>, viewport_width: f32) -> f32 {
    let vw = if viewport_width.is_finite() && viewport_width > 0.0 {
        viewport_width
    } else {
        1.0
    };
    let Some(raw) = sizes.map(str::trim).filter(|s| !s.is_empty()) else {
        return vw;
    };

    for item in split_top_level_commas(raw) {
        let entry = item.trim();
        if entry.is_empty() {
            continue;
        }
        let Some((cond, val_str)) = split_size_entry(entry) else {
            continue;
        };
        let Some(px) = parse_size_value(val_str, vw) else {
            continue;
        };
        if !px.is_finite() || px < 0.0 {
            continue;
        }
        if cond.is_empty() || eval_media_condition(cond, vw, 1.0) {
            return px;
        }
    }

    vw
}

/// Selects the best image URL for an `<img>` (considering any enclosing `<picture>`'s
/// preceding `<source>` children) or a `<picture>` element given `viewport_width` (CSS px)
/// and device pixel ratio `dpr`.
pub fn select_image_src(
    dom: &DomArena,
    node: NodeId,
    viewport_width: f32,
    dpr: f32,
) -> Option<String> {
    if dom.kind(node) != NodeKind::Element {
        return None;
    }

    let img_node = match dom.tag(node) {
        TagId::Img => node,
        TagId::Picture => dom
            .children(node)
            .find(|&c| dom.kind(c) == NodeKind::Element && dom.tag(c) == TagId::Img)?,
        _ => return None,
    };

    let vw = if viewport_width.is_finite() && viewport_width > 0.0 {
        viewport_width
    } else {
        1.0
    };
    let target_dpr = if dpr.is_finite() && dpr > 0.0 {
        dpr
    } else {
        1.0
    };

    // 1. If inside <picture>, evaluate preceding <source> siblings in document order.
    if let Some(parent) = dom.parent(img_node)
        && dom.kind(parent) == NodeKind::Element
        && dom.tag(parent) == TagId::Picture
    {
        for child in dom.children(parent) {
            if child == img_node {
                break;
            }
            if dom.kind(child) != NodeKind::Element || dom.tag(child) != TagId::Source {
                continue;
            }

            if let Some(mime) = dom.attr(child, "type").map(str::trim).filter(|s| !s.is_empty())
                && !is_supported_image_mime(mime)
            {
                continue;
            }

            if let Some(media) = dom.attr(child, "media").map(str::trim).filter(|s| !s.is_empty())
                && !eval_media_query_list(media, vw, target_dpr)
            {
                continue;
            }

            let Some(srcset_attr) = dom.attr(child, "srcset") else {
                continue;
            };
            let candidates = parse_srcset(srcset_attr);
            if candidates.is_empty() {
                continue;
            }

            let sizes_attr = dom.attr(child, "sizes").or_else(|| dom.attr(img_node, "sizes"));
            let size_px = parse_sizes(sizes_attr, vw);
            if let Some(selected) = pick_best_candidate(&candidates, size_px, target_dpr) {
                return Some(selected);
            }
        }
    }

    // 2. Fall back to <img> srcset + src.
    let src_attr = dom
        .attr_src(img_node)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(srcset_attr) = dom.attr(img_node, "srcset") {
        let mut candidates = parse_srcset(srcset_attr);
        if !candidates.is_empty() {
            let has_width_desc = candidates
                .iter()
                .any(|c| matches!(c.descriptor, SrcsetDescriptor::Width(_)));
            let has_1x = candidates.iter().any(|c| match c.descriptor {
                SrcsetDescriptor::Density(d) => (d - 1.0).abs() < 1e-4,
                SrcsetDescriptor::Width(_) => false,
            });
            if !has_width_desc && !has_1x && let Some(src) = src_attr {
                candidates.push(SrcsetCandidate {
                    url: src.to_string(),
                    descriptor: SrcsetDescriptor::Density(1.0),
                });
            }
            let size_px = parse_sizes(dom.attr(img_node, "sizes"), vw);
            if let Some(selected) = pick_best_candidate(&candidates, size_px, target_dpr) {
                return Some(selected);
            }
        }
    }

    src_attr.map(str::to_string)
}

fn pick_best_candidate(
    candidates: &[SrcsetCandidate],
    size_px: f32,
    dpr: f32,
) -> Option<String> {
    let eff_size = size_px.max(1.0);
    let mut best_ge: Option<(usize, f32)> = None;
    let mut best_lt: Option<(usize, f32)> = None;

    for (idx, c) in candidates.iter().enumerate() {
        let eff_density = match c.descriptor {
            SrcsetDescriptor::Density(d) => d,
            SrcsetDescriptor::Width(w) => w as f32 / eff_size,
        };
        if !eff_density.is_finite() || eff_density <= 0.0 {
            continue;
        }
        if eff_density + 1e-4 >= dpr {
            if best_ge.is_none_or(|(_, cur)| eff_density < cur - 1e-5) {
                best_ge = Some((idx, eff_density));
            }
        } else if best_lt.is_none_or(|(_, cur)| eff_density > cur + 1e-5) {
            best_lt = Some((idx, eff_density));
        }
    }

    best_ge
        .or(best_lt)
        .map(|(idx, _)| candidates[idx].url.clone())
}

/// Returns `true` for image MIME types supported by `crates/net` image decoding.
fn is_supported_image_mime(mime: &str) -> bool {
    let base = mime.split(';').next().unwrap_or("").trim();
    base.eq_ignore_ascii_case("image/png")
        || base.eq_ignore_ascii_case("image/jpeg")
        || base.eq_ignore_ascii_case("image/jpg")
        || base.eq_ignore_ascii_case("image/gif")
        || base.eq_ignore_ascii_case("image/webp")
        || base.eq_ignore_ascii_case("image/svg+xml")
        || base.eq_ignore_ascii_case("image/x-icon")
        || base.eq_ignore_ascii_case("image/vnd.microsoft.icon")
        || base.eq_ignore_ascii_case("image/bmp")
        || base.eq_ignore_ascii_case("image/x-bmp")
}

fn split_top_level_commas(input: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = input.as_bytes();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                out.push(&input[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&input[start..]);
    out
}

/// Splits a `sizes` entry into `(media_condition, size_value)` by finding the last
/// top-level whitespace-separated token.
fn split_size_entry(entry: &str) -> Option<(&str, &str)> {
    let bytes = entry.as_bytes();
    let mut depth = 0usize;
    let mut last_split: Option<usize> = None;

    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            _ if depth == 0 && b.is_ascii_whitespace() => {
                last_split = Some(i);
            }
            _ => {}
        }
    }

    match last_split {
        Some(pos) => {
            let val = entry[pos..].trim();
            let cond = entry[..pos].trim();
            if val.is_empty() {
                None
            } else {
                Some((cond, val))
            }
        }
        None => Some(("", entry.trim())),
    }
}

fn parse_size_value(val: &str, vw: f32) -> Option<f32> {
    let s = val.trim();
    if s.eq_ignore_ascii_case("auto") {
        return Some(vw);
    }
    if has_math_func_prefix(s) {
        return eval_calc_expr(s, vw);
    }
    parse_css_length_px(s, vw)
}

fn has_math_func_prefix(s: &str) -> bool {
    let trimmed = s.trim_start();
    for name in ["calc", "min", "max", "clamp"] {
        if let Some(prefix) = trimmed.get(..name.len())
            && prefix.eq_ignore_ascii_case(name)
            && trimmed[name.len()..].trim_start().starts_with('(')
        {
            return true;
        }
    }
    false
}

fn parse_css_length_px(raw: &str, vw: f32) -> Option<f32> {
    let s = raw.trim();
    if s == "0" || s == "+0" || s == "-0" {
        return Some(0.0);
    }
    let lower = s.to_ascii_lowercase();
    if let Some(num) = lower.strip_suffix("px") {
        return num.trim().parse::<f32>().ok().filter(|v| v.is_finite());
    }
    if let Some(num) = lower.strip_suffix("vw") {
        return num
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite())
            .map(|n| n * vw / 100.0);
    }
    if let Some(num) = lower.strip_suffix("vi") {
        return num
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite())
            .map(|n| n * vw / 100.0);
    }
    if let Some(num) = lower.strip_suffix("vh") {
        return num
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite())
            .map(|n| n * (vw * 0.75) / 100.0);
    }
    if let Some(num) = lower.strip_suffix("rem") {
        return num
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite())
            .map(|n| n * 16.0);
    }
    if let Some(num) = lower.strip_suffix("em") {
        return num
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite())
            .map(|n| n * 16.0);
    }
    if let Some(num) = lower.strip_suffix("pt") {
        return num
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite())
            .map(|n| n * 96.0 / 72.0);
    }
    if let Some(num) = lower.strip_suffix("in") {
        return num
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite())
            .map(|n| n * 96.0);
    }
    if let Some(num) = lower.strip_suffix("cm") {
        return num
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite())
            .map(|n| n * 96.0 / 2.54);
    }
    if let Some(num) = lower.strip_suffix("mm") {
        return num
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite())
            .map(|n| n * 96.0 / 25.4);
    }
    None
}

fn eval_calc_expr(expr: &str, vw: f32) -> Option<f32> {
    let mut parser = CalcParser {
        s: expr.as_bytes(),
        i: 0,
        vw,
        depth: 0,
    };
    let val = parser.parse_sum()?;
    parser.skip_ws();
    if parser.i == parser.s.len() && val.is_finite() {
        Some(val)
    } else {
        None
    }
}

struct CalcParser<'a> {
    s: &'a [u8],
    i: usize,
    vw: f32,
    depth: u8,
}

impl<'a> CalcParser<'a> {
    fn skip_ws(&mut self) {
        while self.i < self.s.len() && self.s[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }

    fn parse_sum(&mut self) -> Option<f32> {
        let mut lhs = self.parse_product()?;
        loop {
            self.skip_ws();
            if self.i >= self.s.len() {
                break;
            }
            let op = self.s[self.i];
            if op == b'+' || op == b'-' {
                // CSS calc requires whitespace around '+' and '-', or unary handled in factor.
                if self.i > 0
                    && self.s[self.i - 1].is_ascii_whitespace()
                    && self.i + 1 < self.s.len()
                    && self.s[self.i + 1].is_ascii_whitespace()
                {
                    self.i += 1;
                    let rhs = self.parse_product()?;
                    lhs = if op == b'+' { lhs + rhs } else { lhs - rhs };
                    continue;
                }
            }
            break;
        }
        Some(lhs)
    }

    fn parse_product(&mut self) -> Option<f32> {
        let mut lhs = self.parse_factor()?;
        loop {
            self.skip_ws();
            if self.i >= self.s.len() {
                break;
            }
            let op = self.s[self.i];
            if op == b'*' || op == b'/' {
                self.i += 1;
                let rhs = self.parse_factor()?;
                if op == b'*' {
                    lhs *= rhs;
                } else {
                    if rhs == 0.0 {
                        return None;
                    }
                    lhs /= rhs;
                }
            } else {
                break;
            }
        }
        Some(lhs)
    }

    fn parse_math_fn(&mut self, name: &str) -> Option<f32> {
        if self.depth >= 32 {
            return None;
        }
        self.depth += 1;
        let res = if name.eq_ignore_ascii_case("calc") {
            let v = self.parse_sum()?;
            self.skip_ws();
            if self.s.get(self.i) != Some(&b')') {
                None
            } else {
                self.i += 1;
                Some(v)
            }
        } else if name.eq_ignore_ascii_case("min") || name.eq_ignore_ascii_case("max") {
            let is_min = name.eq_ignore_ascii_case("min");
            let mut best: Option<f32> = None;
            loop {
                let v = self.parse_sum()?;
                best = Some(match best {
                    Some(b) => if is_min { b.min(v) } else { b.max(v) },
                    None => v,
                });
                self.skip_ws();
                match self.s.get(self.i) {
                    Some(&b',') => self.i += 1,
                    Some(&b')') => {
                        self.i += 1;
                        break best;
                    }
                    _ => break None,
                }
            }
        } else if name.eq_ignore_ascii_case("clamp") {
            let min_v = self.parse_sum()?;
            self.skip_ws();
            if self.s.get(self.i) != Some(&b',') {
                None
            } else {
                self.i += 1;
                let val = self.parse_sum()?;
                self.skip_ws();
                if self.s.get(self.i) != Some(&b',') {
                    None
                } else {
                    self.i += 1;
                    let max_v = self.parse_sum()?;
                    self.skip_ws();
                    if self.s.get(self.i) != Some(&b')') {
                        None
                    } else {
                        self.i += 1;
                        Some(min_v.max(val.min(max_v)))
                    }
                }
            }
        } else {
            None
        };
        self.depth -= 1;
        res
    }

    fn parse_factor(&mut self) -> Option<f32> {
        self.skip_ws();
        if self.i >= self.s.len() {
            return None;
        }
        if self.s[self.i] == b'(' {
            if self.depth >= 32 {
                return None;
            }
            self.depth += 1;
            self.i += 1;
            let v = self.parse_sum();
            self.skip_ws();
            let ok = self.i < self.s.len() && self.s[self.i] == b')';
            if ok {
                self.i += 1;
            }
            self.depth -= 1;
            return if ok { v } else { None };
        }
        if (self.s[self.i] == b'+' || self.s[self.i] == b'-')
            && self.i + 1 < self.s.len()
            && (self.s[self.i + 1] == b'(' || self.s[self.i + 1].is_ascii_alphabetic())
        {
            let sign = if self.s[self.i] == b'-' { -1.0 } else { 1.0 };
            self.i += 1;
            return self.parse_factor().map(|v| sign * v);
        }
        if self.s[self.i].is_ascii_alphabetic() {
            let ident_start = self.i;
            while self.i < self.s.len()
                && (self.s[self.i].is_ascii_alphanumeric() || self.s[self.i] == b'-')
            {
                self.i += 1;
            }
            let ident_end = self.i;
            self.skip_ws();
            if self.s.get(self.i) != Some(&b'(') {
                return None;
            }
            let name = std::str::from_utf8(&self.s[ident_start..ident_end]).ok()?;
            self.i += 1;
            return self.parse_math_fn(name);
        }
        let start = self.i;
        if self.s[self.i] == b'+' || self.s[self.i] == b'-' {
            self.i += 1;
        }
        while self.i < self.s.len()
            && !self.s[self.i].is_ascii_whitespace()
            && !matches!(self.s[self.i], b'+' | b'-' | b'*' | b'/' | b'(' | b')' | b',')
        {
            self.i += 1;
        }
        let tok = std::str::from_utf8(&self.s[start..self.i]).ok()?;
        if tok.is_empty() {
            return None;
        }
        if let Ok(num) = tok.parse::<f32>()
            && num.is_finite()
        {
            return Some(num);
        }
        parse_css_length_px(tok, self.vw)
    }
}

/// Evaluates a CSS media query list (comma-separated, OR semantics) for `<source media="...">`.
fn eval_media_query_list(list: &str, vw: f32, dpr: f32) -> bool {
    for part in split_top_level_commas(list) {
        let q = part.trim();
        if q.is_empty() || eval_media_query(q, vw, dpr) {
            return true;
        }
    }
    false
}

fn eval_media_query(query: &str, vw: f32, dpr: f32) -> bool {
    let mut rest = query.trim();
    if rest.is_empty() {
        return true;
    }

    let mut negate = false;
    if let Some(after) = strip_ascii_kw_prefix(rest, "not") {
        negate = true;
        rest = after.trim_start();
    } else if let Some(after) = strip_ascii_kw_prefix(rest, "only") {
        rest = after.trim_start();
    }

    let res = if !rest.starts_with('(') {
        let end = rest
            .find(|c: char| c.is_ascii_whitespace() || c == '(')
            .unwrap_or(rest.len());
        let media_type = &rest[..end];
        let type_matches =
            media_type.eq_ignore_ascii_case("all") || media_type.eq_ignore_ascii_case("screen");
        if !type_matches {
            false
        } else {
            let tail = rest[end..].trim();
            if tail.is_empty() {
                true
            } else if let Some(cond) = strip_ascii_kw_prefix(tail, "and") {
                eval_media_condition(cond, vw, dpr)
            } else {
                false
            }
        }
    } else {
        eval_media_condition(rest, vw, dpr)
    };

    if negate { !res } else { res }
}

fn eval_media_condition(cond: &str, vw: f32, dpr: f32) -> bool {
    let s = cond.trim();
    if s.is_empty() {
        return true;
    }
    if let Some(inner) = strip_ascii_kw_prefix(s, "not") {
        return !eval_media_condition(inner, vw, dpr);
    }

    let or_parts = split_top_level_keyword(s, "or");
    if or_parts.len() > 1 {
        return or_parts.into_iter().any(|p| eval_media_condition(p, vw, dpr));
    }

    let and_parts = split_top_level_keyword(s, "and");
    if and_parts.len() > 1 {
        return and_parts
            .into_iter()
            .all(|p| eval_media_condition(p, vw, dpr));
    }

    if s.starts_with('(') && s.ends_with(')') {
        let inner = s[1..s.len() - 1].trim();
        // Nested condition (contains parens or logical keywords at top level)
        if inner.starts_with('(')
            || strip_ascii_kw_prefix(inner, "not").is_some()
            || split_top_level_keyword(inner, "and").len() > 1
            || split_top_level_keyword(inner, "or").len() > 1
        {
            return eval_media_condition(inner, vw, dpr);
        }
        return eval_media_feature(inner, vw, dpr);
    }

    false
}

fn eval_media_feature(feat: &str, vw: f32, dpr: f32) -> bool {
    if let Some((name, val)) = feat.split_once(':') {
        let k = name.trim().to_ascii_lowercase();
        let v = val.trim();
        return match k.as_str() {
            "min-width" => parse_css_length_px(v, vw).is_some_and(|px| vw + 1e-3 >= px),
            "max-width" => parse_css_length_px(v, vw).is_some_and(|px| vw <= px + 1e-3),
            "width" => parse_css_length_px(v, vw).is_some_and(|px| (vw - px).abs() < 1e-3),
            "min-resolution" => parse_resolution_dppx(v).is_some_and(|r| dpr + 1e-3 >= r),
            "max-resolution" => parse_resolution_dppx(v).is_some_and(|r| dpr <= r + 1e-3),
            "resolution" => parse_resolution_dppx(v).is_some_and(|r| (dpr - r).abs() < 1e-3),
            "-webkit-min-device-pixel-ratio" | "min-device-pixel-ratio" => v
                .parse::<f32>()
                .ok()
                .filter(|x| x.is_finite())
                .is_some_and(|r| dpr + 1e-3 >= r),
            "-webkit-max-device-pixel-ratio" | "max-device-pixel-ratio" => v
                .parse::<f32>()
                .ok()
                .filter(|x| x.is_finite())
                .is_some_and(|r| dpr <= r + 1e-3),
            "prefers-color-scheme" => v.eq_ignore_ascii_case("light"),
            "scripting" => v.eq_ignore_ascii_case("enabled"),
            _ => false,
        };
    }

    // Media Queries Level 4 range syntax: e.g. `width >= 600px` or `400px <= width <= 800px`.
    let tokens: Vec<&str> = feat.split_ascii_whitespace().collect();
    if tokens.len() == 3 {
        let (lhs, op, rhs) = (tokens[0], tokens[1], tokens[2]);
        if lhs.eq_ignore_ascii_case("width")
            && let Some(px) = parse_css_length_px(rhs, vw)
        {
            return cmp_op(vw, op, px);
        }
        if rhs.eq_ignore_ascii_case("width")
            && let Some(px) = parse_css_length_px(lhs, vw)
        {
            return cmp_op(px, op, vw);
        }
    } else if tokens.len() == 5
        && tokens[2].eq_ignore_ascii_case("width")
        && let (Some(l), Some(r)) = (
            parse_css_length_px(tokens[0], vw),
            parse_css_length_px(tokens[4], vw),
        )
    {
        return cmp_op(l, tokens[1], vw) && cmp_op(vw, tokens[3], r);
    }

    false
}

fn cmp_op(lhs: f32, op: &str, rhs: f32) -> bool {
    match op {
        ">=" => lhs + 1e-3 >= rhs,
        "<=" => lhs <= rhs + 1e-3,
        ">" => lhs > rhs + 1e-3,
        "<" => lhs + 1e-3 < rhs,
        "=" => (lhs - rhs).abs() < 1e-3,
        _ => false,
    }
}

fn parse_resolution_dppx(raw: &str) -> Option<f32> {
    let lower = raw.trim().to_ascii_lowercase();
    if let Some(num) = lower.strip_suffix("dppx") {
        return num.trim().parse::<f32>().ok().filter(|v| v.is_finite());
    }
    if let Some(num) = lower.strip_suffix('x') {
        return num.trim().parse::<f32>().ok().filter(|v| v.is_finite());
    }
    if let Some(num) = lower.strip_suffix("dpi") {
        return num
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite())
            .map(|d| d / 96.0);
    }
    if let Some(num) = lower.strip_suffix("dpcm") {
        return num
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite())
            .map(|d| d * 2.54 / 96.0);
    }
    None
}

fn strip_ascii_kw_prefix<'a>(s: &'a str, kw: &str) -> Option<&'a str> {
    let trimmed = s.trim_start();
    let head = trimmed.get(..kw.len())?;
    if !head.eq_ignore_ascii_case(kw) {
        return None;
    }
    let rest = &trimmed[kw.len()..];
    if rest.is_empty() || rest.starts_with(|c: char| c.is_ascii_whitespace() || c == '(') {
        Some(rest.trim_start())
    } else {
        None
    }
}

fn split_top_level_keyword<'a>(input: &'a str, kw: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut i = 0usize;

    while i < len {
        match bytes[i] {
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            _ if depth == 0 && i + kw.len() <= len => {
                let prev_ok = i == 0 || bytes[i - 1].is_ascii_whitespace() || bytes[i - 1] == b')';
                let next_idx = i + kw.len();
                let next_ok = next_idx == len
                    || bytes[next_idx].is_ascii_whitespace()
                    || bytes[next_idx] == b'(';
                if prev_ok
                    && next_ok
                    && input[i..next_idx].eq_ignore_ascii_case(kw)
                {
                    let seg = input[start..i].trim();
                    if !seg.is_empty() {
                        out.push(seg);
                    }
                    i = next_idx;
                    start = i;
                    continue;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }

    let tail = input[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_html;

    fn find_first_tag(dom: &DomArena, tag: TagId) -> NodeId {
        (0..dom.len())
            .map(|i| NodeId(i as u32))
            .find(|&id| dom.kind(id) == NodeKind::Element && dom.tag(id) == tag)
            .expect("expected element tag in DOM")
    }

    #[test]
    fn parse_srcset_handles_density_width_cdn_commas_and_data_uris() {
        let c1 = parse_srcset("hero-1x.jpg 1x, hero-2x.jpg 2x");
        assert_eq!(
            c1,
            vec![
                SrcsetCandidate {
                    url: "hero-1x.jpg".to_string(),
                    descriptor: SrcsetDescriptor::Density(1.0),
                },
                SrcsetCandidate {
                    url: "hero-2x.jpg".to_string(),
                    descriptor: SrcsetDescriptor::Density(2.0),
                },
            ]
        );

        let c2 = parse_srcset(
            "https://cdn.example.com/cdn-cgi/image/w=400,f=auto/pic.jpg 400w, \
             https://cdn.example.com/cdn-cgi/image/w=800,f=auto/pic.jpg 800w",
        );
        assert_eq!(c2.len(), 2);
        assert_eq!(
            c2[0],
            SrcsetCandidate {
                url: "https://cdn.example.com/cdn-cgi/image/w=400,f=auto/pic.jpg".to_string(),
                descriptor: SrcsetDescriptor::Width(400),
            }
        );
        assert_eq!(
            c2[1],
            SrcsetCandidate {
                url: "https://cdn.example.com/cdn-cgi/image/w=800,f=auto/pic.jpg".to_string(),
                descriptor: SrcsetDescriptor::Width(800),
            }
        );

        let c3 = parse_srcset(
            "data:image/png;base64,iVBORw0KGgo= 2x, data:image/png;base64,AAAA, fallback.png",
        );
        assert_eq!(c3.len(), 3);
        assert_eq!(
            c3[0],
            SrcsetCandidate {
                url: "data:image/png;base64,iVBORw0KGgo=".to_string(),
                descriptor: SrcsetDescriptor::Density(2.0),
            }
        );
        assert_eq!(
            c3[1],
            SrcsetCandidate {
                url: "data:image/png;base64,AAAA".to_string(),
                descriptor: SrcsetDescriptor::Density(1.0),
            }
        );
        assert_eq!(
            c3[2],
            SrcsetCandidate {
                url: "fallback.png".to_string(),
                descriptor: SrcsetDescriptor::Density(1.0),
            }
        );

        // Invalid descriptors are ignored without breaking remaining candidates.
        let c4 = parse_srcset("bad.jpg 0w, bad2.jpg -1x, bad3.jpg 100w 2x, good.jpg 1.5x");
        assert_eq!(
            c4,
            vec![SrcsetCandidate {
                url: "good.jpg".to_string(),
                descriptor: SrcsetDescriptor::Density(1.5),
            }]
        );
    }

    #[test]
    fn parse_sizes_evaluates_media_conditions_and_calc() {
        let sizes = "(max-width: 600px) 100vw, (min-width: 1200px) calc(50vw - 40px), 400px";
        assert!((parse_sizes(Some(sizes), 500.0) - 500.0).abs() < 0.01);
        assert!((parse_sizes(Some(sizes), 900.0) - 400.0).abs() < 0.01);
        assert!((parse_sizes(Some(sizes), 1200.0) - 560.0).abs() < 0.01);
        assert!((parse_sizes(None, 800.0) - 800.0).abs() < 0.01);

        // Nested calc() inside min()/max()/clamp() and vice versa
        assert!((parse_sizes(Some("min(calc(50vw - 20px), 400px)"), 1000.0) - 400.0).abs() < 0.01);
        assert!((parse_sizes(Some("min(calc(50vw - 20px), 400px)"), 600.0) - 280.0).abs() < 0.01);
        assert!(
            (parse_sizes(
                Some("max(calc(20vw + 10px), min(300px, calc(50vw - 50px)))"),
                1000.0
            ) - 300.0)
                .abs()
                < 0.01
        );
        assert!((parse_sizes(Some("calc(min(50vw, 400px) + 20px)"), 1000.0) - 420.0).abs() < 0.01);
        assert!(
            (parse_sizes(
                Some("(min-width: 800px) min(calc(50vw - 20px), 400px), 100vw"),
                1000.0
            ) - 400.0)
                .abs()
                < 0.01
        );
    }

    #[test]
    fn select_image_src_img_srcset_and_src_fallback() {
        let html = r#"<img src="fallback-1x.png" srcset="hi-2x.png 2x">"#;
        let doc = parse_html(html);
        let img = find_first_tag(&doc.dom, TagId::Img);
        assert_eq!(
            select_image_src(&doc.dom, img, 1024.0, 1.0).as_deref(),
            Some("fallback-1x.png")
        );
        assert_eq!(
            select_image_src(&doc.dom, img, 1024.0, 2.0).as_deref(),
            Some("hi-2x.png")
        );

        let html_w = r#"<img src="fb.jpg" srcset="sm.jpg 400w, md.jpg 800w, lg.jpg 1600w" sizes="(max-width: 600px) 100vw, 400px">"#;
        let doc_w = parse_html(html_w);
        let img_w = find_first_tag(&doc_w.dom, TagId::Img);
        // 400px viewport at 1x -> 400w
        assert_eq!(
            select_image_src(&doc_w.dom, img_w, 400.0, 1.0).as_deref(),
            Some("sm.jpg")
        );
        // 400px viewport at 2x -> 800w
        assert_eq!(
            select_image_src(&doc_w.dom, img_w, 400.0, 2.0).as_deref(),
            Some("md.jpg")
        );
        // 1200px viewport -> sizes=400px at 2x -> 800w
        assert_eq!(
            select_image_src(&doc_w.dom, img_w, 1200.0, 2.0).as_deref(),
            Some("md.jpg")
        );
    }

    #[test]
    fn select_image_src_picture_filters_unsupported_type_and_media() {
        let html = r#"
        <picture>
          <source type="image/avif" srcset="hero.avif">
          <source type="image/jxl" srcset="hero.jxl">
          <source media="(min-width: 800px)" type="image/webp" srcset="wide-1x.webp 1x, wide-2x.webp 2x">
          <source media="(max-width: 799px)" srcset="narrow.png">
          <img src="fallback.jpg" alt="hero">
          <source srcset="trailing-ignored.webp">
        </picture>"#;
        let doc = parse_html(html);
        let pic = find_first_tag(&doc.dom, TagId::Picture);
        let img = find_first_tag(&doc.dom, TagId::Img);

        // Wide viewport -> selects webp source with DPR matching
        assert_eq!(
            select_image_src(&doc.dom, img, 1024.0, 1.0).as_deref(),
            Some("wide-1x.webp")
        );
        assert_eq!(
            select_image_src(&doc.dom, pic, 1024.0, 2.0).as_deref(),
            Some("wide-2x.webp")
        );
        // Narrow viewport -> selects narrow.png
        assert_eq!(
            select_image_src(&doc.dom, img, 500.0, 1.0).as_deref(),
            Some("narrow.png")
        );

        // Only unsupported/non-matching sources -> falls back to <img> src (ignores trailing <source>)
        let html2 = r#"
        <picture>
          <source type="image/avif" srcset="hero.avif">
          <source media="(min-width: 1200px)" srcset="xl.webp">
          <img src="fallback.jpg">
          <source srcset="after-img.webp">
        </picture>"#;
        let doc2 = parse_html(html2);
        let img2 = find_first_tag(&doc2.dom, TagId::Img);
        assert_eq!(
            select_image_src(&doc2.dom, img2, 800.0, 1.0).as_deref(),
            Some("fallback.jpg")
        );
    }
}
