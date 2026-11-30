//! Flat layout output (`LayoutArena`), `DisplayList`, `DrawCmd`, input maps, and hit-testing.

use std::collections::HashMap;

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
        border_radius: u8,
    },
    /// CSS `background-image` / gradient layer (`rect = [x, y, w, h]`).
    BackgroundImage {
        rect: [f32; 4],
        bg: Box<css::BackgroundStyle>,
    },
    /// Four-sided rectangle border (`rect = [x, y, w, h]`, `widths = [top, right, bottom, left]`).
    BorderRect {
        rect: [f32; 4],
        widths: [f32; 4],
        styles: [css::BorderStyle; 4],
        color: Color,
        border_radius: u8,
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
}

/// Intrinsic image dimensions `(width, height)` keyed by the image's `src` string.
#[derive(Clone, Debug, Default)]
pub struct ImageSizes {
    sizes: HashMap<String, (u32, u32)>,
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
        }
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
