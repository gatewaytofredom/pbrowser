//! Minimal, zero-dependency SVG icon and logo software rasterizer.
//!
//! Supports common real-world web SVG icons & logos (GitHub Octicons, HN `y18.svg`,
//! Lobsters icons, Wikipedia logos, Rust Book toolbar icons):
//! - `<svg>` `viewBox`, `width`/`height`, aspect-ratio preserving fit (`1..=1024`)
//! - `<path d="...">` (`M/m`, `L/l`, `H/h`, `V/v`, `C/c`, `S/s`, `Q/q`, `T/t`, `A/a`, `Z/z`)
//! - `<rect>` (including `rx`/`ry`), `<circle>`, `<ellipse>`, `<polygon>`, `<polyline>`, `<line>`
//! - `<g>` inherited `fill`, `stroke`, `stroke-width`, `stroke-linecap`, `stroke-linejoin`,
//!   `fill-opacity`, `stroke-opacity`, `opacity`, `fill-rule`, `transform`, and inline `style="..."`
//! - `<defs>`, `<symbol>`, and `<use href="#id" / xlink:href="#id">` instancing (bounded recursion)
//! - `<linearGradient>` and `<radialGradient>` (`fill="url(#id)"` / `stroke="url(#id)"`,
//!   `gradientUnits`, `gradientTransform`, `spreadMethod`, `xlink:href` inheritance)
//! - Inline `<style>` CSS rules (`.class`, `tag.class`, `#id`, `tag` selectors)
//! - Colors: `#rgb`, `#rgba`, `#rrggbb`, `#rrggbbaa`, `rgb(...)`, `rgba(...)`, named colors,
//!   `none`, `transparent`, and `currentColor`
//! - 4x supersampled anti-aliased scanline polygon rasterizer with Porter-Duff source-over blending.

use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::f32::consts::TAU;
use std::hash::{Hash, Hasher};

use crate::rasterizer::PaintImage;

const MIN_DIM: u32 = 1;
const MAX_DIM: u32 = 1024;
const DEFAULT_DIM: u32 = 64;
const MAX_XML_DEPTH: usize = 64;
const MAX_USE_DEPTH: usize = 8;
const MAX_GRADIENT_INHERIT_DEPTH: usize = 8;
const FLATTEN_TOLERANCE: f32 = 0.25;
const MAX_FLATTEN_DEPTH: u8 = 10;
const KAPPA: f32 = 0.552_284_8;

/// Rasterizes an SVG document or `<svg>` fragment into an RGBA8 [`PaintImage`].
///
/// - When `target_w > 0 && target_h > 0`, fits the SVG `viewBox` (or intrinsic size)
///   into `(target_w, target_h)` preserving aspect ratio (`xMidYMid meet`), clamped to `1..=1024`.
/// - When `target_w == 0 && target_h == 0`, uses the SVG's intrinsic `width`/`height` or
///   `viewBox` dimensions (defaulting to `64x64`), clamped to `1..=1024`.
/// - When only one of `target_w` or `target_h` is 0, computes the other from the SVG's aspect ratio.
/// - `current_color` resolves CSS/SVG `currentColor` references.
/// Intrinsic `(width, height)` of an SVG document (CSS Images 3 / SVG 1.1 §5.3.2 sizing).
/// Absolute `width`/`height` attributes give the size directly. An omitted dimension is derived
/// from the viewBox aspect ratio. A percentage dimension is unknown, so no intrinsic size is
/// reported for it. `None` when the size cannot be determined.
pub fn svg_intrinsic_size(svg_xml: &str) -> Option<(f32, f32)> {
    let nodes = parse_svg_xml(svg_xml);
    let root = nodes.iter().find(|n| n.tag == "svg")?;
    let is_pct = |a: Option<&str>| a.is_some_and(|v| v.trim().ends_with('%'));
    let w_attr = root.attr("width");
    let h_attr = root.attr("height");
    let w_abs = w_attr.and_then(parse_svg_length).filter(|&v| v > 0.0);
    let h_abs = h_attr.and_then(parse_svg_length).filter(|&v| v > 0.0);
    let (w_pct, h_pct) = (is_pct(w_attr), is_pct(h_attr));
    let (vb_w, vb_h) = match root.attr("viewBox").and_then(parse_view_box) {
        Some((_, _, w, h)) if w > 0.0 && h > 0.0 => (w, h),
        _ => (0.0, 0.0),
    };
    let has_vb = vb_w > 0.0 && vb_h > 0.0;
    // A viewBox with a non-positive dimension is invalid and gives no ratio; an image with no
    // usable dimensions is zero-sized, so nothing is painted for it.
    if root.attr("viewBox").is_some() && !has_vb {
        return Some((0.0, 0.0));
    }
    match (w_abs, h_abs) {
        (Some(w), Some(h)) => Some((w, h)),
        (Some(w), None) if !h_pct && h_attr.is_none() && has_vb => Some((w, w * vb_h / vb_w)),
        (None, Some(h)) if !w_pct && w_attr.is_none() && has_vb => Some((h * vb_w / vb_h, h)),
        (None, None) if !w_pct && !h_pct && w_attr.is_none() && h_attr.is_none() && has_vb => {
            Some((vb_w, vb_h))
        }
        _ => None,
    }
}

const SVG_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;
const SVG_CACHE_MAX_ENTRIES: usize = 256;

#[derive(Clone, PartialEq, Eq, Hash)]
struct SvgCacheKey {
    hash: u64,
    len: usize,
    target_w: u32,
    target_h: u32,
    current_color: [u8; 4],
}

struct SvgCacheEntry {
    xml: String,
    image: Option<PaintImage>,
}

struct SvgCache {
    entries: HashMap<SvgCacheKey, SvgCacheEntry>,
    total_bytes: usize,
}

impl SvgCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            total_bytes: 0,
        }
    }
}

thread_local! {
    static SVG_CACHE: RefCell<SvgCache> = RefCell::new(SvgCache::new());
}

#[inline]
fn hash_svg_xml(svg_xml: &str) -> u64 {
    let mut h = DefaultHasher::new();
    svg_xml.hash(&mut h);
    h.finish()
}

pub fn rasterize_svg(
    svg_xml: &str,
    target_w: u32,
    target_h: u32,
    current_color: [u8; 4],
) -> Option<PaintImage> {
    let key = SvgCacheKey {
        hash: hash_svg_xml(svg_xml),
        len: svg_xml.len(),
        target_w,
        target_h,
        current_color,
    };
    if let Some(cached) = SVG_CACHE.with(|cell| {
        let cache = cell.borrow();
        cache
            .entries
            .get(&key)
            .filter(|e| e.xml == svg_xml)
            .map(|e| e.image.clone())
    }) {
        return cached;
    }

    let result = rasterize_svg_uncached(svg_xml, target_w, target_h, current_color);
    let entry_bytes = svg_xml.len()
        + result.as_ref().map_or(0, |img| img.rgba.len());
    if entry_bytes <= 2 * 1024 * 1024 {
        SVG_CACHE.with(|cell| {
            let mut cache = cell.borrow_mut();
            if cache.entries.len() >= SVG_CACHE_MAX_ENTRIES
                || cache.total_bytes.saturating_add(entry_bytes) > SVG_CACHE_MAX_BYTES
            {
                cache.entries.clear();
                cache.total_bytes = 0;
            }
            cache.total_bytes += entry_bytes;
            cache.entries.insert(
                key,
                SvgCacheEntry {
                    xml: svg_xml.to_string(),
                    image: result.clone(),
                },
            );
        });
    }
    result
}

fn rasterize_svg_uncached(
    svg_xml: &str,
    target_w: u32,
    target_h: u32,
    current_color: [u8; 4],
) -> Option<PaintImage> {
    let nodes = parse_svg_xml(svg_xml);
    let root_idx = nodes.iter().position(|n| n.tag == "svg")?;
    let root = &nodes[root_idx];

    let attr_w = root.attr("width").and_then(parse_svg_length);
    let attr_h = root.attr("height").and_then(parse_svg_length);
    let view_box = root.attr("viewBox").and_then(parse_view_box);

    let (vb_x, vb_y, vb_w, vb_h) = match view_box {
        Some((x, y, w, h)) if w > 0.0 && h > 0.0 => (x, y, w, h),
        _ => {
            // Without a viewBox the user coordinate system is the viewport, i.e. the concrete
            // size the image is drawn at (`target_*`). Intrinsic `width`/`height` only size the
            // image; they must not shrink the viewport the content is laid out in.
            let fallback_w = if target_w > 0 { target_w as f32 } else { DEFAULT_DIM as f32 };
            let fallback_h = if target_h > 0 { target_h as f32 } else { DEFAULT_DIM as f32 };
            let w = if target_w > 0 { fallback_w } else { attr_w.filter(|&v| v > 0.0).unwrap_or(fallback_w) };
            let h = if target_h > 0 { fallback_h } else { attr_h.filter(|&v| v > 0.0).unwrap_or(fallback_h) };
            (0.0, 0.0, w, h)
        }
    };

    let intrinsic_w = attr_w.filter(|&v| v > 0.0).unwrap_or(vb_w);
    let intrinsic_h = attr_h.filter(|&v| v > 0.0).unwrap_or(vb_h);
    let aspect = if vb_h > 0.0 { vb_w / vb_h } else { 1.0 };

    let (out_w, out_h) = resolve_target_dimensions(
        target_w,
        target_h,
        intrinsic_w,
        intrinsic_h,
        aspect,
    );

    let preserve_none = root
        .attr("preserveAspectRatio")
        .is_some_and(|v| v.trim().starts_with("none"));

    let (scale_a, scale_d, offset_x, offset_y) = if preserve_none {
        let sx = out_w as f32 / vb_w;
        let sy = out_h as f32 / vb_h;
        (sx, sy, -vb_x * sx, -vb_y * sy)
    } else {
        let scale_x = out_w as f32 / vb_w;
        let scale_y = out_h as f32 / vb_h;
        let scale = scale_x.min(scale_y);
        let ox = (out_w as f32 - vb_w * scale) * 0.5 - vb_x * scale;
        let oy = (out_h as f32 - vb_h * scale) * 0.5 - vb_y * scale;
        (scale, scale, ox, oy)
    };

    let root_transform = Transform2D {
        a: scale_a,
        b: 0.0,
        c: 0.0,
        d: scale_d,
        e: offset_x,
        f: offset_y,
    };

    let ctx = SvgContext::build(&nodes, vb_w, vb_h, current_color);
    let mut canvas = Canvas::new(out_w, out_h);
    let base_style = StyleState::default_with_transform(root_transform);
    render_node(&ctx, root_idx, &base_style, current_color, &mut canvas, 0, 0);

    Some(PaintImage {
        width: out_w,
        height: out_h,
        rgba: canvas.rgba,
        svg_source: None,
    })
}

/// Rasterizes a visible `[src_x, src_y, out_w, out_h]` window of an SVG scaled to `(tile_w, tile_h)`.
/// Avoids clamping/squishing oversized SVGs (e.g. `width="20000"`) when only a small sprite
/// region is visible.
#[allow(clippy::too_many_arguments)]
pub fn rasterize_svg_region(
    svg_xml: &str,
    tile_w: f32,
    tile_h: f32,
    src_x: f32,
    src_y: f32,
    out_w: u32,
    out_h: u32,
    current_color: [u8; 4],
) -> Option<PaintImage> {
    if tile_w <= 0.0 || tile_h <= 0.0 || out_w == 0 || out_h == 0 {
        return None;
    }
    let nodes = parse_svg_xml(svg_xml);
    let root_idx = nodes.iter().position(|n| n.tag == "svg")?;
    let root = &nodes[root_idx];

    let attr_w = root.attr("width").and_then(parse_svg_length);
    let attr_h = root.attr("height").and_then(parse_svg_length);
    let view_box = root.attr("viewBox").and_then(parse_view_box);

    let (vb_x, vb_y, vb_w, vb_h) = match view_box {
        Some((x, y, w, h)) if w > 0.0 && h > 0.0 => (x, y, w, h),
        _ => {
            let fallback_w = if tile_w > 0.0 { tile_w } else { DEFAULT_DIM as f32 };
            let fallback_h = if tile_h > 0.0 { tile_h } else { DEFAULT_DIM as f32 };
            let w = attr_w.filter(|&v| v > 0.0).unwrap_or(fallback_w);
            let h = attr_h.filter(|&v| v > 0.0).unwrap_or(fallback_h);
            (0.0, 0.0, w, h)
        }
    };

    let preserve_none = root
        .attr("preserveAspectRatio")
        .is_some_and(|v| v.trim().starts_with("none"));

    let (scale_a, scale_d, offset_x, offset_y) = if preserve_none {
        let sx = tile_w / vb_w;
        let sy = tile_h / vb_h;
        (sx, sy, -vb_x * sx - src_x, -vb_y * sy - src_y)
    } else {
        let scale_x = tile_w / vb_w;
        let scale_y = tile_h / vb_h;
        let scale = scale_x.min(scale_y);
        let ox = (tile_w - vb_w * scale) * 0.5 - vb_x * scale - src_x;
        let oy = (tile_h - vb_h * scale) * 0.5 - vb_y * scale - src_y;
        (scale, scale, ox, oy)
    };

    let cw = out_w.clamp(MIN_DIM, MAX_DIM);
    let ch = out_h.clamp(MIN_DIM, MAX_DIM);
    let root_transform = Transform2D {
        a: scale_a,
        b: 0.0,
        c: 0.0,
        d: scale_d,
        e: offset_x,
        f: offset_y,
    };

    let ctx = SvgContext::build(&nodes, vb_w, vb_h, current_color);
    let mut canvas = Canvas::new(cw, ch);
    let base_style = StyleState::default_with_transform(root_transform);
    render_node(&ctx, root_idx, &base_style, current_color, &mut canvas, 0, 0);

    Some(PaintImage {
        width: cw,
        height: ch,
        rgba: canvas.rgba,
        svg_source: None,
    })
}

fn resolve_target_dimensions(
    target_w: u32,
    target_h: u32,
    intrinsic_w: f32,
    intrinsic_h: f32,
    aspect: f32,
) -> (u32, u32) {
    match (target_w, target_h) {
        (w, h) if w > 0 && h > 0 => (w.clamp(MIN_DIM, MAX_DIM), h.clamp(MIN_DIM, MAX_DIM)),
        (w, 0) if w > 0 => {
            let cw = w.clamp(MIN_DIM, MAX_DIM);
            let ch = ((cw as f32 / aspect.max(1e-4)).round() as u32).clamp(MIN_DIM, MAX_DIM);
            (cw, ch)
        }
        (0, h) if h > 0 => {
            let ch = h.clamp(MIN_DIM, MAX_DIM);
            let cw = ((ch as f32 * aspect.max(1e-4)).round() as u32).clamp(MIN_DIM, MAX_DIM);
            (cw, ch)
        }
        _ => {
            let mut w = intrinsic_w.max(1.0);
            let mut h = intrinsic_h.max(1.0);
            if w > MAX_DIM as f32 || h > MAX_DIM as f32 {
                let s = (MAX_DIM as f32 / w).min(MAX_DIM as f32 / h);
                w *= s;
                h *= s;
            }
            (
                (w.round() as u32).clamp(MIN_DIM, MAX_DIM),
                (h.round() as u32).clamp(MIN_DIM, MAX_DIM),
            )
        }
    }
}

// ---------------------------------------------------------------------------
// Minimal XML parser for SVG
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct XmlNode {
    tag: String,
    attrs: Vec<(String, String)>,
    children: Vec<usize>,
    text: String,
}

impl XmlNode {
    fn attr(&self, name: &str) -> Option<&str> {
        // Last attribute wins if duplicated; case-sensitive first, then ASCII-insensitive fallback.
        for (k, v) in self.attrs.iter().rev() {
            if k == name {
                return Some(v.as_str());
            }
        }
        for (k, v) in self.attrs.iter().rev() {
            if k.eq_ignore_ascii_case(name) {
                return Some(v.as_str());
            }
        }
        None
    }
}

fn parse_svg_xml(input: &str) -> Vec<XmlNode> {
    let s = input.strip_prefix('\u{FEFF}').unwrap_or(input);
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    let mut nodes: Vec<XmlNode> = Vec::new();
    let mut stack: Vec<usize> = Vec::new();

    while i < len {
        // Advance to next '<', capturing text content for `<style>` elements.
        let text_start = i;
        while i < len && bytes[i] != b'<' {
            i += 1;
        }
        if i > text_start
            && let Some(&parent_idx) = stack.last()
            && nodes[parent_idx].tag == "style"
        {
            nodes[parent_idx].text.push_str(&s[text_start..i]);
        }
        if i >= len {
            break;
        }
        i += 1; // skip '<'
        if i >= len {
            break;
        }

        // Comment: <!-- ... -->
        if bytes[i..].starts_with(b"!--") {
            i += 3;
            while i + 2 < len && &bytes[i..i + 3] != b"-->" {
                i += 1;
            }
            i = (i + 3).min(len);
            continue;
        }

        // CDATA: <![CDATA[ ... ]]>
        if bytes[i..].starts_with(b"![CDATA[") {
            i += 8;
            let cdata_start = i;
            while i + 2 < len && &bytes[i..i + 3] != b"]]>" {
                i += 1;
            }
            if i > cdata_start
                && let Some(&parent_idx) = stack.last()
                && nodes[parent_idx].tag == "style"
            {
                nodes[parent_idx].text.push_str(&s[cdata_start..i]);
            }
            i = (i + 3).min(len);
            continue;
        }

        // Processing instruction <? ... ?>
        if bytes[i] == b'?' {
            i += 1;
            while i + 1 < len && &bytes[i..i + 2] != b"?>" {
                i += 1;
            }
            i = (i + 2).min(len);
            continue;
        }

        // DOCTYPE or other declaration <! ... >
        if bytes[i] == b'!' {
            i += 1;
            let mut bracket_depth = 0u32;
            while i < len {
                match bytes[i] {
                    b'[' => bracket_depth += 1,
                    b']' => bracket_depth = bracket_depth.saturating_sub(1),
                    b'>' if bracket_depth == 0 => {
                        i += 1;
                        break;
                    }
                    _ => {}
                }
                i += 1;
            }
            continue;
        }

        // Closing tag </tag>
        if bytes[i] == b'/' {
            i += 1;
            let name_start = i;
            while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                i += 1;
            }
            let close_name = normalize_tag_name(&s[name_start..i]);
            while i < len && bytes[i] != b'>' {
                i += 1;
            }
            if i < len {
                i += 1;
            }
            if let Some(pos) = stack.iter().rposition(|&idx| nodes[idx].tag == close_name) {
                stack.truncate(pos);
            }
            continue;
        }

        // Opening or self-closing tag <tag attr="val" ...>
        let name_start = i;
        while i < len
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'>'
            && bytes[i] != b'/'
        {
            i += 1;
        }
        if name_start == i {
            continue;
        }
        let tag = normalize_tag_name(&s[name_start..i]);

        let mut attrs = Vec::new();
        let mut self_closing = false;

        loop {
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= len {
                break;
            }
            if bytes[i] == b'>' {
                i += 1;
                break;
            }
            if bytes[i] == b'/' {
                self_closing = true;
                i += 1;
                if i < len && bytes[i] == b'>' {
                    i += 1;
                }
                break;
            }

            // Attribute name
            let attr_start = i;
            while i < len
                && !bytes[i].is_ascii_whitespace()
                && bytes[i] != b'='
                && bytes[i] != b'>'
                && bytes[i] != b'/'
            {
                i += 1;
            }
            if attr_start == i {
                i += 1;
                continue;
            }
            let attr_name = s[attr_start..i].to_string();

            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }

            let attr_val = if i < len && bytes[i] == b'=' {
                i += 1;
                while i < len && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                if i < len && (bytes[i] == b'"' || bytes[i] == b'\'') {
                    let quote = bytes[i];
                    i += 1;
                    let val_start = i;
                    while i < len && bytes[i] != quote {
                        i += 1;
                    }
                    let val = unescape_xml_entities(&s[val_start..i]);
                    if i < len {
                        i += 1;
                    }
                    val
                } else {
                    let val_start = i;
                    while i < len
                        && !bytes[i].is_ascii_whitespace()
                        && bytes[i] != b'>'
                        && bytes[i] != b'/'
                    {
                        i += 1;
                    }
                    unescape_xml_entities(&s[val_start..i])
                }
            } else {
                String::new()
            };

            attrs.push((attr_name, attr_val));
        }

        let idx = nodes.len();
        nodes.push(XmlNode {
            tag,
            attrs,
            children: Vec::new(),
            text: String::new(),
        });

        if let Some(&parent_idx) = stack.last() {
            nodes[parent_idx].children.push(idx);
        }

        if !self_closing && stack.len() < MAX_XML_DEPTH {
            stack.push(idx);
        }
    }

    nodes
}

fn normalize_tag_name(raw: &str) -> String {
    let local = raw.rsplit(':').next().unwrap_or(raw);
    local.to_ascii_lowercase()
}

fn unescape_xml_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    s.replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

// ---------------------------------------------------------------------------
// Document context: IDs, `<style>` rules, and gradients
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GradientUnits {
    ObjectBoundingBox,
    UserSpaceOnUse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpreadMethod {
    Pad,
    Reflect,
    Repeat,
}

#[derive(Debug, Clone, Copy)]
struct GradientStop {
    offset: f32,
    color: [u8; 4],
}

#[derive(Debug, Clone)]
enum GradientKind {
    Linear {
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
    },
    Radial {
        cx: f32,
        cy: f32,
        r: f32,
        fx: f32,
        fy: f32,
    },
}

#[derive(Debug, Clone)]
struct Gradient {
    kind: GradientKind,
    units: GradientUnits,
    transform: Transform2D,
    spread: SpreadMethod,
    stops: Vec<GradientStop>,
}

#[derive(Debug, Clone)]
enum RawGradientKind {
    Linear {
        x1: Option<String>,
        y1: Option<String>,
        x2: Option<String>,
        y2: Option<String>,
    },
    Radial {
        cx: Option<String>,
        cy: Option<String>,
        r: Option<String>,
        fx: Option<String>,
        fy: Option<String>,
    },
}

#[derive(Debug, Clone)]
struct RawGradient {
    kind: RawGradientKind,
    units: Option<GradientUnits>,
    transform: Option<Transform2D>,
    spread: Option<SpreadMethod>,
    stops: Vec<GradientStop>,
    href: Option<String>,
}

#[derive(Debug, Clone)]
enum StyleSelector {
    Tag(String),
    Class(String),
    TagClass(String, String),
    Id(String),
}

impl StyleSelector {
    fn specificity(&self) -> u8 {
        match self {
            StyleSelector::Tag(_) => 1,
            StyleSelector::Class(_) => 10,
            StyleSelector::TagClass(_, _) => 11,
            StyleSelector::Id(_) => 100,
        }
    }

    fn matches(&self, node: &XmlNode) -> bool {
        match self {
            StyleSelector::Tag(t) => node.tag == *t,
            StyleSelector::Class(c) => node_has_class(node, c),
            StyleSelector::TagClass(t, c) => node.tag == *t && node_has_class(node, c),
            StyleSelector::Id(id) => node.attr("id").is_some_and(|nid| nid.trim() == id),
        }
    }
}

fn node_has_class(node: &XmlNode, class_name: &str) -> bool {
    node.attr("class")
        .is_some_and(|classes| classes.split_ascii_whitespace().any(|c| c == class_name))
}

#[derive(Debug, Clone)]
struct StyleRule {
    selector: StyleSelector,
    decls: Vec<(String, String)>,
}

struct SvgContext<'a> {
    /// ViewBox size: the basis for percentage lengths such as `width="100%"`.
    vb_w: f32,
    vb_h: f32,
    nodes: &'a [XmlNode],
    by_id: HashMap<String, usize>,
    gradients: Vec<Gradient>,
    gradient_ids: HashMap<String, usize>,
    style_rules: Vec<StyleRule>,
}

impl<'a> SvgContext<'a> {
    fn build(nodes: &'a [XmlNode], vb_w: f32, vb_h: f32, current_color: [u8; 4]) -> Self {
        let mut by_id = HashMap::new();
        let mut raw_grads: HashMap<String, RawGradient> = HashMap::new();
        let mut grad_order: Vec<String> = Vec::new();
        let mut style_rules = Vec::new();

        for (idx, node) in nodes.iter().enumerate() {
            if let Some(id) = node.attr("id").map(str::trim).filter(|s| !s.is_empty()) {
                by_id.entry(id.to_string()).or_insert(idx);
            }
            match node.tag.as_str() {
                "style" => {
                    if !node.text.is_empty() {
                        parse_svg_style_sheet(&node.text, &mut style_rules);
                    }
                }
                "lineargradient" | "radialgradient" => {
                    if let Some(id) = node.attr("id").map(str::trim).filter(|s| !s.is_empty()) {
                        let raw = parse_raw_gradient(nodes, node, current_color);
                        if !raw_grads.contains_key(id) {
                            grad_order.push(id.to_string());
                        }
                        raw_grads.insert(id.to_string(), raw);
                    }
                }
                _ => {}
            }
        }

        // Stable-sort rules by specificity so Tag < Class < TagClass < Id while preserving source order.
        style_rules.sort_by_key(|r| r.selector.specificity());

        let mut gradients = Vec::with_capacity(grad_order.len());
        let mut gradient_ids = HashMap::with_capacity(grad_order.len());
        for id in grad_order {
            if let Some(resolved) = resolve_gradient(&id, &raw_grads, vb_w, vb_h) {
                let g_idx = gradients.len();
                gradients.push(resolved);
                gradient_ids.insert(id, g_idx);
            }
        }

        Self {
            vb_w,
            vb_h,
            nodes,
            by_id,
            gradients,
            gradient_ids,
            style_rules,
        }
    }
}

fn parse_svg_style_sheet(css: &str, out: &mut Vec<StyleRule>) {
    // Strip /* ... */ comments.
    let mut cleaned = String::with_capacity(css.len());
    let bytes = css.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else {
            let ch = css[i..].chars().next().unwrap();
            cleaned.push(ch);
            i += ch.len_utf8();
        }
    }

    for block in cleaned.split('}') {
        let Some((sel_part, decl_part)) = block.split_once('{') else {
            continue;
        };
        let mut decls = Vec::new();
        for decl in decl_part.split(';') {
            let Some((k, v)) = decl.split_once(':') else {
                continue;
            };
            let key = k.trim();
            let val = v.trim();
            let val = val
                .strip_suffix("!important")
                .or_else(|| val.strip_suffix("!IMPORTANT"))
                .unwrap_or(val)
                .trim();
            if !key.is_empty() && !val.is_empty() {
                decls.push((key.to_string(), val.to_string()));
            }
        }
        if decls.is_empty() {
            continue;
        }
        for raw_sel in sel_part.split(',') {
            let sel = raw_sel.trim();
            if sel.is_empty()
                || sel.starts_with('@')
                || sel.contains(|c: char| c.is_ascii_whitespace() || matches!(c, '>' | '+' | '~' | ':' | '['))
            {
                continue;
            }
            let parsed = if let Some(cls) = sel.strip_prefix('.') {
                if !cls.is_empty() && !cls.contains('.') && !cls.contains('#') {
                    Some(StyleSelector::Class(cls.to_string()))
                } else {
                    None
                }
            } else if let Some(id) = sel.strip_prefix('#') {
                if !id.is_empty() && !id.contains('.') && !id.contains('#') {
                    Some(StyleSelector::Id(id.to_string()))
                } else {
                    None
                }
            } else if let Some((tag, cls)) = sel.split_once('.') {
                if !tag.is_empty() && !cls.is_empty() && !cls.contains('.') && !cls.contains('#') {
                    Some(StyleSelector::TagClass(
                        tag.to_ascii_lowercase(),
                        cls.to_string(),
                    ))
                } else {
                    None
                }
            } else if !sel.contains('#') {
                Some(StyleSelector::Tag(sel.to_ascii_lowercase()))
            } else {
                None
            };

            if let Some(selector) = parsed {
                out.push(StyleRule {
                    selector,
                    decls: decls.clone(),
                });
            }
        }
    }
}

fn parse_raw_gradient(nodes: &[XmlNode], node: &XmlNode, current_color: [u8; 4]) -> RawGradient {
    let units = node.attr("gradientUnits").and_then(|v| {
        let t = v.trim();
        if t.eq_ignore_ascii_case("userSpaceOnUse") {
            Some(GradientUnits::UserSpaceOnUse)
        } else if t.eq_ignore_ascii_case("objectBoundingBox") {
            Some(GradientUnits::ObjectBoundingBox)
        } else {
            None
        }
    });
    let transform = node.attr("gradientTransform").map(parse_transform);
    let spread = node.attr("spreadMethod").and_then(|v| {
        let t = v.trim();
        if t.eq_ignore_ascii_case("reflect") {
            Some(SpreadMethod::Reflect)
        } else if t.eq_ignore_ascii_case("repeat") {
            Some(SpreadMethod::Repeat)
        } else if t.eq_ignore_ascii_case("pad") {
            Some(SpreadMethod::Pad)
        } else {
            None
        }
    });
    let href = node
        .attr("href")
        .or_else(|| node.attr("xlink:href"))
        .and_then(|h| h.trim().strip_prefix('#'))
        .map(str::to_string);

    let mut stops = Vec::new();
    for &child_idx in &node.children {
        let child = &nodes[child_idx];
        if child.tag != "stop" {
            continue;
        }
        let offset = child
            .attr("offset")
            .and_then(parse_opacity)
            .unwrap_or(0.0)
            .clamp(0.0, 1.0);
        let mut color = [0u8, 0, 0, 255];
        let mut stop_opacity = 1.0f32;

        if let Some(sc) = child.attr("stop-color")
            && let Some(c) = parse_stop_color(sc, current_color)
        {
            color = c;
        }
        if let Some(so) = child.attr("stop-opacity").and_then(parse_opacity) {
            stop_opacity = so;
        }
        if let Some(style_str) = child.attr("style") {
            for decl in style_str.split(';') {
                if let Some((k, v)) = decl.split_once(':') {
                    let key = k.trim();
                    let val = v.trim();
                    if key.eq_ignore_ascii_case("stop-color") {
                        if let Some(c) = parse_stop_color(val, current_color) {
                            color = c;
                        }
                    } else if key.eq_ignore_ascii_case("stop-opacity")
                        && let Some(so) = parse_opacity(val)
                    {
                        stop_opacity = so;
                    }
                }
            }
        }
        color[3] = ((color[3] as f32) * stop_opacity).round().clamp(0.0, 255.0) as u8;
        stops.push(GradientStop { offset, color });
    }
    stops.sort_by(|a, b| a.offset.total_cmp(&b.offset));

    let kind = if node.tag == "radialgradient" {
        RawGradientKind::Radial {
            cx: node.attr("cx").map(str::to_string),
            cy: node.attr("cy").map(str::to_string),
            r: node.attr("r").map(str::to_string),
            fx: node.attr("fx").map(str::to_string),
            fy: node.attr("fy").map(str::to_string),
        }
    } else {
        RawGradientKind::Linear {
            x1: node.attr("x1").map(str::to_string),
            y1: node.attr("y1").map(str::to_string),
            x2: node.attr("x2").map(str::to_string),
            y2: node.attr("y2").map(str::to_string),
        }
    };

    RawGradient {
        kind,
        units,
        transform,
        spread,
        stops,
        href,
    }
}

fn parse_stop_color(s: &str, current_color: [u8; 4]) -> Option<[u8; 4]> {
    let t = s.trim();
    if t.eq_ignore_ascii_case("currentColor") {
        return Some(current_color);
    }
    if t.eq_ignore_ascii_case("transparent") {
        return Some([0, 0, 0, 0]);
    }
    parse_color(t)
}

fn parse_gradient_coord(s: &str, units: GradientUnits, ref_size: f32) -> Option<f32> {
    let t = s.trim();
    if let Some(pct) = t.strip_suffix('%') {
        let frac = pct.trim().parse::<f32>().ok()? / 100.0;
        Some(match units {
            GradientUnits::UserSpaceOnUse => frac * ref_size,
            GradientUnits::ObjectBoundingBox => frac,
        })
    } else {
        parse_svg_length(t)
    }
}

fn resolve_gradient(
    id: &str,
    raw_grads: &HashMap<String, RawGradient>,
    vb_w: f32,
    vb_h: f32,
) -> Option<Gradient> {
    let first = raw_grads.get(id)?;
    let is_radial = matches!(first.kind, RawGradientKind::Radial { .. });

    let mut units = None;
    let mut transform = None;
    let mut spread = None;
    let mut stops: Vec<GradientStop> = Vec::new();
    let mut x1 = None;
    let mut y1 = None;
    let mut x2 = None;
    let mut y2 = None;
    let mut cx = None;
    let mut cy = None;
    let mut r = None;
    let mut fx = None;
    let mut fy = None;

    let mut cur_id = Some(id);
    let mut depth = 0;
    while let Some(cid) = cur_id {
        if depth >= MAX_GRADIENT_INHERIT_DEPTH {
            break;
        }
        depth += 1;
        let Some(g) = raw_grads.get(cid) else {
            break;
        };
        if units.is_none() {
            units = g.units;
        }
        if transform.is_none() {
            transform = g.transform;
        }
        if spread.is_none() {
            spread = g.spread;
        }
        if stops.is_empty() && !g.stops.is_empty() {
            stops = g.stops.clone();
        }
        match &g.kind {
            RawGradientKind::Linear {
                x1: gx1,
                y1: gy1,
                x2: gx2,
                y2: gy2,
            } => {
                if x1.is_none() {
                    x1 = gx1.clone();
                }
                if y1.is_none() {
                    y1 = gy1.clone();
                }
                if x2.is_none() {
                    x2 = gx2.clone();
                }
                if y2.is_none() {
                    y2 = gy2.clone();
                }
            }
            RawGradientKind::Radial {
                cx: gcx,
                cy: gcy,
                r: gr,
                fx: gfx,
                fy: gfy,
            } => {
                if cx.is_none() {
                    cx = gcx.clone();
                }
                if cy.is_none() {
                    cy = gcy.clone();
                }
                if r.is_none() {
                    r = gr.clone();
                }
                if fx.is_none() {
                    fx = gfx.clone();
                }
                if fy.is_none() {
                    fy = gfy.clone();
                }
            }
        }
        cur_id = g.href.as_deref();
    }

    if stops.is_empty() {
        return None;
    }

    let units = units.unwrap_or(GradientUnits::ObjectBoundingBox);
    let transform = transform.unwrap_or(Transform2D::IDENTITY);
    let spread = spread.unwrap_or(SpreadMethod::Pad);
    let ref_diag = ((vb_w * vb_w + vb_h * vb_h) * 0.5).sqrt().max(1.0);

    let kind = if is_radial {
        let def_half = match units {
            GradientUnits::ObjectBoundingBox => 0.5,
            GradientUnits::UserSpaceOnUse => 0.5 * vb_w,
        };
        let def_half_y = match units {
            GradientUnits::ObjectBoundingBox => 0.5,
            GradientUnits::UserSpaceOnUse => 0.5 * vb_h,
        };
        let def_r = match units {
            GradientUnits::ObjectBoundingBox => 0.5,
            GradientUnits::UserSpaceOnUse => 0.5 * ref_diag,
        };
        let rcx = cx
            .as_deref()
            .and_then(|s| parse_gradient_coord(s, units, vb_w))
            .unwrap_or(def_half);
        let rcy = cy
            .as_deref()
            .and_then(|s| parse_gradient_coord(s, units, vb_h))
            .unwrap_or(def_half_y);
        let rr = r
            .as_deref()
            .and_then(|s| parse_gradient_coord(s, units, ref_diag))
            .unwrap_or(def_r)
            .max(0.0);
        let rfx = fx
            .as_deref()
            .and_then(|s| parse_gradient_coord(s, units, vb_w))
            .unwrap_or(rcx);
        let rfy = fy
            .as_deref()
            .and_then(|s| parse_gradient_coord(s, units, vb_h))
            .unwrap_or(rcy);
        GradientKind::Radial {
            cx: rcx,
            cy: rcy,
            r: rr,
            fx: rfx,
            fy: rfy,
        }
    } else {
        let def_x2 = match units {
            GradientUnits::ObjectBoundingBox => 1.0,
            GradientUnits::UserSpaceOnUse => vb_w,
        };
        let lx1 = x1
            .as_deref()
            .and_then(|s| parse_gradient_coord(s, units, vb_w))
            .unwrap_or(0.0);
        let ly1 = y1
            .as_deref()
            .and_then(|s| parse_gradient_coord(s, units, vb_h))
            .unwrap_or(0.0);
        let lx2 = x2
            .as_deref()
            .and_then(|s| parse_gradient_coord(s, units, vb_w))
            .unwrap_or(def_x2);
        let ly2 = y2
            .as_deref()
            .and_then(|s| parse_gradient_coord(s, units, vb_h))
            .unwrap_or(0.0);
        GradientKind::Linear {
            x1: lx1,
            y1: ly1,
            x2: lx2,
            y2: ly2,
        }
    };

    Some(Gradient {
        kind,
        units,
        transform,
        spread,
        stops,
    })
}

// ---------------------------------------------------------------------------
// Style, Paint, Transform
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Paint {
    None,
    Color([u8; 4]),
    Gradient(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FillRule {
    NonZero,
    EvenOdd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineCap {
    Butt,
    Round,
    Square,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineJoin {
    Miter,
    Round,
    Bevel,
}

#[derive(Debug, Clone, Copy)]
struct Transform2D {
    a: f32,
    b: f32,
    c: f32,
    d: f32,
    e: f32,
    f: f32,
}

impl Transform2D {
    const IDENTITY: Self = Self {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        e: 0.0,
        f: 0.0,
    };

    fn mul(self, rhs: Self) -> Self {
        Self {
            a: self.a * rhs.a + self.c * rhs.b,
            b: self.b * rhs.a + self.d * rhs.b,
            c: self.a * rhs.c + self.c * rhs.d,
            d: self.b * rhs.c + self.d * rhs.d,
            e: self.a * rhs.e + self.c * rhs.f + self.e,
            f: self.b * rhs.e + self.d * rhs.f + self.f,
        }
    }

    fn apply(self, x: f32, y: f32) -> (f32, f32) {
        (
            self.a * x + self.c * y + self.e,
            self.b * x + self.d * y + self.f,
        )
    }

    fn avg_scale(self) -> f32 {
        let sx = self.a.hypot(self.b);
        let sy = self.c.hypot(self.d);
        0.5 * (sx + sy)
    }

    fn inverse(self) -> Option<Self> {
        let det = self.a * self.d - self.b * self.c;
        if det.abs() < 1e-12 {
            return None;
        }
        let inv_det = 1.0 / det;
        Some(Self {
            a: self.d * inv_det,
            b: -self.b * inv_det,
            c: -self.c * inv_det,
            d: self.a * inv_det,
            e: (self.c * self.f - self.d * self.e) * inv_det,
            f: (self.b * self.e - self.a * self.f) * inv_det,
        })
    }
}

#[derive(Debug, Clone, Copy)]
struct StyleState {
    fill: Paint,
    stroke: Paint,
    stroke_width: f32,
    fill_opacity: f32,
    stroke_opacity: f32,
    opacity: f32,
    fill_rule: FillRule,
    stroke_linecap: LineCap,
    stroke_linejoin: LineJoin,
    transform: Transform2D,
    display_none: bool,
}

impl StyleState {
    fn default_with_transform(transform: Transform2D) -> Self {
        Self {
            fill: Paint::Color([0, 0, 0, 255]),
            stroke: Paint::None,
            stroke_width: 1.0,
            fill_opacity: 1.0,
            stroke_opacity: 1.0,
            opacity: 1.0,
            fill_rule: FillRule::NonZero,
            stroke_linecap: LineCap::Butt,
            stroke_linejoin: LineJoin::Miter,
            transform,
            display_none: false,
        }
    }

    fn apply_node(&self, node: &XmlNode, ctx: &SvgContext<'_>, current_color: [u8; 4]) -> Self {
        let mut next = *self;
        let mut local_opacity: Option<f32> = None;

        // 1. Presentation attributes (lowest specificity).
        for (k, v) in &node.attrs {
            if k.eq_ignore_ascii_case("style") {
                continue;
            }
            next.apply_property(k, v, current_color, &ctx.gradient_ids, &mut local_opacity);
        }

        // 2. Inline `<style>` rules (sorted by specificity: tag < class < tag.class < id).
        for rule in &ctx.style_rules {
            if rule.selector.matches(node) {
                for (k, v) in &rule.decls {
                    next.apply_property(
                        k,
                        v,
                        current_color,
                        &ctx.gradient_ids,
                        &mut local_opacity,
                    );
                }
            }
        }

        // 3. Inline `style="..."` declarations (highest specificity).
        if let Some(style_str) = node.attr("style") {
            for decl in style_str.split(';') {
                if let Some((k, v)) = decl.split_once(':') {
                    let val = v.trim();
                    let val = val
                        .strip_suffix("!important")
                        .or_else(|| val.strip_suffix("!IMPORTANT"))
                        .unwrap_or(val)
                        .trim();
                    next.apply_property(
                        k.trim(),
                        val,
                        current_color,
                        &ctx.gradient_ids,
                        &mut local_opacity,
                    );
                }
            }
        }

        if let Some(op) = local_opacity {
            next.opacity *= op;
        }

        // Transform attribute concatenates onto parent transform.
        if let Some(t_str) = node.attr("transform") {
            let local_t = parse_transform(t_str);
            next.transform = next.transform.mul(local_t);
        }

        next
    }

    fn apply_property(
        &mut self,
        key: &str,
        val: &str,
        current_color: [u8; 4],
        gradient_ids: &HashMap<String, usize>,
        local_opacity: &mut Option<f32>,
    ) {
        let v = val.trim();
        if v.is_empty() || v.eq_ignore_ascii_case("inherit") {
            return;
        }
        if key.eq_ignore_ascii_case("fill") {
            if let Some(p) = parse_paint(v, current_color, gradient_ids) {
                self.fill = p;
            }
        } else if key.eq_ignore_ascii_case("stroke") {
            if let Some(p) = parse_paint(v, current_color, gradient_ids) {
                self.stroke = p;
            }
        } else if key.eq_ignore_ascii_case("stroke-width") {
            if let Some(w) = parse_svg_length(v) {
                self.stroke_width = w.max(0.0);
            }
        } else if key.eq_ignore_ascii_case("fill-opacity") {
            if let Some(a) = parse_opacity(v) {
                self.fill_opacity = a;
            }
        } else if key.eq_ignore_ascii_case("stroke-opacity") {
            if let Some(a) = parse_opacity(v) {
                self.stroke_opacity = a;
            }
        } else if key.eq_ignore_ascii_case("opacity") {
            if let Some(a) = parse_opacity(v) {
                *local_opacity = Some(a);
            }
        } else if key.eq_ignore_ascii_case("fill-rule") {
            if v.eq_ignore_ascii_case("evenodd") {
                self.fill_rule = FillRule::EvenOdd;
            } else if v.eq_ignore_ascii_case("nonzero") {
                self.fill_rule = FillRule::NonZero;
            }
        } else if key.eq_ignore_ascii_case("stroke-linecap") {
            if v.eq_ignore_ascii_case("round") {
                self.stroke_linecap = LineCap::Round;
            } else if v.eq_ignore_ascii_case("square") {
                self.stroke_linecap = LineCap::Square;
            } else if v.eq_ignore_ascii_case("butt") {
                self.stroke_linecap = LineCap::Butt;
            }
        } else if key.eq_ignore_ascii_case("stroke-linejoin") {
            if v.eq_ignore_ascii_case("round") {
                self.stroke_linejoin = LineJoin::Round;
            } else if v.eq_ignore_ascii_case("bevel") {
                self.stroke_linejoin = LineJoin::Bevel;
            } else if v.eq_ignore_ascii_case("miter") {
                self.stroke_linejoin = LineJoin::Miter;
            }
        } else if (key.eq_ignore_ascii_case("display") && v.eq_ignore_ascii_case("none"))
            || (key.eq_ignore_ascii_case("visibility")
                && (v.eq_ignore_ascii_case("hidden") || v.eq_ignore_ascii_case("collapse")))
        {
            self.display_none = true;
        }
    }

    fn effective_fill<'a>(
        &self,
        subpaths: &[Subpath],
        ctx: &'a SvgContext<'a>,
    ) -> Option<ResolvedPaint<'a>> {
        resolve_paint_for_shape(
            self.fill,
            self.fill_opacity * self.opacity,
            self.transform,
            subpaths,
            ctx,
        )
    }

    fn effective_stroke<'a>(
        &self,
        subpaths: &[Subpath],
        ctx: &'a SvgContext<'a>,
    ) -> Option<ResolvedPaint<'a>> {
        if self.stroke_width <= 0.0 {
            return None;
        }
        resolve_paint_for_shape(
            self.stroke,
            self.stroke_opacity * self.opacity,
            self.transform,
            subpaths,
            ctx,
        )
    }
}

fn parse_opacity(s: &str) -> Option<f32> {
    let trimmed = s.trim();
    if let Some(pct) = trimmed.strip_suffix('%') {
        let v: f32 = pct.trim().parse().ok()?;
        Some((v / 100.0).clamp(0.0, 1.0))
    } else {
        let v: f32 = trimmed.parse().ok()?;
        Some(v.clamp(0.0, 1.0))
    }
}

/// Like `parse_svg_length`, but a `%` value is a fraction of `basis` (the viewBox width for
/// horizontal attributes, its height for vertical ones).
fn parse_svg_length_pct(s: &str, basis: f32) -> Option<f32> {
    let t = s.trim();
    if let Some(num) = t.strip_suffix('%') {
        return num.trim().parse::<f32>().ok().map(|v| v * 0.01 * basis);
    }
    parse_svg_length(s)
}

fn parse_svg_length(s: &str) -> Option<f32> {
    let t = s.trim();
    if t.is_empty() || t.ends_with('%') {
        return None;
    }
    if let Some(num) = t.strip_suffix("px") {
        num.trim().parse::<f32>().ok()
    } else if let Some(num) = t.strip_suffix("pt") {
        num.trim().parse::<f32>().ok().map(|v| v * (4.0 / 3.0))
    } else if let Some(num) = t.strip_suffix("pc") {
        num.trim().parse::<f32>().ok().map(|v| v * 16.0)
    } else if let Some(num) = t.strip_suffix("mm") {
        num.trim().parse::<f32>().ok().map(|v| v * (96.0 / 25.4))
    } else if let Some(num) = t.strip_suffix("cm") {
        num.trim().parse::<f32>().ok().map(|v| v * (96.0 / 2.54))
    } else if let Some(num) = t.strip_suffix("in") {
        num.trim().parse::<f32>().ok().map(|v| v * 96.0)
    } else if let Some(num) = t.strip_suffix("em") {
        num.trim().parse::<f32>().ok().map(|v| v * 16.0)
    } else if let Some(num) = t.strip_suffix("rem") {
        num.trim().parse::<f32>().ok().map(|v| v * 16.0)
    } else {
        t.parse::<f32>().ok()
    }
}

fn parse_view_box(s: &str) -> Option<(f32, f32, f32, f32)> {
    let nums = parse_number_list(s);
    if nums.len() >= 4 {
        Some((nums[0], nums[1], nums[2], nums[3]))
    } else {
        None
    }
}

fn parse_url_paint_ref(s: &str) -> Option<(&str, Option<&str>)> {
    let rest = if s.len() >= 4 && s[..4].eq_ignore_ascii_case("url(") {
        &s[4..]
    } else {
        return None;
    };
    let close = rest.find(')')?;
    let inner = rest[..close]
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim();
    let id = inner.strip_prefix('#')?;
    let after = rest[close + 1..].trim();
    let fallback = if after.is_empty() { None } else { Some(after) };
    Some((id, fallback))
}

fn parse_paint(
    s: &str,
    current_color: [u8; 4],
    gradient_ids: &HashMap<String, usize>,
) -> Option<Paint> {
    let t = s.trim();
    if t.eq_ignore_ascii_case("none") {
        return Some(Paint::None);
    }
    if t.eq_ignore_ascii_case("transparent") {
        return Some(Paint::Color([0, 0, 0, 0]));
    }
    if t.eq_ignore_ascii_case("currentColor") {
        return Some(Paint::Color(current_color));
    }
    if let Some((id, fallback)) = parse_url_paint_ref(t) {
        if let Some(&grad_idx) = gradient_ids.get(id) {
            return Some(Paint::Gradient(grad_idx));
        }
        if let Some(fb) = fallback {
            return parse_paint(fb, current_color, gradient_ids);
        }
        return Some(Paint::None);
    }
    parse_color(t).map(Paint::Color)
}

fn parse_color(s: &str) -> Option<[u8; 4]> {
    let t = s.trim();
    if let Some(hex) = t.strip_prefix('#') {
        return parse_hex_color(hex);
    }
    let lower = t.to_ascii_lowercase();
    if let Some(inner) = lower
        .strip_prefix("rgba(")
        .and_then(|v| v.strip_suffix(')'))
    {
        return parse_rgb_fn(inner);
    }
    if let Some(inner) = lower
        .strip_prefix("rgb(")
        .and_then(|v| v.strip_suffix(')'))
    {
        return parse_rgb_fn(inner);
    }
    named_color(&lower)
}

fn parse_hex_color(hex: &str) -> Option<[u8; 4]> {
    let b = hex.as_bytes();
    let hex_digit = |c: u8| -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    };
    match b.len() {
        3 => {
            let r = hex_digit(b[0])? * 17;
            let g = hex_digit(b[1])? * 17;
            let bl = hex_digit(b[2])? * 17;
            Some([r, g, bl, 255])
        }
        4 => {
            let r = hex_digit(b[0])? * 17;
            let g = hex_digit(b[1])? * 17;
            let bl = hex_digit(b[2])? * 17;
            let a = hex_digit(b[3])? * 17;
            Some([r, g, bl, a])
        }
        6 => {
            let r = (hex_digit(b[0])? << 4) | hex_digit(b[1])?;
            let g = (hex_digit(b[2])? << 4) | hex_digit(b[3])?;
            let bl = (hex_digit(b[4])? << 4) | hex_digit(b[5])?;
            Some([r, g, bl, 255])
        }
        8 => {
            let r = (hex_digit(b[0])? << 4) | hex_digit(b[1])?;
            let g = (hex_digit(b[2])? << 4) | hex_digit(b[3])?;
            let bl = (hex_digit(b[4])? << 4) | hex_digit(b[5])?;
            let a = (hex_digit(b[6])? << 4) | hex_digit(b[7])?;
            Some([r, g, bl, a])
        }
        _ => None,
    }
}

fn parse_rgb_fn(inner: &str) -> Option<[u8; 4]> {
    let parts: Vec<&str> = inner
        .split(|c: char| c == ',' || c == '/' || c.is_ascii_whitespace())
        .filter(|p| !p.is_empty())
        .collect();
    if parts.len() < 3 {
        return None;
    }
    let parse_chan = |s: &str| -> Option<u8> {
        if let Some(pct) = s.strip_suffix('%') {
            let v: f32 = pct.parse().ok()?;
            Some(((v * 2.55).round() as i32).clamp(0, 255) as u8)
        } else {
            let v: f32 = s.parse().ok()?;
            Some((v.round() as i32).clamp(0, 255) as u8)
        }
    };
    let r = parse_chan(parts[0])?;
    let g = parse_chan(parts[1])?;
    let b = parse_chan(parts[2])?;
    let a = if parts.len() >= 4 {
        let af = parse_opacity(parts[3])?;
        (af * 255.0).round().clamp(0.0, 255.0) as u8
    } else {
        255
    };
    Some([r, g, b, a])
}

fn named_color(name: &str) -> Option<[u8; 4]> {
    let rgb = match name {
        "black" => [0, 0, 0],
        "white" => [255, 255, 255],
        "red" => [255, 0, 0],
        "green" => [0, 128, 0],
        "lime" => [0, 255, 0],
        "blue" => [0, 0, 255],
        "yellow" => [255, 255, 0],
        "cyan" | "aqua" => [0, 255, 255],
        "magenta" | "fuchsia" => [255, 0, 255],
        "orange" => [255, 165, 0],
        "darkorange" => [255, 140, 0],
        "gray" | "grey" => [128, 128, 128],
        "darkgray" | "darkgrey" => [169, 169, 169],
        "lightgray" | "lightgrey" => [211, 211, 211],
        "silver" => [192, 192, 192],
        "dimgray" | "dimgrey" => [105, 105, 105],
        "slategray" | "slategrey" => [112, 128, 144],
        "maroon" => [128, 0, 0],
        "darkred" => [139, 0, 0],
        "crimson" => [220, 20, 60],
        "tomato" => [255, 99, 71],
        "coral" => [255, 127, 80],
        "salmon" => [250, 128, 114],
        "olive" => [128, 128, 0],
        "darkgreen" => [0, 100, 0],
        "forestgreen" => [34, 139, 34],
        "seagreen" => [46, 139, 87],
        "teal" => [0, 128, 128],
        "navy" => [0, 0, 128],
        "darkblue" => [0, 0, 139],
        "midnightblue" => [25, 25, 112],
        "royalblue" => [65, 105, 225],
        "steelblue" => [70, 130, 180],
        "dodgerblue" => [30, 144, 255],
        "deepskyblue" => [0, 191, 255],
        "skyblue" => [135, 206, 235],
        "purple" => [128, 0, 128],
        "indigo" => [75, 0, 130],
        "violet" => [238, 130, 238],
        "pink" => [255, 192, 203],
        "brown" => [165, 42, 42],
        "gold" => [255, 215, 0],
        "khaki" => [240, 230, 140],
        "beige" => [245, 245, 220],
        "ivory" => [255, 255, 240],
        "whitesmoke" => [245, 245, 245],
        _ => return None,
    };
    Some([rgb[0], rgb[1], rgb[2], 255])
}

fn parse_transform(s: &str) -> Transform2D {
    let mut result = Transform2D::IDENTITY;
    let mut rest = s;
    while let Some(open) = rest.find('(') {
        let name = rest[..open]
            .trim()
            .trim_start_matches(',')
            .trim()
            .to_ascii_lowercase();
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find(')') else {
            break;
        };
        let args = parse_number_list(&after_open[..close]);
        rest = &after_open[close + 1..];

        let t = match name.as_str() {
            "translate" if !args.is_empty() => {
                let tx = args[0];
                let ty = args.get(1).copied().unwrap_or(0.0);
                Transform2D {
                    a: 1.0,
                    b: 0.0,
                    c: 0.0,
                    d: 1.0,
                    e: tx,
                    f: ty,
                }
            }
            "scale" if !args.is_empty() => {
                let sx = args[0];
                let sy = args.get(1).copied().unwrap_or(sx);
                Transform2D {
                    a: sx,
                    b: 0.0,
                    c: 0.0,
                    d: sy,
                    e: 0.0,
                    f: 0.0,
                }
            }
            "rotate" if !args.is_empty() => {
                let rad = args[0].to_radians();
                let (sin, cos) = rad.sin_cos();
                let rot = Transform2D {
                    a: cos,
                    b: sin,
                    c: -sin,
                    d: cos,
                    e: 0.0,
                    f: 0.0,
                };
                if args.len() >= 3 {
                    let (cx, cy) = (args[1], args[2]);
                    let t1 = Transform2D {
                        e: cx,
                        f: cy,
                        ..Transform2D::IDENTITY
                    };
                    let t2 = Transform2D {
                        e: -cx,
                        f: -cy,
                        ..Transform2D::IDENTITY
                    };
                    t1.mul(rot).mul(t2)
                } else {
                    rot
                }
            }
            "skewx" if !args.is_empty() => Transform2D {
                c: args[0].to_radians().tan(),
                ..Transform2D::IDENTITY
            },
            "skewy" if !args.is_empty() => Transform2D {
                b: args[0].to_radians().tan(),
                ..Transform2D::IDENTITY
            },
            "matrix" if args.len() >= 6 => Transform2D {
                a: args[0],
                b: args[1],
                c: args[2],
                d: args[3],
                e: args[4],
                f: args[5],
            },
            _ => Transform2D::IDENTITY,
        };
        result = result.mul(t);
    }
    result
}

fn parse_number_list(s: &str) -> Vec<f32> {
    let mut out = Vec::new();
    let mut cursor = PathCursor::new(s);
    while let Some(v) = cursor.next_number() {
        out.push(v);
    }
    out
}

// ---------------------------------------------------------------------------
// Tree traversal & shape rendering
// ---------------------------------------------------------------------------

fn extract_filter_id(node: &XmlNode) -> Option<&str> {
    if let Some(val) = node.attr("filter")
        && let Some((id, _)) = parse_url_paint_ref(val)
    {
        return Some(id);
    }
    if let Some(style) = node.attr("style") {
        for decl in style.split(';') {
            if let Some((k, v)) = decl.split_once(':')
                && k.trim().eq_ignore_ascii_case("filter")
                && let Some((id, _)) = parse_url_paint_ref(v.trim())
            {
                return Some(id);
            }
        }
    }
    None
}

fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(c: f32) -> f32 {
    if c <= 0.0031308 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

fn parse_fe_color_matrix(node: &XmlNode) -> [f32; 20] {
    let kind = node.attr("type").map(str::trim).unwrap_or("matrix");
    let vals: Vec<f32> = node
        .attr("values")
        .unwrap_or("")
        .split(|c: char| c.is_ascii_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse::<f32>().ok())
        .collect();

    if kind.eq_ignore_ascii_case("luminanceToAlpha") {
        return [
            0.0, 0.0, 0.0, 0.0, 0.0,
            0.0, 0.0, 0.0, 0.0, 0.0,
            0.0, 0.0, 0.0, 0.0, 0.0,
            0.2125, 0.7154, 0.0721, 0.0, 0.0,
        ];
    }
    if kind.eq_ignore_ascii_case("saturate") {
        let s = vals.first().copied().unwrap_or(1.0);
        return [
            0.213 + 0.787 * s, 0.715 - 0.715 * s, 0.072 - 0.072 * s, 0.0, 0.0,
            0.213 - 0.213 * s, 0.715 + 0.285 * s, 0.072 - 0.072 * s, 0.0, 0.0,
            0.213 - 0.213 * s, 0.715 - 0.715 * s, 0.072 + 0.928 * s, 0.0, 0.0,
            0.0,               0.0,               0.0,               1.0, 0.0,
        ];
    }
    if kind.eq_ignore_ascii_case("hueRotate") {
        let rad = vals.first().copied().unwrap_or(0.0).to_radians();
        let (sin, cos) = rad.sin_cos();
        return [
            0.213 + cos * 0.787 - sin * 0.213, 0.715 - cos * 0.715 - sin * 0.715, 0.072 - cos * 0.072 + sin * 0.928, 0.0, 0.0,
            0.213 - cos * 0.213 + sin * 0.143, 0.715 + cos * 0.285 + sin * 0.140, 0.072 - cos * 0.072 - sin * 0.283, 0.0, 0.0,
            0.213 - cos * 0.213 - sin * 0.787, 0.715 - cos * 0.715 + sin * 0.715, 0.072 + cos * 0.928 + sin * 0.072, 0.0, 0.0,
            0.0,                               0.0,                               0.0,                               1.0, 0.0,
        ];
    }
    if vals.len() >= 20 {
        let mut m = [0.0f32; 20];
        m.copy_from_slice(&vals[..20]);
        return m;
    }
    [
        1.0, 0.0, 0.0, 0.0, 0.0,
        0.0, 1.0, 0.0, 0.0, 0.0,
        0.0, 0.0, 1.0, 0.0, 0.0,
        0.0, 0.0, 0.0, 1.0, 0.0,
    ]
}

fn apply_filter_and_blend(
    ctx: &SvgContext<'_>,
    filter_node: &XmlNode,
    canvas: &mut Canvas,
    element: &mut Canvas,
) {
    let filter_srgb = filter_node
        .attr("color-interpolation-filters")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("sRGB"));

    for &child_idx in &filter_node.children {
        let prim = &ctx.nodes[child_idx];
        if prim.tag != "fecolormatrix" {
            continue;
        }
        let m = parse_fe_color_matrix(prim);
        let is_srgb = prim
            .attr("color-interpolation-filters")
            .map(|v| v.trim().eq_ignore_ascii_case("sRGB"))
            .unwrap_or(filter_srgb);

        for px in element.rgba.as_chunks_mut::<4>().0 {
            let mut r = px[0] as f32 / 255.0;
            let mut g = px[1] as f32 / 255.0;
            let mut b = px[2] as f32 / 255.0;
            let a = px[3] as f32 / 255.0;
            if !is_srgb {
                r = srgb_to_linear(r);
                g = srgb_to_linear(g);
                b = srgb_to_linear(b);
            }
            let nr = (m[0] * r + m[1] * g + m[2] * b + m[3] * a + m[4]).clamp(0.0, 1.0);
            let ng = (m[5] * r + m[6] * g + m[7] * b + m[8] * a + m[9]).clamp(0.0, 1.0);
            let nb = (m[10] * r + m[11] * g + m[12] * b + m[13] * a + m[14]).clamp(0.0, 1.0);
            let na = (m[15] * r + m[16] * g + m[17] * b + m[18] * a + m[19]).clamp(0.0, 1.0);
            let (or, og, ob) = if is_srgb {
                (nr, ng, nb)
            } else {
                (linear_to_srgb(nr), linear_to_srgb(ng), linear_to_srgb(nb))
            };
            px[0] = (or * 255.0).round() as u8;
            px[1] = (og * 255.0).round() as u8;
            px[2] = (ob * 255.0).round() as u8;
            px[3] = (na * 255.0).round() as u8;
        }
    }

    let len = element.rgba.len().min(canvas.rgba.len());
    for off in (0..len).step_by(4) {
        let a = element.rgba[off + 3];
        if a == 0 {
            continue;
        }
        let src = [
            element.rgba[off],
            element.rgba[off + 1],
            element.rgba[off + 2],
            a,
        ];
        blend_rgba_pixel(&mut canvas.rgba[off..off + 4], src, 1.0);
    }
}

fn extract_mask_id(node: &XmlNode) -> Option<&str> {
    if let Some(val) = node.attr("mask")
        && let Some((id, _)) = parse_url_paint_ref(val)
    {
        return Some(id);
    }
    if let Some(style) = node.attr("style") {
        for decl in style.split(';') {
            if let Some((k, v)) = decl.split_once(':') {
                let k = k.trim();
                if (k.eq_ignore_ascii_case("mask") || k.eq_ignore_ascii_case("mask-image"))
                    && let Some((id, _)) = parse_url_paint_ref(v.trim())
                {
                    return Some(id);
                }
            }
        }
    }
    None
}

fn apply_mask_and_blend(
    canvas: &mut Canvas,
    element: &Canvas,
    mask: &Canvas,
    is_alpha: bool,
) {
    let len = element.rgba.len().min(mask.rgba.len()).min(canvas.rgba.len());
    let num_pixels = len / 4;
    for i in 0..num_pixels {
        let off = i * 4;
        let el_a = element.rgba[off + 3];
        if el_a == 0 {
            continue;
        }
        let mask_factor = if is_alpha {
            mask.rgba[off + 3] as f32 / 255.0
        } else {
            let mr = mask.rgba[off] as f32;
            let mg = mask.rgba[off + 1] as f32;
            let mb = mask.rgba[off + 2] as f32;
            let ma = mask.rgba[off + 3] as f32 / 255.0;
            // CSS Masking §8.1: luminance = 0.2126 * R + 0.7152 * G + 0.0722 * B, multiplied by alpha
            ((0.2126 * mr + 0.7152 * mg + 0.0722 * mb) / 255.0) * ma
        };
        let final_a = (el_a as f32 * mask_factor.clamp(0.0, 1.0)).round() as u8;
        if final_a == 0 {
            continue;
        }
        let src = [
            element.rgba[off],
            element.rgba[off + 1],
            element.rgba[off + 2],
            final_a,
        ];
        blend_rgba_pixel(&mut canvas.rgba[off..off + 4], src, 1.0);
    }
}

fn render_node(
    ctx: &SvgContext<'_>,
    idx: usize,
    parent_style: &StyleState,
    current_color: [u8; 4],
    canvas: &mut Canvas,
    depth: usize,
    use_depth: usize,
) {
    if depth > MAX_XML_DEPTH {
        return;
    }
    let node = &ctx.nodes[idx];

    // Skip non-rendered container/metadata elements.
    if matches!(
        node.tag.as_str(),
        "defs"
            | "title"
            | "desc"
            | "metadata"
            | "style"
            | "clippath"
            | "mask"
            | "symbol"
            | "pattern"
            | "filter"
            | "lineargradient"
            | "radialgradient"
    ) {
        return;
    }

    let style = parent_style.apply_node(node, ctx, current_color);
    if style.display_none || style.opacity <= 0.0 {
        return;
    }

    if let Some(mask_id) = extract_mask_id(node)
        && let Some(&mask_idx) = ctx.by_id.get(mask_id)
    {
        let mut element_canvas = Canvas::new(canvas.width, canvas.height);
        render_node_content(
            ctx,
            idx,
            style,
            current_color,
            &mut element_canvas,
            depth,
            use_depth,
        );

        let mut mask_canvas = Canvas::new(canvas.width, canvas.height);
        let mask_node = &ctx.nodes[mask_idx];
        let is_alpha = mask_node
            .attr("mask-type")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("alpha"))
            || mask_node.attr("style").is_some_and(|s| {
                s.contains("mask-type:alpha") || s.contains("mask-type: alpha")
            });

        let mask_style = StyleState::default_with_transform(style.transform);
        for &child in &mask_node.children {
            render_node(
                ctx,
                child,
                &mask_style,
                current_color,
                &mut mask_canvas,
                depth + 1,
                use_depth,
            );
        }

        apply_mask_and_blend(canvas, &element_canvas, &mask_canvas, is_alpha);
        return;
    }

    if let Some(filter_id) = extract_filter_id(node)
        && let Some(&filter_idx) = ctx.by_id.get(filter_id)
    {
        let mut element_canvas = Canvas::new(canvas.width, canvas.height);
        render_node_content(
            ctx,
            idx,
            style,
            current_color,
            &mut element_canvas,
            depth,
            use_depth,
        );
        apply_filter_and_blend(ctx, &ctx.nodes[filter_idx], canvas, &mut element_canvas);
        return;
    }

    render_node_content(
        ctx,
        idx,
        style,
        current_color,
        canvas,
        depth,
        use_depth,
    );
}

fn render_node_content(
    ctx: &SvgContext<'_>,
    idx: usize,
    style: StyleState,
    current_color: [u8; 4],
    canvas: &mut Canvas,
    depth: usize,
    use_depth: usize,
) {
    let node = &ctx.nodes[idx];
    match node.tag.as_str() {
        "svg" => {
            let mut svg_style = style;
            if depth > 0 {
                let x = node.attr("x").and_then(parse_svg_length).unwrap_or(0.0);
                let y = node.attr("y").and_then(parse_svg_length).unwrap_or(0.0);
                if x != 0.0 || y != 0.0 {
                    svg_style.transform = svg_style.transform.mul(Transform2D {
                        e: x,
                        f: y,
                        ..Transform2D::IDENTITY
                    });
                }
                if let Some((vb_x, vb_y, vb_w, vb_h)) =
                    node.attr("viewBox").and_then(parse_view_box)
                    && vb_w > 0.0
                    && vb_h > 0.0
                {
                    let target_w = node
                        .attr("width")
                        .and_then(parse_svg_length)
                        .filter(|&v| v > 0.0);
                    let target_h = node
                        .attr("height")
                        .and_then(parse_svg_length)
                        .filter(|&v| v > 0.0);
                    if let (Some(w), Some(h)) = (target_w, target_h) {
                        let s = (w / vb_w).min(h / vb_h);
                        let ox = (w - vb_w * s) * 0.5 - vb_x * s;
                        let oy = (h - vb_h * s) * 0.5 - vb_y * s;
                        svg_style.transform = svg_style.transform.mul(Transform2D {
                            a: s,
                            b: 0.0,
                            c: 0.0,
                            d: s,
                            e: ox,
                            f: oy,
                        });
                    } else if vb_x != 0.0 || vb_y != 0.0 {
                        svg_style.transform = svg_style.transform.mul(Transform2D {
                            e: -vb_x,
                            f: -vb_y,
                            ..Transform2D::IDENTITY
                        });
                    }
                }
            }
            for &child in &node.children {
                render_node(
                    ctx,
                    child,
                    &svg_style,
                    current_color,
                    canvas,
                    depth + 1,
                    use_depth,
                );
            }
        }
        "g" | "a" | "switch" => {
            for &child in &node.children {
                render_node(
                    ctx,
                    child,
                    &style,
                    current_color,
                    canvas,
                    depth + 1,
                    use_depth,
                );
            }
        }
        "use" => {
            render_use_node(ctx, node, &style, current_color, canvas, depth, use_depth);
        }
        "path" => {
            if let Some(d) = node.attr("d") {
                let subpaths = parse_path_data(d, style.transform);
                draw_subpaths(&subpaths, &style, ctx, canvas);
            }
        }
        "rect" => {
            let x = node.attr("x").and_then(|v| parse_svg_length_pct(v, ctx.vb_w)).unwrap_or(0.0);
            let y = node.attr("y").and_then(|v| parse_svg_length_pct(v, ctx.vb_h)).unwrap_or(0.0);
            let w = node.attr("width").and_then(|v| parse_svg_length_pct(v, ctx.vb_w)).unwrap_or(0.0);
            let h = node.attr("height").and_then(|v| parse_svg_length_pct(v, ctx.vb_h)).unwrap_or(0.0);
            if w > 0.0 && h > 0.0 {
                let rx_attr = node.attr("rx").and_then(parse_svg_length);
                let ry_attr = node.attr("ry").and_then(parse_svg_length);
                let (mut rx, mut ry) = match (rx_attr, ry_attr) {
                    (Some(a), Some(b)) => (a.max(0.0), b.max(0.0)),
                    (Some(a), None) => (a.max(0.0), a.max(0.0)),
                    (None, Some(b)) => (b.max(0.0), b.max(0.0)),
                    (None, None) => (0.0, 0.0),
                };
                rx = rx.min(w * 0.5);
                ry = ry.min(h * 0.5);
                let subpaths = build_rect_subpaths(x, y, w, h, rx, ry, style.transform);
                draw_subpaths(&subpaths, &style, ctx, canvas);
            }
        }
        "circle" => {
            let cx = node.attr("cx").and_then(parse_svg_length).unwrap_or(0.0);
            let cy = node.attr("cy").and_then(parse_svg_length).unwrap_or(0.0);
            let r = node.attr("r").and_then(parse_svg_length).unwrap_or(0.0);
            if r > 0.0 {
                let subpaths = build_ellipse_subpaths(cx, cy, r, r, style.transform);
                draw_subpaths(&subpaths, &style, ctx, canvas);
            }
        }
        "ellipse" => {
            let cx = node.attr("cx").and_then(parse_svg_length).unwrap_or(0.0);
            let cy = node.attr("cy").and_then(parse_svg_length).unwrap_or(0.0);
            let rx = node.attr("rx").and_then(parse_svg_length).unwrap_or(0.0);
            let ry = node.attr("ry").and_then(parse_svg_length).unwrap_or(0.0);
            if rx > 0.0 && ry > 0.0 {
                let subpaths = build_ellipse_subpaths(cx, cy, rx, ry, style.transform);
                draw_subpaths(&subpaths, &style, ctx, canvas);
            }
        }
        "polygon" | "polyline" => {
            if let Some(pts_str) = node.attr("points") {
                let nums = parse_number_list(pts_str);
                let mut pts = Vec::with_capacity(nums.len() / 2);
                for &[x, y] in nums.as_chunks::<2>().0 {
                    pts.push(style.transform.apply(x, y));
                }
                if pts.len() >= 2 {
                    let subpaths = vec![Subpath {
                        points: pts,
                        closed: node.tag == "polygon",
                    }];
                    draw_subpaths(&subpaths, &style, ctx, canvas);
                }
            }
        }
        "line" => {
            let x1 = node.attr("x1").and_then(parse_svg_length).unwrap_or(0.0);
            let y1 = node.attr("y1").and_then(parse_svg_length).unwrap_or(0.0);
            let x2 = node.attr("x2").and_then(parse_svg_length).unwrap_or(0.0);
            let y2 = node.attr("y2").and_then(parse_svg_length).unwrap_or(0.0);
            let subpaths = vec![Subpath {
                points: vec![
                    style.transform.apply(x1, y1),
                    style.transform.apply(x2, y2),
                ],
                closed: false,
            }];
            draw_subpaths(&subpaths, &style, ctx, canvas);
        }
        _ => {}
    }
}

fn render_use_node(
    ctx: &SvgContext<'_>,
    use_node: &XmlNode,
    style: &StyleState,
    current_color: [u8; 4],
    canvas: &mut Canvas,
    depth: usize,
    use_depth: usize,
) {
    if use_depth >= MAX_USE_DEPTH {
        return;
    }
    let href = use_node
        .attr("href")
        .or_else(|| use_node.attr("xlink:href"));
    let Some(target_id) = href.and_then(|h| h.trim().strip_prefix('#')) else {
        return;
    };
    let Some(&target_idx) = ctx.by_id.get(target_id) else {
        return;
    };

    let mut use_style = *style;
    let ux = use_node.attr("x").and_then(parse_svg_length).unwrap_or(0.0);
    let uy = use_node.attr("y").and_then(parse_svg_length).unwrap_or(0.0);
    if ux != 0.0 || uy != 0.0 {
        use_style.transform = use_style.transform.mul(Transform2D {
            e: ux,
            f: uy,
            ..Transform2D::IDENTITY
        });
    }

    let target = &ctx.nodes[target_idx];
    if matches!(target.tag.as_str(), "symbol" | "svg") {
        let mut sym_style = use_style.apply_node(target, ctx, current_color);
        if sym_style.display_none || sym_style.opacity <= 0.0 {
            return;
        }
        if let Some((vb_x, vb_y, vb_w, vb_h)) = target.attr("viewBox").and_then(parse_view_box)
            && vb_w > 0.0
            && vb_h > 0.0
        {
            let target_w = use_node
                .attr("width")
                .and_then(parse_svg_length)
                .or_else(|| target.attr("width").and_then(parse_svg_length))
                .filter(|&v| v > 0.0);
            let target_h = use_node
                .attr("height")
                .and_then(parse_svg_length)
                .or_else(|| target.attr("height").and_then(parse_svg_length))
                .filter(|&v| v > 0.0);
            if let (Some(w), Some(h)) = (target_w, target_h) {
                let s = (w / vb_w).min(h / vb_h);
                let ox = (w - vb_w * s) * 0.5 - vb_x * s;
                let oy = (h - vb_h * s) * 0.5 - vb_y * s;
                sym_style.transform = sym_style.transform.mul(Transform2D {
                    a: s,
                    b: 0.0,
                    c: 0.0,
                    d: s,
                    e: ox,
                    f: oy,
                });
            } else if vb_x != 0.0 || vb_y != 0.0 {
                sym_style.transform = sym_style.transform.mul(Transform2D {
                    e: -vb_x,
                    f: -vb_y,
                    ..Transform2D::IDENTITY
                });
            }
        }
        for &child in &target.children {
            render_node(
                ctx,
                child,
                &sym_style,
                current_color,
                canvas,
                depth + 1,
                use_depth + 1,
            );
        }
    } else {
        render_node(
            ctx,
            target_idx,
            &use_style,
            current_color,
            canvas,
            depth + 1,
            use_depth + 1,
        );
    }
}

// ---------------------------------------------------------------------------
// Subpath representation, basic shapes, and `<path d="...">` parser
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Subpath {
    points: Vec<(f32, f32)>,
    closed: bool,
}

fn build_rect_subpaths(
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    rx: f32,
    ry: f32,
    transform: Transform2D,
) -> Vec<Subpath> {
    if rx <= 1e-4 || ry <= 1e-4 {
        return vec![Subpath {
            points: vec![
                transform.apply(x, y),
                transform.apply(x + w, y),
                transform.apply(x + w, y + h),
                transform.apply(x, y + h),
            ],
            closed: true,
        }];
    }

    let kx = rx * KAPPA;
    let ky = ry * KAPPA;
    let mut pts = Vec::new();
    let p0 = transform.apply(x + rx, y);
    pts.push(p0);
    pts.push(transform.apply(x + w - rx, y));
    flatten_cubic(
        transform.apply(x + w - rx, y),
        transform.apply(x + w - rx + kx, y),
        transform.apply(x + w, y + ry - ky),
        transform.apply(x + w, y + ry),
        &mut pts,
        0,
    );
    pts.push(transform.apply(x + w, y + h - ry));
    flatten_cubic(
        transform.apply(x + w, y + h - ry),
        transform.apply(x + w, y + h - ry + ky),
        transform.apply(x + w - rx + kx, y + h),
        transform.apply(x + w - rx, y + h),
        &mut pts,
        0,
    );
    pts.push(transform.apply(x + rx, y + h));
    flatten_cubic(
        transform.apply(x + rx, y + h),
        transform.apply(x + rx - kx, y + h),
        transform.apply(x, y + h - ry + ky),
        transform.apply(x, y + h - ry),
        &mut pts,
        0,
    );
    pts.push(transform.apply(x, y + ry));
    flatten_cubic(
        transform.apply(x, y + ry),
        transform.apply(x, y + ry - ky),
        transform.apply(x + rx - kx, y),
        p0,
        &mut pts,
        0,
    );

    vec![Subpath {
        points: pts,
        closed: true,
    }]
}

fn build_ellipse_subpaths(
    cx: f32,
    cy: f32,
    rx: f32,
    ry: f32,
    transform: Transform2D,
) -> Vec<Subpath> {
    let kx = rx * KAPPA;
    let ky = ry * KAPPA;
    let mut pts = Vec::new();
    let p0 = transform.apply(cx + rx, cy);
    pts.push(p0);
    flatten_cubic(
        p0,
        transform.apply(cx + rx, cy + ky),
        transform.apply(cx + kx, cy + ry),
        transform.apply(cx, cy + ry),
        &mut pts,
        0,
    );
    flatten_cubic(
        transform.apply(cx, cy + ry),
        transform.apply(cx - kx, cy + ry),
        transform.apply(cx - rx, cy + ky),
        transform.apply(cx - rx, cy),
        &mut pts,
        0,
    );
    flatten_cubic(
        transform.apply(cx - rx, cy),
        transform.apply(cx - rx, cy - ky),
        transform.apply(cx - kx, cy - ry),
        transform.apply(cx, cy - ry),
        &mut pts,
        0,
    );
    flatten_cubic(
        transform.apply(cx, cy - ry),
        transform.apply(cx + kx, cy - ry),
        transform.apply(cx + rx, cy - ky),
        p0,
        &mut pts,
        0,
    );
    vec![Subpath {
        points: pts,
        closed: true,
    }]
}

struct PathCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> PathCursor<'a> {
    fn new(s: &'a str) -> Self {
        Self {
            bytes: s.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws_and_commas(&mut self) {
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b.is_ascii_whitespace() || b == b',' {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws_and_commas();
        self.bytes.get(self.pos).copied()
    }

    fn next_command(&mut self) -> Option<u8> {
        self.skip_ws_and_commas();
        let b = *self.bytes.get(self.pos)?;
        if b.is_ascii_alphabetic() {
            self.pos += 1;
            Some(b)
        } else {
            None
        }
    }

    /// Parses a single SVG arc flag (`0` or `1`), which may be immediately followed
    /// by another digit without whitespace or comma (e.g. `012` -> `0`, `1`, `2`).
    fn next_flag(&mut self) -> Option<bool> {
        self.skip_ws_and_commas();
        let b = *self.bytes.get(self.pos)?;
        match b {
            b'0' => {
                self.pos += 1;
                Some(false)
            }
            b'1' => {
                self.pos += 1;
                Some(true)
            }
            _ => None,
        }
    }

    fn next_number(&mut self) -> Option<f32> {
        self.skip_ws_and_commas();
        let start = self.pos;
        if self.pos >= self.bytes.len() {
            return None;
        }
        // Optional sign
        if matches!(self.bytes[self.pos], b'+' | b'-') {
            self.pos += 1;
        }
        let mut has_digits = false;
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
            self.pos += 1;
            has_digits = true;
        }
        // Optional decimal fraction
        if self.pos < self.bytes.len() && self.bytes[self.pos] == b'.' {
            self.pos += 1;
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
                has_digits = true;
            }
        }
        if !has_digits {
            self.pos = start;
            return None;
        }
        // Optional exponent
        if self.pos < self.bytes.len() && matches!(self.bytes[self.pos], b'e' | b'E') {
            let exp_save = self.pos;
            self.pos += 1;
            if self.pos < self.bytes.len() && matches!(self.bytes[self.pos], b'+' | b'-') {
                self.pos += 1;
            }
            let mut exp_digits = false;
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
                exp_digits = true;
            }
            if !exp_digits {
                self.pos = exp_save;
            }
        }
        let slice = std::str::from_utf8(&self.bytes[start..self.pos]).ok()?;
        slice.parse::<f32>().ok()
    }
}

fn parse_path_data(d: &str, transform: Transform2D) -> Vec<Subpath> {
    let mut cursor = PathCursor::new(d);
    let mut subpaths: Vec<Subpath> = Vec::new();
    let mut current_pts: Vec<(f32, f32)> = Vec::new();

    let mut cur_x = 0.0f32;
    let mut cur_y = 0.0f32;
    let mut start_x = 0.0f32;
    let mut start_y = 0.0f32;
    let mut last_ctrl: Option<(f32, f32)> = None;
    let mut last_cmd: u8 = 0;

    let mut cmd: u8 = 0;

    while let Some(peek) = cursor.peek() {
        if peek.is_ascii_alphabetic() {
            cmd = cursor.next_command().unwrap_or(0);
        } else if cmd == 0 {
            break;
        } else if cmd == b'M' {
            cmd = b'L';
        } else if cmd == b'm' {
            cmd = b'l';
        }

        match cmd {
            b'M' | b'm' => {
                let Some(nx) = cursor.next_number() else { break };
                let Some(ny) = cursor.next_number() else { break };
                if !current_pts.is_empty() {
                    subpaths.push(Subpath {
                        points: std::mem::take(&mut current_pts),
                        closed: false,
                    });
                }
                if cmd == b'm' {
                    cur_x += nx;
                    cur_y += ny;
                } else {
                    cur_x = nx;
                    cur_y = ny;
                }
                start_x = cur_x;
                start_y = cur_y;
                current_pts.push(transform.apply(cur_x, cur_y));
                last_ctrl = None;
                last_cmd = cmd;
            }
            b'L' | b'l' => {
                let Some(nx) = cursor.next_number() else { break };
                let Some(ny) = cursor.next_number() else { break };
                if cmd == b'l' {
                    cur_x += nx;
                    cur_y += ny;
                } else {
                    cur_x = nx;
                    cur_y = ny;
                }
                current_pts.push(transform.apply(cur_x, cur_y));
                last_ctrl = None;
                last_cmd = cmd;
            }
            b'H' | b'h' => {
                let Some(nx) = cursor.next_number() else { break };
                if cmd == b'h' {
                    cur_x += nx;
                } else {
                    cur_x = nx;
                }
                current_pts.push(transform.apply(cur_x, cur_y));
                last_ctrl = None;
                last_cmd = cmd;
            }
            b'V' | b'v' => {
                let Some(ny) = cursor.next_number() else { break };
                if cmd == b'v' {
                    cur_y += ny;
                } else {
                    cur_y = ny;
                }
                current_pts.push(transform.apply(cur_x, cur_y));
                last_ctrl = None;
                last_cmd = cmd;
            }
            b'C' | b'c' => {
                let Some(x1) = cursor.next_number() else { break };
                let Some(y1) = cursor.next_number() else { break };
                let Some(x2) = cursor.next_number() else { break };
                let Some(y2) = cursor.next_number() else { break };
                let Some(x) = cursor.next_number() else { break };
                let Some(y) = cursor.next_number() else { break };
                let (ax1, ay1, ax2, ay2, ax, ay) = if cmd == b'c' {
                    (cur_x + x1, cur_y + y1, cur_x + x2, cur_y + y2, cur_x + x, cur_y + y)
                } else {
                    (x1, y1, x2, y2, x, y)
                };
                flatten_cubic(
                    transform.apply(cur_x, cur_y),
                    transform.apply(ax1, ay1),
                    transform.apply(ax2, ay2),
                    transform.apply(ax, ay),
                    &mut current_pts,
                    0,
                );
                cur_x = ax;
                cur_y = ay;
                last_ctrl = Some((ax2, ay2));
                last_cmd = cmd;
            }
            b'S' | b's' => {
                let Some(x2) = cursor.next_number() else { break };
                let Some(y2) = cursor.next_number() else { break };
                let Some(x) = cursor.next_number() else { break };
                let Some(y) = cursor.next_number() else { break };
                let (ax1, ay1) = match last_ctrl {
                    Some((lx, ly)) if matches!(last_cmd, b'C' | b'c' | b'S' | b's') => {
                        (2.0 * cur_x - lx, 2.0 * cur_y - ly)
                    }
                    _ => (cur_x, cur_y),
                };
                let (ax2, ay2, ax, ay) = if cmd == b's' {
                    (cur_x + x2, cur_y + y2, cur_x + x, cur_y + y)
                } else {
                    (x2, y2, x, y)
                };
                flatten_cubic(
                    transform.apply(cur_x, cur_y),
                    transform.apply(ax1, ay1),
                    transform.apply(ax2, ay2),
                    transform.apply(ax, ay),
                    &mut current_pts,
                    0,
                );
                cur_x = ax;
                cur_y = ay;
                last_ctrl = Some((ax2, ay2));
                last_cmd = cmd;
            }
            b'Q' | b'q' => {
                let Some(x1) = cursor.next_number() else { break };
                let Some(y1) = cursor.next_number() else { break };
                let Some(x) = cursor.next_number() else { break };
                let Some(y) = cursor.next_number() else { break };
                let (ax1, ay1, ax, ay) = if cmd == b'q' {
                    (cur_x + x1, cur_y + y1, cur_x + x, cur_y + y)
                } else {
                    (x1, y1, x, y)
                };
                flatten_quad(
                    transform.apply(cur_x, cur_y),
                    transform.apply(ax1, ay1),
                    transform.apply(ax, ay),
                    &mut current_pts,
                    0,
                );
                cur_x = ax;
                cur_y = ay;
                last_ctrl = Some((ax1, ay1));
                last_cmd = cmd;
            }
            b'T' | b't' => {
                let Some(x) = cursor.next_number() else { break };
                let Some(y) = cursor.next_number() else { break };
                let (ax1, ay1) = match last_ctrl {
                    Some((lx, ly)) if matches!(last_cmd, b'Q' | b'q' | b'T' | b't') => {
                        (2.0 * cur_x - lx, 2.0 * cur_y - ly)
                    }
                    _ => (cur_x, cur_y),
                };
                let (ax, ay) = if cmd == b't' {
                    (cur_x + x, cur_y + y)
                } else {
                    (x, y)
                };
                flatten_quad(
                    transform.apply(cur_x, cur_y),
                    transform.apply(ax1, ay1),
                    transform.apply(ax, ay),
                    &mut current_pts,
                    0,
                );
                cur_x = ax;
                cur_y = ay;
                last_ctrl = Some((ax1, ay1));
                last_cmd = cmd;
            }
            b'A' | b'a' => {
                let Some(rx) = cursor.next_number() else { break };
                let Some(ry) = cursor.next_number() else { break };
                let Some(x_rot) = cursor.next_number() else { break };
                let Some(large_arc) = cursor.next_flag() else { break };
                let Some(sweep) = cursor.next_flag() else { break };
                let Some(x) = cursor.next_number() else { break };
                let Some(y) = cursor.next_number() else { break };
                let (ax, ay) = if cmd == b'a' {
                    (cur_x + x, cur_y + y)
                } else {
                    (x, y)
                };
                flatten_arc(
                    (cur_x, cur_y),
                    rx,
                    ry,
                    x_rot,
                    large_arc,
                    sweep,
                    (ax, ay),
                    transform,
                    &mut current_pts,
                );
                cur_x = ax;
                cur_y = ay;
                last_ctrl = None;
                last_cmd = cmd;
            }
            b'Z' | b'z' => {
                if !current_pts.is_empty() {
                    subpaths.push(Subpath {
                        points: std::mem::take(&mut current_pts),
                        closed: true,
                    });
                }
                cur_x = start_x;
                cur_y = start_y;
                last_ctrl = None;
                last_cmd = cmd;
                cmd = 0;
            }
            _ => break,
        }
    }

    if !current_pts.is_empty() {
        subpaths.push(Subpath {
            points: current_pts,
            closed: false,
        });
    }

    subpaths
}

fn flatten_cubic(
    p0: (f32, f32),
    p1: (f32, f32),
    p2: (f32, f32),
    p3: (f32, f32),
    out: &mut Vec<(f32, f32)>,
    depth: u8,
) {
    if depth >= MAX_FLATTEN_DEPTH || cubic_is_flat(p0, p1, p2, p3, FLATTEN_TOLERANCE) {
        out.push(p3);
        return;
    }
    let m01 = midpoint(p0, p1);
    let m12 = midpoint(p1, p2);
    let m23 = midpoint(p2, p3);
    let m012 = midpoint(m01, m12);
    let m123 = midpoint(m12, m23);
    let mid = midpoint(m012, m123);

    flatten_cubic(p0, m01, m012, mid, out, depth + 1);
    flatten_cubic(mid, m123, m23, p3, out, depth + 1);
}

fn cubic_is_flat(p0: (f32, f32), p1: (f32, f32), p2: (f32, f32), p3: (f32, f32), tol: f32) -> bool {
    let ux = 3.0 * p1.0 - 2.0 * p0.0 - p3.0;
    let uy = 3.0 * p1.1 - 2.0 * p0.1 - p3.1;
    let vx = 3.0 * p2.0 - 2.0 * p3.0 - p0.0;
    let vy = 3.0 * p2.1 - 2.0 * p3.1 - p0.1;
    let max_d2 = (ux * ux + uy * uy).max(vx * vx + vy * vy);
    max_d2 <= 16.0 * tol * tol
}

fn flatten_quad(
    p0: (f32, f32),
    p1: (f32, f32),
    p2: (f32, f32),
    out: &mut Vec<(f32, f32)>,
    depth: u8,
) {
    if depth >= MAX_FLATTEN_DEPTH || quad_is_flat(p0, p1, p2, FLATTEN_TOLERANCE) {
        out.push(p2);
        return;
    }
    let m01 = midpoint(p0, p1);
    let m12 = midpoint(p1, p2);
    let mid = midpoint(m01, m12);
    flatten_quad(p0, m01, mid, out, depth + 1);
    flatten_quad(mid, m12, p2, out, depth + 1);
}

fn quad_is_flat(p0: (f32, f32), p1: (f32, f32), p2: (f32, f32), tol: f32) -> bool {
    let dx = 2.0 * p1.0 - p0.0 - p2.0;
    let dy = 2.0 * p1.1 - p0.1 - p2.1;
    (dx * dx + dy * dy) <= 16.0 * tol * tol
}

fn midpoint(a: (f32, f32), b: (f32, f32)) -> (f32, f32) {
    (0.5 * (a.0 + b.0), 0.5 * (a.1 + b.1))
}

/// SVG F.6.5 / F.6.6 elliptical arc conversion to polyline segments.
#[allow(clippy::too_many_arguments)]
fn flatten_arc(
    from: (f32, f32),
    rx_in: f32,
    ry_in: f32,
    x_axis_rot_deg: f32,
    large_arc: bool,
    sweep: bool,
    to: (f32, f32),
    transform: Transform2D,
    out: &mut Vec<(f32, f32)>,
) {
    let mut rx = rx_in.abs();
    let mut ry = ry_in.abs();
    if (from.0 - to.0).abs() < 1e-6 && (from.1 - to.1).abs() < 1e-6 {
        return;
    }
    if rx < 1e-6 || ry < 1e-6 {
        out.push(transform.apply(to.0, to.1));
        return;
    }

    let phi = x_axis_rot_deg.to_radians();
    let (sin_phi, cos_phi) = phi.sin_cos();

    let dx2 = 0.5 * (from.0 - to.0);
    let dy2 = 0.5 * (from.1 - to.1);
    let x1p = cos_phi * dx2 + sin_phi * dy2;
    let y1p = -sin_phi * dx2 + cos_phi * dy2;

    // Ensure radii are large enough.
    let lambda = (x1p * x1p) / (rx * rx) + (y1p * y1p) / (ry * ry);
    if lambda > 1.0 {
        let s = lambda.sqrt();
        rx *= s;
        ry *= s;
    }

    let rx2 = rx * rx;
    let ry2 = ry * ry;
    let x1p2 = x1p * x1p;
    let y1p2 = y1p * y1p;

    let num = (rx2 * ry2 - rx2 * y1p2 - ry2 * x1p2).max(0.0);
    let den = (rx2 * y1p2 + ry2 * x1p2).max(1e-12);
    let sign = if large_arc == sweep { -1.0 } else { 1.0 };
    let coef = sign * (num / den).sqrt();

    let cxp = coef * (rx * y1p / ry);
    let cyp = coef * (-ry * x1p / rx);

    let cx = cos_phi * cxp - sin_phi * cyp + 0.5 * (from.0 + to.0);
    let cy = sin_phi * cxp + cos_phi * cyp + 0.5 * (from.1 + to.1);

    let ux = (x1p - cxp) / rx;
    let uy = (y1p - cyp) / ry;
    let vx = (-x1p - cxp) / rx;
    let vy = (-y1p - cyp) / ry;

    let theta1 = vec_angle(1.0, 0.0, ux, uy);
    let mut dtheta = vec_angle(ux, uy, vx, vy);
    if !sweep && dtheta > 0.0 {
        dtheta -= TAU;
    } else if sweep && dtheta < 0.0 {
        dtheta += TAU;
    }

    let approx_dev_r = (rx.max(ry) * transform.avg_scale()).max(1.0);
    let steps = ((dtheta.abs() * approx_dev_r.sqrt() * 2.5).ceil() as usize).clamp(4, 96);

    for step in 1..=steps {
        let t = step as f32 / steps as f32;
        let angle = theta1 + dtheta * t;
        let (sa, ca) = angle.sin_cos();
        let ex = cx + cos_phi * (rx * ca) - sin_phi * (ry * sa);
        let ey = cy + sin_phi * (rx * ca) + cos_phi * (ry * sa);
        out.push(transform.apply(ex, ey));
    }
}

fn vec_angle(ux: f32, uy: f32, vx: f32, vy: f32) -> f32 {
    let dot = ux * vx + uy * vy;
    let cross = ux * vy - uy * vx;
    cross.atan2(dot)
}

// ---------------------------------------------------------------------------
// Stroke expansion & Anti-aliased scanline rasterizer
// ---------------------------------------------------------------------------

enum ResolvedPaint<'a> {
    Solid([u8; 4]),
    Linear {
        inv_transform: Transform2D,
        x1: f32,
        y1: f32,
        dx: f32,
        dy: f32,
        inv_len_sq: f32,
        stops: &'a [GradientStop],
        spread: SpreadMethod,
        alpha_mul: f32,
    },
    Radial {
        inv_transform: Transform2D,
        cx: f32,
        cy: f32,
        r: f32,
        fx: f32,
        fy: f32,
        stops: &'a [GradientStop],
        spread: SpreadMethod,
        alpha_mul: f32,
    },
}

impl<'a> ResolvedPaint<'a> {
    #[inline]
    fn sample(&self, px: f32, py: f32) -> [u8; 4] {
        match *self {
            ResolvedPaint::Solid(c) => c,
            ResolvedPaint::Linear {
                inv_transform,
                x1,
                y1,
                dx,
                dy,
                inv_len_sq,
                stops,
                spread,
                alpha_mul,
            } => {
                let (gx, gy) = inv_transform.apply(px, py);
                let t = if inv_len_sq > 0.0 {
                    ((gx - x1) * dx + (gy - y1) * dy) * inv_len_sq
                } else {
                    0.0
                };
                sample_gradient_stops(stops, apply_spread(t, spread), alpha_mul)
            }
            ResolvedPaint::Radial {
                inv_transform,
                cx,
                cy,
                r,
                fx,
                fy,
                stops,
                spread,
                alpha_mul,
            } => {
                if r <= 1e-6 {
                    let c = stops.last().map_or([0, 0, 0, 0], |s| s.color);
                    return apply_alpha_mul(c, alpha_mul);
                }
                let (gx, gy) = inv_transform.apply(px, py);
                let t = if (fx - cx).abs() < 1e-5 && (fy - cy).abs() < 1e-5 {
                    (gx - cx).hypot(gy - cy) / r
                } else {
                    eval_focal_radial_t(gx, gy, cx, cy, r, fx, fy)
                };
                sample_gradient_stops(stops, apply_spread(t, spread), alpha_mul)
            }
        }
    }
}

fn eval_focal_radial_t(gx: f32, gy: f32, cx: f32, cy: f32, r: f32, fx: f32, fy: f32) -> f32 {
    let dx = gx - fx;
    let dy = gy - fy;
    let d_len_sq = dx * dx + dy * dy;
    if d_len_sq < 1e-12 {
        return 0.0;
    }
    // Solve |(fx + s*dx - cx, fy + s*dy - cy)|^2 = r^2 for s > 0, then t = 1 / s.
    let ox = fx - cx;
    let oy = fy - cy;
    let a = d_len_sq;
    let b = 2.0 * (ox * dx + oy * dy);
    let c = ox * ox + oy * oy - r * r;
    let disc = (b * b - 4.0 * a * c).max(0.0);
    let s = (-b + disc.sqrt()) / (2.0 * a);
    if s > 1e-6 {
        1.0 / s
    } else {
        1.0
    }
}

#[inline]
fn apply_spread(t: f32, spread: SpreadMethod) -> f32 {
    match spread {
        SpreadMethod::Pad => t.clamp(0.0, 1.0),
        SpreadMethod::Repeat => t.rem_euclid(1.0),
        SpreadMethod::Reflect => {
            let m = t.rem_euclid(2.0);
            if m > 1.0 { 2.0 - m } else { m }
        }
    }
}

#[inline]
fn apply_alpha_mul(c: [u8; 4], alpha_mul: f32) -> [u8; 4] {
    let a = ((c[3] as f32) * alpha_mul).round().clamp(0.0, 255.0) as u8;
    [c[0], c[1], c[2], a]
}

fn sample_gradient_stops(stops: &[GradientStop], t: f32, alpha_mul: f32) -> [u8; 4] {
    if stops.is_empty() {
        return [0, 0, 0, 0];
    }
    if stops.len() == 1 || t <= stops[0].offset {
        return apply_alpha_mul(stops[0].color, alpha_mul);
    }
    let last = &stops[stops.len() - 1];
    if t >= last.offset {
        return apply_alpha_mul(last.color, alpha_mul);
    }
    for pair in stops.windows(2) {
        let s0 = pair[0];
        let s1 = pair[1];
        if t <= s1.offset {
            let span = s1.offset - s0.offset;
            let frac = if span > 1e-6 {
                ((t - s0.offset) / span).clamp(0.0, 1.0)
            } else {
                1.0
            };
            let lerp = |a: u8, b: u8| -> u8 {
                (a as f32 + (b as f32 - a as f32) * frac)
                    .round()
                    .clamp(0.0, 255.0) as u8
            };
            let rgba = [
                lerp(s0.color[0], s1.color[0]),
                lerp(s0.color[1], s1.color[1]),
                lerp(s0.color[2], s1.color[2]),
                lerp(s0.color[3], s1.color[3]),
            ];
            return apply_alpha_mul(rgba, alpha_mul);
        }
    }
    apply_alpha_mul(last.color, alpha_mul)
}

fn subpaths_bounds(subpaths: &[Subpath], inv_transform: Option<Transform2D>) -> Option<(f32, f32, f32, f32)> {
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for sp in subpaths {
        for &(x, y) in &sp.points {
            let (px, py) = match inv_transform {
                Some(inv) => inv.apply(x, y),
                None => (x, y),
            };
            min_x = min_x.min(px);
            min_y = min_y.min(py);
            max_x = max_x.max(px);
            max_y = max_y.max(py);
        }
    }
    if min_x.is_finite() && min_y.is_finite() && max_x.is_finite() && max_y.is_finite() {
        Some((min_x, min_y, (max_x - min_x).max(0.0), (max_y - min_y).max(0.0)))
    } else {
        None
    }
}

fn resolve_paint_for_shape<'a>(
    paint: Paint,
    alpha_mul: f32,
    shape_transform: Transform2D,
    subpaths: &[Subpath],
    ctx: &'a SvgContext<'a>,
) -> Option<ResolvedPaint<'a>> {
    if alpha_mul <= 0.0 {
        return None;
    }
    match paint {
        Paint::None => None,
        Paint::Color(c) => {
            let rgba = apply_alpha_mul(c, alpha_mul);
            if rgba[3] == 0 {
                None
            } else {
                Some(ResolvedPaint::Solid(rgba))
            }
        }
        Paint::Gradient(grad_idx) => {
            let grad = ctx.gradients.get(grad_idx)?;
            if grad.stops.is_empty() {
                return None;
            }
            if grad.stops.len() == 1 {
                let rgba = apply_alpha_mul(grad.stops[0].color, alpha_mul);
                return if rgba[3] == 0 {
                    None
                } else {
                    Some(ResolvedPaint::Solid(rgba))
                };
            }

            let grad_to_device = match grad.units {
                GradientUnits::UserSpaceOnUse => shape_transform.mul(grad.transform),
                GradientUnits::ObjectBoundingBox => {
                    let inv_shape = shape_transform.inverse();
                    let (bx, by, bw, bh) = subpaths_bounds(subpaths, inv_shape)?;
                    if bw <= 1e-6 || bh <= 1e-6 {
                        let rgba = apply_alpha_mul(grad.stops[0].color, alpha_mul);
                        return if rgba[3] == 0 {
                            None
                        } else {
                            Some(ResolvedPaint::Solid(rgba))
                        };
                    }
                    let bbox_t = Transform2D {
                        a: bw,
                        b: 0.0,
                        c: 0.0,
                        d: bh,
                        e: bx,
                        f: by,
                    };
                    if inv_shape.is_some() {
                        shape_transform.mul(bbox_t).mul(grad.transform)
                    } else {
                        bbox_t.mul(grad.transform)
                    }
                }
            };

            let Some(inv_transform) = grad_to_device.inverse() else {
                let rgba = apply_alpha_mul(grad.stops[0].color, alpha_mul);
                return if rgba[3] == 0 {
                    None
                } else {
                    Some(ResolvedPaint::Solid(rgba))
                };
            };

            match grad.kind {
                GradientKind::Linear { x1, y1, x2, y2 } => {
                    let dx = x2 - x1;
                    let dy = y2 - y1;
                    let len_sq = dx * dx + dy * dy;
                    let inv_len_sq = if len_sq > 1e-12 { 1.0 / len_sq } else { 0.0 };
                    Some(ResolvedPaint::Linear {
                        inv_transform,
                        x1,
                        y1,
                        dx,
                        dy,
                        inv_len_sq,
                        stops: &grad.stops,
                        spread: grad.spread,
                        alpha_mul,
                    })
                }
                GradientKind::Radial { cx, cy, r, fx, fy } => Some(ResolvedPaint::Radial {
                    inv_transform,
                    cx,
                    cy,
                    r,
                    fx,
                    fy,
                    stops: &grad.stops,
                    spread: grad.spread,
                    alpha_mul,
                }),
            }
        }
    }
}

fn draw_subpaths(
    subpaths: &[Subpath],
    style: &StyleState,
    ctx: &SvgContext<'_>,
    canvas: &mut Canvas,
) {
    if let Some(fill_paint) = style.effective_fill(subpaths, ctx) {
        canvas.fill_subpaths(subpaths, &fill_paint, style.fill_rule);
    }
    if let Some(stroke_paint) = style.effective_stroke(subpaths, ctx) {
        let dev_width = (style.stroke_width * style.transform.avg_scale()).max(0.5);
        let stroke_polys = expand_strokes(
            subpaths,
            dev_width,
            style.stroke_linecap,
            style.stroke_linejoin,
        );
        if !stroke_polys.is_empty() {
            canvas.fill_subpaths(&stroke_polys, &stroke_paint, FillRule::NonZero);
        }
    }
}

fn expand_strokes(
    subpaths: &[Subpath],
    stroke_width: f32,
    linecap: LineCap,
    linejoin: LineJoin,
) -> Vec<Subpath> {
    let half = stroke_width * 0.5;
    let mut out = Vec::new();

    for sp in subpaths {
        let pts = &sp.points;
        if pts.len() < 2 {
            continue;
        }
        let seg_count = if sp.closed { pts.len() } else { pts.len() - 1 };
        for s in 0..seg_count {
            let p0 = pts[s];
            let p1 = pts[(s + 1) % pts.len()];
            let dx = p1.0 - p0.0;
            let dy = p1.1 - p0.1;
            let len = dx.hypot(dy);
            if len < 1e-4 {
                continue;
            }
            let nx = -dy / len * half;
            let ny = dx / len * half;
            let tx = dx / len * half;
            let ty = dy / len * half;

            let (start_ext_x, start_ext_y) = if !sp.closed && s == 0 && linecap == LineCap::Square {
                (-tx, -ty)
            } else {
                (0.0, 0.0)
            };
            let (end_ext_x, end_ext_y) =
                if !sp.closed && s + 1 == seg_count && linecap == LineCap::Square {
                    (tx, ty)
                } else {
                    (0.0, 0.0)
                };

            out.push(Subpath {
                points: vec![
                    (p0.0 + start_ext_x + nx, p0.1 + start_ext_y + ny),
                    (p1.0 + end_ext_x + nx, p1.1 + end_ext_y + ny),
                    (p1.0 + end_ext_x - nx, p1.1 + end_ext_y - ny),
                    (p0.0 + start_ext_x - nx, p0.1 + start_ext_y - ny),
                ],
                closed: true,
            });

            // Round caps at open endpoints.
            if !sp.closed && linecap == LineCap::Round {
                if s == 0 {
                    out.push(make_disc(p0.0, p0.1, half));
                }
                if s + 1 == seg_count {
                    out.push(make_disc(p1.0, p1.1, half));
                }
            }

            // Joins between consecutive segments.
            if (sp.closed || s + 1 < seg_count) && linejoin == LineJoin::Round {
                out.push(make_disc(p1.0, p1.1, half));
            } else if sp.closed || s + 1 < seg_count {
                // Bevel/miter fallback: small disc at vertex prevents hairline cracks at sharp angles.
                out.push(make_disc(p1.0, p1.1, half * 0.98));
            }
        }
    }

    out
}

fn make_disc(cx: f32, cy: f32, r: f32) -> Subpath {
    let steps = ((r * 3.0).ceil() as usize).clamp(8, 24);
    let mut pts = Vec::with_capacity(steps);
    for i in 0..steps {
        let a = -(i as f32 / steps as f32) * TAU;
        let (sa, ca) = a.sin_cos();
        pts.push((cx + r * ca, cy + r * sa));
    }
    Subpath {
        points: pts,
        closed: true,
    }
}

struct Edge {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    y_min: f32,
    y_max: f32,
    dir: i32,
}

struct Canvas {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

impl Canvas {
    fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            rgba: vec![0u8; (width as usize) * (height as usize) * 4],
        }
    }

    fn fill_subpaths(
        &mut self,
        subpaths: &[Subpath],
        paint: &ResolvedPaint<'_>,
        fill_rule: FillRule,
    ) {
        let mut edges = Vec::new();
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;

        for sp in subpaths {
            let pts = &sp.points;
            if pts.len() < 2 {
                continue;
            }
            // For filling, SVG always implicitly closes each subpath.
            let n = pts.len();
            for i in 0..n {
                let p0 = pts[i];
                let p1 = pts[(i + 1) % n];
                if (p0.1 - p1.1).abs() < 1e-6 {
                    continue;
                }
                let (dir, y_min, y_max) = if p0.1 < p1.1 {
                    (1, p0.1, p1.1)
                } else {
                    (-1, p1.1, p0.1)
                };
                min_y = min_y.min(y_min);
                max_y = max_y.max(y_max);
                edges.push(Edge {
                    x0: p0.0,
                    y0: p0.1,
                    x1: p1.0,
                    y1: p1.1,
                    y_min,
                    y_max,
                    dir,
                });
            }
        }

        if edges.is_empty() {
            return;
        }

        let y_start = (min_y.floor() as i32).max(0) as u32;
        let y_end = (max_y.ceil() as i32).min(self.height as i32 - 1);
        if y_end < y_start as i32 {
            return;
        }
        let y_end = y_end as u32;

        let w_usize = self.width as usize;
        let w_f32 = self.width as f32;
        let mut cov = vec![0.0f32; w_usize];
        let mut crossings: Vec<(f32, i32)> = Vec::with_capacity(32);

        for y in y_start..=y_end {
            cov.fill(0.0);

            // 4x vertical supersampling with exact horizontal pixel span coverage.
            for sub in 0..4 {
                let sy = y as f32 + (sub as f32 + 0.5) * 0.25;
                crossings.clear();

                for e in &edges {
                    if sy >= e.y_min && sy < e.y_max {
                        let t = (sy - e.y0) / (e.y1 - e.y0);
                        let x = e.x0 + t * (e.x1 - e.x0);
                        crossings.push((x, e.dir));
                    }
                }

                if crossings.len() < 2 {
                    continue;
                }
                crossings.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));

                let mut winding = 0i32;
                let mut inside = false;
                let mut span_start = 0.0f32;

                for &(x, dir) in &crossings {
                    let was_inside = inside;
                    match fill_rule {
                        FillRule::NonZero => {
                            winding += dir;
                            inside = winding != 0;
                        }
                        FillRule::EvenOdd => {
                            inside = !inside;
                        }
                    }

                    if !was_inside && inside {
                        span_start = x;
                    } else if was_inside && !inside {
                        accumulate_span(&mut cov, w_f32, span_start, x, 0.25);
                    }
                }
            }

            let row_base = (y as usize) * w_usize * 4;
            let py = y as f32 + 0.5;
            for (px, &c) in cov.iter().enumerate() {
                if c <= 0.0 {
                    continue;
                }
                let off = row_base + px * 4;
                let color = paint.sample(px as f32 + 0.5, py);
                blend_rgba_pixel(&mut self.rgba[off..off + 4], color, c.min(1.0));
            }
        }
    }
}

fn accumulate_span(cov: &mut [f32], width_f: f32, x0_raw: f32, x1_raw: f32, weight: f32) {
    let x0 = x0_raw.clamp(0.0, width_f);
    let x1 = x1_raw.clamp(0.0, width_f);
    if x1 <= x0 {
        return;
    }
    let px0 = x0.floor() as usize;
    let px1 = x1.floor() as usize;
    let max_px = cov.len();
    if px0 >= max_px {
        return;
    }
    if px0 == px1 {
        cov[px0] += weight * (x1 - x0);
        return;
    }
    cov[px0] += weight * ((px0 + 1) as f32 - x0);
    let mid_end = px1.min(max_px);
    for slot in &mut cov[(px0 + 1)..mid_end] {
        *slot += weight;
    }
    if px1 < max_px {
        let frac = x1 - px1 as f32;
        if frac > 0.0 {
            cov[px1] += weight * frac;
        }
    }
}

#[inline]
fn blend_rgba_pixel(dst: &mut [u8], src: [u8; 4], coverage: f32) {
    let sa = (src[3] as f32 / 255.0) * coverage;
    if sa <= 0.0 {
        return;
    }
    if sa >= 0.999 {
        dst[0] = src[0];
        dst[1] = src[1];
        dst[2] = src[2];
        dst[3] = 255;
        return;
    }
    let da = dst[3] as f32 / 255.0;
    if da <= 0.0 {
        dst[0] = src[0];
        dst[1] = src[1];
        dst[2] = src[2];
        dst[3] = (sa * 255.0).round().clamp(0.0, 255.0) as u8;
        return;
    }
    let inv_sa = 1.0 - sa;
    let out_a = sa + da * inv_sa;
    if out_a <= 1e-6 {
        return;
    }
    let inv_out_a = 1.0 / out_a;
    dst[0] = ((src[0] as f32 * sa + dst[0] as f32 * da * inv_sa) * inv_out_a)
        .round()
        .clamp(0.0, 255.0) as u8;
    dst[1] = ((src[1] as f32 * sa + dst[1] as f32 * da * inv_sa) * inv_out_a)
        .round()
        .clamp(0.0, 255.0) as u8;
    dst[2] = ((src[2] as f32 * sa + dst[2] as f32 * da * inv_sa) * inv_out_a)
        .round()
        .clamp(0.0, 255.0) as u8;
    dst[3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel_at(img: &PaintImage, x: u32, y: u32) -> [u8; 4] {
        let off = ((y * img.width + x) * 4) as usize;
        [
            img.rgba[off],
            img.rgba[off + 1],
            img.rgba[off + 2],
            img.rgba[off + 3],
        ]
    }

    fn count_opaque_pixels(img: &PaintImage) -> usize {
        img.rgba.chunks_exact(4).filter(|p| p[3] > 20).count()
    }

    #[test]
    fn rect_with_viewbox_scaling_and_rounded_corners() {
        let svg = r##"
            <svg viewBox="0 0 20 20" xmlns="http://www.w3.org/2000/svg">
                <rect x="2" y="2" width="16" height="16" rx="4" fill="#ff6600"/>
            </svg>
        "##;
        let img = rasterize_svg(svg, 40, 40, [0, 0, 0, 255]).expect("valid svg");
        assert_eq!(img.width, 40);
        assert_eq!(img.height, 40);
        // Center is orange.
        assert_eq!(pixel_at(&img, 20, 20), [255, 102, 0, 255]);
        // Outer corner (0, 0) is transparent.
        assert_eq!(pixel_at(&img, 0, 0)[3], 0);
        // Rounded rect top-left corner (4, 4) should be outside the rx=4 (8px scaled) arc.
        assert_eq!(pixel_at(&img, 4, 4)[3], 0);
    }

    #[test]
    fn circle_and_current_color() {
        let svg = r#"<svg viewBox="0 0 32 32"><circle cx="16" cy="16" r="12" fill="currentColor"/></svg>"#;
        let blue = [30, 144, 255, 255];
        let img = rasterize_svg(svg, 32, 32, blue).expect("valid svg");
        assert_eq!(pixel_at(&img, 16, 16), blue);
        assert_eq!(pixel_at(&img, 1, 1)[3], 0);
        // Edge pixel should have anti-aliased partial coverage or non-zero alpha nearby.
        let non_empty = count_opaque_pixels(&img);
        // Area of r=12 circle is ~452 px.
        assert!((400..=520).contains(&non_empty), "circle pixels={non_empty}");
    }

    #[test]
    fn polygon_triangle_and_group_transform() {
        let svg = r##"
            <svg viewBox="0 0 40 40">
                <g transform="translate(10, 5) scale(2)" fill="rgb(10, 200, 50)">
                    <polygon points="5,0 10,10 0,10"/>
                </g>
            </svg>
        "##;
        let img = rasterize_svg(svg, 40, 40, [0, 0, 0, 255]).expect("valid svg");
        // Triangle spans x in [10, 30], y in [5, 25]; centroid is (20, 18).
        assert_eq!(pixel_at(&img, 20, 18), [10, 200, 50, 255]);
        assert_eq!(pixel_at(&img, 2, 2)[3], 0);
    }

    #[test]
    fn evenodd_hole_in_path_subpaths() {
        // Outer square 0..32, inner square 10..22 with same winding; evenodd punches a hole.
        let svg = r#"
            <svg viewBox="0 0 32 32">
                <path fill="black" fill-rule="evenodd"
                      d="M2,2 H30 V30 H2 Z M10,10 H22 V22 H10 Z"/>
            </svg>
        "#;
        let img = rasterize_svg(svg, 32, 32, [0, 0, 0, 255]).expect("valid svg");
        // Ring area is filled.
        assert_eq!(pixel_at(&img, 5, 16), [0, 0, 0, 255]);
        // Center hole is transparent.
        assert_eq!(pixel_at(&img, 16, 16)[3], 0);
    }

    #[test]
    fn path_curves_and_stroke_line() {
        let svg = r##"
            <svg viewBox="0 0 32 32">
                <path d="M4,28 C4,4 28,4 28,28 Z" fill="red" fill-opacity="0.5"/>
                <line x1="2" y1="16" x2="30" y2="16" stroke="white" stroke-width="2"/>
            </svg>
        "##;
        let img = rasterize_svg(svg, 32, 32, [0, 0, 0, 255]).expect("valid svg");
        // Inside the curve below the white line: translucent red.
        let p = pixel_at(&img, 16, 22);
        assert_eq!(p[0], 255);
        assert_eq!(p[1], 0);
        assert!((120..=135).contains(&p[3]), "alpha={}", p[3]);
        // On the white stroke line: white opaque.
        assert_eq!(pixel_at(&img, 16, 16), [255, 255, 255, 255]);
    }

    #[test]
    fn real_world_hn_y18_svg() {
        let y18 = r##"
            <svg height="18" viewBox="0 0 18 18" width="18" xmlns="http://www.w3.org/2000/svg">
                <rect fill="#ff6600" height="18" width="18"/>
                <path d="M4.5 3.5 L9 10.5 L13.5 3.5 H11.5 L9 7.8 L6.5 3.5 Z M8 10.2 V14.5 H10 V10.2 Z" fill="white"/>
            </svg>
        "##;
        // Intrinsic size when target_w/h == 0.
        let img = rasterize_svg(y18, 0, 0, [0, 0, 0, 255]).expect("y18");
        assert_eq!(img.width, 18);
        assert_eq!(img.height, 18);
        // Corner is HN orange.
        assert_eq!(pixel_at(&img, 1, 1), [255, 102, 0, 255]);
        // Stem of 'Y' at (9, 12) is white.
        assert_eq!(pixel_at(&img, 9, 12), [255, 255, 255, 255]);
    }

    #[test]
    fn real_world_github_octicon_with_compact_arcs() {
        // Real GitHub Octicon (check-circle / star style with compact arc flags `a.75.75 0 01...`).
        let octicon = r#"
            <svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" width="16" height="16">
                <path fill="currentColor" fill-rule="evenodd"
                    d="M8 1.5a6.5 6.5 0 100 13 6.5 6.5 0 000-13zM0 8a8 8 0 1116 0A8 8 0 010 8zm11.78-1.72a.75.75 0 00-1.06-1.06L6.75 9.19 5.28 7.72a.75.75 0 00-1.06 1.06l2 2a.75.75 0 001.06 0l4.5-4.5z"/>
            </svg>
        "#;
        let img = rasterize_svg(octicon, 32, 32, [36, 41, 47, 255]).expect("octicon");
        assert_eq!(img.width, 32);
        assert_eq!(img.height, 32);
        // Ring at top (16, 1) should be filled with currentColor.
        assert!(pixel_at(&img, 16, 1)[3] > 200);
        // Interior open space at (16, 8) should be transparent (punched out by evenodd).
        assert_eq!(pixel_at(&img, 16, 8)[3], 0);
        // Total non-transparent pixels should be reasonable for a ring + checkmark.
        let filled = count_opaque_pixels(&img);
        assert!((200..=600).contains(&filled), "octicon pixels={filled}");
    }

    #[test]
    fn preserves_aspect_ratio_and_clamps_dimensions() {
        let svg = r#"<svg viewBox="0 0 100 50"><rect x="0" y="0" width="100" height="50" fill="red"/></svg>"#;
        let img = rasterize_svg(svg, 100, 100, [0, 0, 0, 255]).expect("wide svg");
        assert_eq!(img.width, 100);
        assert_eq!(img.height, 100);
        // Centered vertically: y=0..25 transparent, y=25..75 red, y=75..100 transparent.
        assert_eq!(pixel_at(&img, 50, 10)[3], 0);
        assert_eq!(pixel_at(&img, 50, 50), [255, 0, 0, 255]);
        assert_eq!(pixel_at(&img, 50, 90)[3], 0);

        // Clamped max dimension.
        let huge = rasterize_svg(svg, 5000, 5000, [0, 0, 0, 255]).expect("clamped");
        assert_eq!(huge.width, 1024);
        assert_eq!(huge.height, 1024);
    }

    #[test]
    fn invalid_input_returns_none() {
        assert!(rasterize_svg("not xml at all", 16, 16, [0, 0, 0, 255]).is_none());
        assert!(rasterize_svg("<div>hello</div>", 16, 16, [0, 0, 0, 255]).is_none());
    }

    #[test]
    fn defs_and_use_href_xlink_symbol_and_cycle_guard() {
        let svg = r##"
            <svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" viewBox="0 0 60 40">
                <defs>
                    <rect id="box" width="10" height="10"/>
                    <symbol id="badge" viewBox="0 0 10 10">
                        <circle cx="5" cy="5" r="5" fill="#00aa55"/>
                    </symbol>
                    <g id="cycleA"><use href="#cycleB"/></g>
                    <g id="cycleB"><use href="#cycleA"/></g>
                </defs>
                <!-- Direct defs instance with href, x/y, and inherited fill -->
                <use href="#box" x="5" y="5" fill="#ff3300"/>
                <!-- xlink:href instance with transform and different fill -->
                <use xlink:href="#box" x="20" y="5" fill="#0066ff" transform="translate(5, 0)"/>
                <!-- symbol instance scaled by width/height -->
                <use href="#badge" x="40" y="10" width="16" height="16"/>
                <!-- cyclic use must terminate safely -->
                <use href="#cycleA"/>
            </svg>
        "##;
        let img = rasterize_svg(svg, 60, 40, [0, 0, 0, 255]).expect("valid svg");
        // First <use>: (5..15, 5..15) red-orange
        assert_eq!(pixel_at(&img, 10, 10), [255, 51, 0, 255]);
        // Second <use>: translate(5,0) + x=20 => (25..35, 5..15) blue
        assert_eq!(pixel_at(&img, 30, 10), [0, 102, 255, 255]);
        // Third <use>: <symbol> centered at (48, 18) green
        assert_eq!(pixel_at(&img, 48, 18), [0, 170, 85, 255]);
        // Outside all instances: transparent
        assert_eq!(pixel_at(&img, 1, 1)[3], 0);
    }

    #[test]
    fn linear_gradient_object_bbox_and_xlink_inheritance() {
        let svg = r##"
            <svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" viewBox="0 0 100 20">
                <defs>
                    <linearGradient id="baseStops">
                        <stop offset="0%" stop-color="#ff0000"/>
                        <stop offset="100%" stop-color="#0000ff"/>
                    </linearGradient>
                    <linearGradient id="horiz" xlink:href="#baseStops" x1="0%" y1="0%" x2="100%" y2="0%"/>
                </defs>
                <rect x="0" y="0" width="100" height="20" fill="url(#horiz)"/>
            </svg>
        "##;
        let img = rasterize_svg(svg, 100, 20, [0, 0, 0, 255]).expect("valid svg");
        let left = pixel_at(&img, 1, 10);
        let mid = pixel_at(&img, 50, 10);
        let right = pixel_at(&img, 98, 10);
        // Left near red
        assert!(left[0] > 240 && left[2] < 15 && left[3] == 255, "left={left:?}");
        // Middle near purple (128, 0, 128)
        assert!(
            (115..=140).contains(&mid[0]) && (115..=140).contains(&mid[2]) && mid[3] == 255,
            "mid={mid:?}"
        );
        // Right near blue
        assert!(right[0] < 15 && right[2] > 240 && right[3] == 255, "right={right:?}");
    }

    #[test]
    fn linear_gradient_sqlite_userspace_with_gradient_transform() {
        // Mirrors sqlite370_banner.svg's Inkscape gradient (userSpaceOnUse + gradientTransform + style stops).
        let svg = r##"
            <svg xmlns="http://www.w3.org/2000/svg" width="100mm" height="100mm" viewBox="0 0 100 100">
                <defs>
                    <linearGradient
                        id="linearGradient51"
                        x1="0" y1="0" x2="1" y2="0"
                        gradientUnits="userSpaceOnUse"
                        gradientTransform="matrix(0, -100, -100, 0, 50, 100)"
                        spreadMethod="pad">
                        <stop style="stop-opacity:1;stop-color:#97d9f6" offset="0"/>
                        <stop style="stop-opacity:1;stop-color:#0f80cc" offset="0.66"/>
                        <stop style="stop-opacity:1;stop-color:#0f80cc" offset="1"/>
                    </linearGradient>
                </defs>
                <g transform="matrix(1, 0, 0, -1, 0, 100)">
                    <rect x="0" y="0" width="100" height="100" style="fill:url(#linearGradient51);fill-opacity:1;stroke:none"/>
                </g>
            </svg>
        "##;
        let img = rasterize_svg(svg, 100, 100, [0, 0, 0, 255]).expect("valid svg");
        // Top (y=2 in device space => y=98 in flipped g => t≈0.02): light sky blue (~#97d9f6), NOT black!
        let top = pixel_at(&img, 50, 2);
        assert!(
            top[0] > 120 && top[1] > 190 && top[2] > 230 && top[3] == 255,
            "top={top:?}"
        );
        // Bottom (y=85 in device space => y=15 in flipped g => t=0.85): deep SQLite blue (#0f80cc = [15, 128, 204])
        let bot = pixel_at(&img, 50, 85);
        assert_eq!(bot, [15, 128, 204, 255]);
    }

    #[test]
    fn radial_gradient_fill() {
        let svg = r##"
            <svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 40 40">
                <defs>
                    <radialGradient id="rg" cx="50%" cy="50%" r="50%">
                        <stop offset="0%" stop-color="#ffffff"/>
                        <stop offset="100%" stop-color="#0044aa"/>
                    </radialGradient>
                </defs>
                <rect x="0" y="0" width="40" height="40" fill="url(#rg)"/>
            </svg>
        "##;
        let img = rasterize_svg(svg, 40, 40, [0, 0, 0, 255]).expect("valid svg");
        let center = pixel_at(&img, 20, 20);
        let corner = pixel_at(&img, 1, 1);
        assert!(center[0] > 230 && center[1] > 230 && center[2] > 240, "center={center:?}");
        assert_eq!(corner, [0, 68, 170, 255]);
    }

    #[test]
    fn inline_style_class_rules_and_specificity() {
        // Mirrors ziglang.org/zero.svg inline `<style>` rules and CDATA.
        let svg = r##"
            <svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 60 20">
                <style><![CDATA[
                    /* comment */
                    .st2{fill:#303f42}
                    .st3,.st8{fill-rule:evenodd}
                    .st3{fill:#f0ce41}
                    rect.st9{fill:#f7a41d}
                ]]></style>
                <rect class="st2" x="0" y="0" width="20" height="20" fill="#000000"/>
                <rect class="st3" x="20" y="0" width="20" height="20"/>
                <rect class="st9" x="40" y="0" width="20" height="20"/>
            </svg>
        "##;
        let img = rasterize_svg(svg, 60, 20, [0, 0, 0, 255]).expect("valid svg");
        // CSS `.st2` overrides presentation attr `fill="#000000"`.
        assert_eq!(pixel_at(&img, 10, 10), [0x30, 0x3f, 0x42, 255]);
        assert_eq!(pixel_at(&img, 30, 10), [0xf0, 0xce, 0x41, 255]);
        assert_eq!(pixel_at(&img, 50, 10), [0xf7, 0xa4, 0x1d, 255]);
    }

    #[test]
    fn svg_luminance_and_alpha_mask_test() {
        let svg_luma = r#"
            <svg width="120" viewBox="-10 -10 120 120">
              <mask id="myMask">
                <rect x="0" y="0" width="100" height="100" fill="white" />
                <rect x="0" y="0" width="50" height="100" fill="black" />
              </mask>
              <rect x="-10" y="-10" width="120" height="120" fill="blue" />
              <rect x="10" y="10" width="80" height="80" fill="red" mask="url(#myMask)" />
            </svg>
        "#;
        let img = rasterize_svg(svg_luma, 120, 120, [0, 0, 0, 255]).expect("luma mask svg");
        // Outside the red rect: blue at (0, 0)
        assert_eq!(pixel_at(&img, 5, 5), [0, 0, 255, 255], "background should be blue");
        // Inside masked black area: (30, 50) is in 10..50, so red is masked out -> blue shows through!
        assert_eq!(pixel_at(&img, 35, 50), [0, 0, 255, 255], "masked out area should be blue");
        // Inside masked white area: (70, 50) is in 50..90, so red is visible!
        assert_eq!(pixel_at(&img, 70, 50), [255, 0, 0, 255], "unmasked area should be red");

        let svg_alpha = r#"
            <svg width="120" viewBox="-10 -10 120 120">
              <defs>
                <mask id="myMask" style="mask-type:alpha">
                  <rect x="50" y="0" width="50" height="100" fill="black" />
                </mask>
              </defs>
              <rect x="-10" y="-10" width="120" height="120" fill="blue" />
              <rect x="10" y="10" width="80" height="80" fill="red" mask="url(#myMask)" />
            </svg>
        "#;
        let img = rasterize_svg(svg_alpha, 120, 120, [0, 0, 0, 255]).expect("alpha mask svg");
        assert_eq!(pixel_at(&img, 35, 50), [0, 0, 255, 255], "alpha mask: masked out area should be blue");
        assert_eq!(pixel_at(&img, 70, 50), [255, 0, 0, 255], "alpha mask: unmasked area should be red");
    }
}
