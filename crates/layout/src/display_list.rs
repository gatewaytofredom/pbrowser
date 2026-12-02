//! Flat layout output (`LayoutArena`), `DisplayList`, `DrawCmd`, input maps, and hit-testing.

use std::collections::HashMap;
use std::sync::OnceLock;

use core_arena::{DomArena, NodeId, NodeKind, TagId};
use css::Color;

use crate::fonts::FontId;

/// Flat list of paint commands emitted in back-to-front paint order.
pub type DisplayList = Vec<DrawCmd>;

/// Paint primitives consumed by `crates/paint`.
#[derive(Clone, Debug, PartialEq)]
pub enum DrawCmd {
    /// Solid filled rectangle (`rect = [x, y, w, h]`).
    FillRect {
        rect: [f32; 4],
        color: Color,
        border_radius: [u8; 4],
    },
    /// CSS `background-image` / gradient layer (`rect = [x, y, w, h]`).
    BackgroundImage {
        rect: [f32; 4],
        bg: Box<css::BackgroundStyle>,
        border_radius: [u8; 4],
    },
    /// Four-sided rectangle border (`rect = [x, y, w, h]`, `widths = [top, right, bottom, left]`).
    BorderRect {
        rect: [f32; 4],
        widths: [f32; 4],
        styles: [css::BorderStyle; 4],
        color: Color,
        border_radius: [u8; 4],
    },
    /// Text run positioned at `(x, y)` (top of text box) with explicit `baseline` Y coordinate.
    DrawText {
        x: f32,
        y: f32,
        baseline: f32,
        text: String,
        font_id: FontId,
        font_size: f32,
        color: Color,
        /// Advance width of the run in CSS px (letter-spacing included) as computed by layout;
        /// `f32::INFINITY` when unknown. Lets the rasterizer cull runs left of the clip in O(1).
        width: f32,
        /// CSS `letter-spacing` added after every glyph (`0.0` = normal).
        letter_spacing: f32,
    },
    /// Replaced image box (`rect = [x, y, w, h]`).
    DrawImage {
        rect: [f32; 4],
        src: String,
        alt: String,
        node_id: NodeId,
    },
    /// Inline `<svg>` element serialized to XML and rasterized with `current_color`.
    DrawSvg {
        rect: [f32; 4],
        xml: String,
        current_color: Color,
    },
    /// Straight line segment (used for underlines, line-through, `<hr>`, focus cursors).
    DrawLine {
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        thickness: f32,
        color: Color,
    },
    /// Push an axis-aligned clip rectangle (`rect = [x, y, w, h]`).
    PushClip { rect: [f32; 4] },
    /// Pop the most recently pushed clip rectangle.
    PopClip,
    /// Push a rounded-rectangle clip (`rect = [x, y, w, h]`, `radii = [tl, tr, br, bl]`).
    PushRoundedClip { rect: [f32; 4], radii: [f32; 4] },
    /// Pop the most recently pushed rounded-rectangle clip.
    PopRoundedClip,
    /// CSS `outline` ring around element's border-box `rect` (`outset = offset + width`).
    OutlineRect {
        rect: [f32; 4],
        width: f32,
        style: css::BorderStyle,
        color: Color,
        offset: f32,
        border_radius: [u8; 4],
    },
    /// Enter a `position: fixed` viewport-pinned layer (ignores `scroll_x`/`scroll_y` and ancestor scroll clips).
    PushFixedLayer,
    /// Leave a `position: fixed` viewport-pinned layer.
    PopFixedLayer,
}

impl DrawCmd {
    /// Conservative axis-aligned bounds `[x, y, w, h]` of the pixels this command can touch
    /// (before any clip). `None` for state-only commands (clips and fixed-layer markers).
    /// Text width may be `f32::INFINITY` when layout did not record it.
    pub fn bounds(&self) -> Option<[f32; 4]> {
        // Slack for anti-aliasing, glyph overhang and border-image outsets.
        const PAD: f32 = 4.0;
        let padded = |r: &[f32; 4]| [r[0] - PAD, r[1] - PAD, r[2] + 2.0 * PAD, r[3] + 2.0 * PAD];
        match self {
            DrawCmd::FillRect { rect, .. }
            | DrawCmd::BackgroundImage { rect, .. }
            | DrawCmd::BorderRect { rect, .. }
            | DrawCmd::DrawImage { rect, .. }
            | DrawCmd::DrawSvg { rect, .. } => Some(padded(rect)),
            DrawCmd::OutlineRect { rect, width, offset, .. } => {
                let o = width + offset.max(0.0);
                Some(padded(&[rect[0] - o, rect[1] - o, rect[2] + 2.0 * o, rect[3] + 2.0 * o]))
            }
            DrawCmd::DrawText { x, y, baseline, font_size, width, .. } => {
                let top = y.min(baseline - font_size * 1.2);
                let bottom = (y + font_size * 1.8).max(baseline + font_size * 0.8);
                Some(padded(&[*x, top, *width, bottom - top]))
            }
            DrawCmd::DrawLine { x1, y1, x2, y2, thickness, .. } => Some(padded(&[
                x1.min(*x2) - thickness,
                y1.min(*y2) - thickness,
                (x2 - x1).abs() + 2.0 * thickness,
                (y2 - y1).abs() + 2.0 * thickness,
            ])),
            DrawCmd::PushClip { .. }
            | DrawCmd::PopClip
            | DrawCmd::PushRoundedClip { .. }
            | DrawCmd::PopRoundedClip
            | DrawCmd::PushFixedLayer
            | DrawCmd::PopFixedLayer => None,
        }
    }
}

/// Minimum number of display-list commands summarized by one [`PaintChunk`].
pub const PAINT_CHUNK_LEN: usize = 64;

/// Summary of a run of consecutive display-list commands `start..end`, letting the rasterizer
/// skip an off-screen run in O(1). Runs only end where the clip nesting depth is zero, so a
/// run is normally balanced.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PaintChunk {
    pub start: usize,
    pub end: usize,
    /// Document-space vertical extent of everything the chunk draws.
    pub y0: f32,
    pub y1: f32,
    /// `true` if skipping the chunk leaves rasterizer state unchanged: clip pushes and pops
    /// balance within the chunk and it contains no fixed-layer markers.
    pub skippable: bool,
}

/// Partitions `cmds` into contiguous chunks of at least [`PAINT_CHUNK_LEN`] commands, cut only
/// where no clip is open, and summarizes each.
pub fn build_paint_chunks(cmds: &[DrawCmd]) -> Vec<PaintChunk> {
    let mut out = Vec::with_capacity(cmds.len() / PAINT_CHUNK_LEN + 1);
    let new_chunk = |start| PaintChunk {
        start,
        end: start,
        y0: f32::INFINITY,
        y1: f32::NEG_INFINITY,
        skippable: true,
    };
    let mut cur = new_chunk(0);
    let mut depth = 0i32;
    for (i, cmd) in cmds.iter().enumerate() {
        match cmd {
            DrawCmd::PushClip { .. } | DrawCmd::PushRoundedClip { .. } => depth += 1,
            DrawCmd::PopClip | DrawCmd::PopRoundedClip => {
                depth -= 1;
                if depth < 0 {
                    cur.skippable = false;
                    depth = 0;
                }
            }
            DrawCmd::PushFixedLayer | DrawCmd::PopFixedLayer => cur.skippable = false,
            _ => {}
        }
        if let Some(b) = cmd.bounds() {
            cur.y0 = cur.y0.min(b[1]);
            cur.y1 = cur.y1.max(b[1] + b[3]);
        }
        cur.end = i + 1;
        if depth == 0 && cur.end - cur.start >= PAINT_CHUNK_LEN {
            out.push(cur);
            cur = new_chunk(i + 1);
        }
    }
    if cur.end > cur.start {
        cur.skippable &= depth == 0;
        out.push(cur);
    }
    out
}

/// Intrinsic image dimensions `(width, height)` keyed by the image's `src` string,
/// plus optional per-node selected image URLs (from `<picture><source>` / `srcset`).
#[derive(Clone, Debug, Default)]
pub struct ImageSizes {
    sizes: HashMap<String, (u32, u32)>,
    selected_srcs: HashMap<NodeId, String>,
}

impl ImageSizes {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, src: impl Into<String>, width: u32, height: u32) {
        self.sizes.insert(src.into(), (width, height));
    }

    pub fn get(&self, src: &str) -> Option<(u32, u32)> {
        self.sizes.get(src).copied()
    }

    pub fn insert_selected_src(&mut self, node: NodeId, src: impl Into<String>) {
        self.selected_srcs.insert(node, src.into());
    }

    pub fn selected_src(&self, node: NodeId) -> Option<&str> {
        self.selected_srcs.get(&node).map(String::as_str)
    }

    pub fn clear_selected_srcs(&mut self) {
        self.selected_srcs.clear();
    }

    pub fn len(&self) -> usize {
        self.sizes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sizes.is_empty()
    }
}

/// Live form control values (e.g. user-typed input/textarea text) keyed by `NodeId`.
pub type FormValues = HashMap<NodeId, String>;

/// Classification of the interactive target found by `LayoutArena::hit_test`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HitKind {
    Normal,
    Link { node_id: NodeId, href: String },
    TextInput { node_id: NodeId },
    SubmitButton { node_id: NodeId },
    Button { node_id: NodeId },
    Checkbox { node_id: NodeId },
    Radio { node_id: NodeId },
    Select { node_id: NodeId },
    Textarea { node_id: NodeId },
}

/// Result of hit-testing a document-space point `(x, y)` against `LayoutArena`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HitResult {
    /// Deepest DOM node whose laid-out box contains `(x, y)`.
    pub node_id: NodeId,
    /// Primary interactive classification of this hit.
    pub kind: HitKind,
    /// Nearest enclosing `<a href="...">` element, if any.
    pub link_node: Option<NodeId>,
    /// `href` attribute of `link_node`, if any.
    pub link_href: Option<String>,
    /// Nearest interactive form control (`<input>`, `<button>`, `<textarea>`, `<select>`), if any.
    pub control_node: Option<NodeId>,
}

/// Flat layout output arena and display list produced by `layout_document`.
#[derive(Clone, Debug)]
pub struct LayoutArena {
    /// Flat hit-testable boxes `[x, y, w, h]` in paint order (back to front).
    pub rects: Vec<[f32; 4]>,
    /// Parallel `NodeId` for each entry in `rects`.
    pub node_ids: Vec<NodeId>,
    /// Per-DOM-node bounding box indexed directly by `NodeId::index()` (`[0.0; 4]` if not laid out).
    pub node_rects: Vec<[f32; 4]>,
    /// Total laid-out document width in CSS pixels.
    pub content_width: f32,
    /// Total laid-out document height in CSS pixels.
    pub content_height: f32,
    /// Viewport width used for layout.
    pub viewport_width: f32,
    /// Viewport height used for layout.
    pub viewport_height: f32,
    /// Resolved page canvas background color (from `body`/`html`, defaulting to white).
    pub page_background: Color,
    /// Flat paint command list.
    pub display_list: DisplayList,
    /// Half-open `rects` index ranges belonging to viewport-pinned `position: fixed` layers.
    pub(crate) fixed_rect_ranges: Vec<(usize, usize)>,
    /// Lazily built chunk summaries of `display_list` (see [`LayoutArena::paint_chunks`]).
    chunk_index: OnceLock<(usize, Vec<PaintChunk>)>,
}

impl LayoutArena {
    pub fn new(node_count: usize, viewport_width: f32, viewport_height: f32) -> Self {
        Self {
            rects: Vec::with_capacity(node_count),
            node_ids: Vec::with_capacity(node_count),
            node_rects: vec![[0.0; 4]; node_count],
            content_width: viewport_width,
            content_height: 0.0,
            viewport_width,
            viewport_height,
            page_background: Color::WHITE,
            display_list: Vec::with_capacity(node_count * 2),
            fixed_rect_ranges: Vec::new(),
            chunk_index: OnceLock::new(),
        }
    }

    /// Chunk summaries for the rasterizer's off-screen skipping, built on first use. Returns an
    /// empty slice (no skipping) if `display_list` changed length since the index was built.
    pub fn paint_chunks(&self) -> &[PaintChunk] {
        let (len, chunks) = self
            .chunk_index
            .get_or_init(|| (self.display_list.len(), build_paint_chunks(&self.display_list)));
        if *len == self.display_list.len() { chunks } else { &[] }
    }

    /// Returns `true` if `rect_idx` belongs to a viewport-pinned `position: fixed` layer.
    #[inline]
    pub(crate) fn is_fixed_rect(&self, rect_idx: usize) -> bool {
        self.fixed_rect_ranges
            .iter()
            .any(|&(start, end)| rect_idx >= start && rect_idx < end)
    }

    /// Records a laid-out box for `node_id` in both the flat paint-order list and `node_rects`.
    #[inline]
    pub fn push_box(&mut self, node_id: NodeId, rect: [f32; 4]) {
        self.rects.push(rect);
        self.node_ids.push(node_id);
        self.record_node_rect(node_id, rect);
    }

    /// Updates the bounding box for `node_id` in `node_rects` (unions multiple fragments).
    #[inline]
    pub fn record_node_rect(&mut self, node_id: NodeId, rect: [f32; 4]) {
        let idx = node_id.index();
        if idx >= self.node_rects.len() {
            return;
        }
        let cur = self.node_rects[idx];
        if cur[2] <= 0.0 && cur[3] <= 0.0 {
            self.node_rects[idx] = rect;
        } else {
            let x1 = cur[0].min(rect[0]);
            let y1 = cur[1].min(rect[1]);
            let x2 = (cur[0] + cur[2]).max(rect[0] + rect[2]);
            let y2 = (cur[1] + cur[3]).max(rect[1] + rect[3]);
            self.node_rects[idx] = [x1, y1, (x2 - x1).max(0.0), (y2 - y1).max(0.0)];
        }
    }

    /// Returns the bounding box `[x, y, w, h]` for a given `NodeId`.
    #[inline]
    pub fn rect_of(&self, node_id: NodeId) -> [f32; 4] {
        self.node_rects
            .get(node_id.index())
            .copied()
            .unwrap_or([0.0; 4])
    }

    /// O(N) reverse linear scan hit-test returning the topmost `NodeId` at `(x, y)`.
    pub fn hit_test_node(&self, x: f32, y: f32) -> Option<NodeId> {
        for i in (0..self.rects.len()).rev() {
            let r = self.rects[i];
            if r[2] > 0.0
                && r[3] > 0.0
                && x >= r[0]
                && x <= r[0] + r[2]
                && y >= r[1]
                && y <= r[1] + r[3]
            {
                return Some(self.node_ids[i]);
            }
        }
        None
    }

    /// O(N) reverse linear scan hit-test returning `HitResult` with enclosing `<a href>` and
    /// interactive form control metadata.
    pub fn hit_test(&self, dom: &DomArena, x: f32, y: f32) -> Option<HitResult> {
        let node_id = self.hit_test_node(x, y)?;
        let mut link_node = None;
        let mut link_href = None;
        let mut control_node = None;
        let mut control_kind = None;

        // Walk `node_id` and its ancestors up to root.
        let mut cur = Some(node_id);
        while let Some(id) = cur {
            if dom.kind(id) == NodeKind::Element {
                let tag = dom.tag(id);
                if control_node.is_none()
                    && let Some(kind) = classify_control(dom, id, tag)
                {
                    control_node = Some(id);
                    control_kind = Some(kind);
                }
                if link_node.is_none()
                    && tag == TagId::A
                    && let Some(href) = dom.attr_href(id)
                {
                    link_node = Some(id);
                    link_href = Some(href.to_string());
                }
            }
            cur = dom.parent(id);
        }

        let kind = if let Some(ck) = control_kind {
            ck
        } else if let (Some(ln), Some(href)) = (link_node, link_href.clone()) {
            HitKind::Link {
                node_id: ln,
                href,
            }
        } else {
            HitKind::Normal
        };

        Some(HitResult {
            node_id,
            kind,
            link_node,
            link_href,
            control_node,
        })
    }

    /// Approximate heap memory used by `LayoutArena`.
    pub fn memory_bytes(&self) -> usize {
        self.rects.capacity() * std::mem::size_of::<[f32; 4]>()
            + self.node_ids.capacity() * std::mem::size_of::<NodeId>()
            + self.node_rects.capacity() * std::mem::size_of::<[f32; 4]>()
            + self.display_list.capacity() * std::mem::size_of::<DrawCmd>()
    }
}

fn classify_control(dom: &DomArena, id: NodeId, tag: TagId) -> Option<HitKind> {
    match tag {
        TagId::Input => {
            let ty = dom.attr_type(id).unwrap_or("text");
            if ty.eq_ignore_ascii_case("hidden") {
                None
            } else if ty.eq_ignore_ascii_case("submit") {
                Some(HitKind::SubmitButton { node_id: id })
            } else if ty.eq_ignore_ascii_case("button") || ty.eq_ignore_ascii_case("reset") {
                Some(HitKind::Button { node_id: id })
            } else if ty.eq_ignore_ascii_case("checkbox") {
                Some(HitKind::Checkbox { node_id: id })
            } else if ty.eq_ignore_ascii_case("radio") {
                Some(HitKind::Radio { node_id: id })
            } else {
                Some(HitKind::TextInput { node_id: id })
            }
        }
        TagId::Button => {
            let ty = dom.attr_type(id).unwrap_or("submit");
            if ty.eq_ignore_ascii_case("button") || ty.eq_ignore_ascii_case("reset") {
                Some(HitKind::Button { node_id: id })
            } else {
                Some(HitKind::SubmitButton { node_id: id })
            }
        }
        TagId::Textarea => Some(HitKind::Textarea { node_id: id }),
        TagId::Select => Some(HitKind::Select { node_id: id }),
        _ => None,
    }
}

// `DrawText` (the largest variant, 56 B payload) must keep the whole enum within 72 bytes so the
// display list stays dense; grow a variant only behind a `Box`.
const _: () = assert!(std::mem::size_of::<DrawCmd>() <= 72);
