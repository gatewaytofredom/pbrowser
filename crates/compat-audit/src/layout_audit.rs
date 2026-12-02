//! Linear-scan layout health auditor over `layout::LayoutArena` and `core_arena::DomArena`.

use std::collections::BTreeMap;

use core_arena::{DomArena, NodeId, NodeKind, TagId};
use layout::LayoutArena;

/// Layout geometry health metrics for a single rendered page.
#[derive(Clone, Debug, Default)]
pub struct LayoutAudit {
    pub viewport_width: f32,
    pub viewport_height: f32,
    pub content_width: f32,
    pub content_height: f32,
    pub total_boxes: usize,
    pub display_cmds: usize,
    pub overflow_x_boxes: usize,
    pub zero_size_visible_elements: usize,
    pub sibling_overlap_pairs: usize,
    pub feature_hits: BTreeMap<String, usize>,
}

/// Scans `LayoutArena` for horizontal overflow, collapsed boxes, and overlapping siblings.
pub fn audit_layout(dom: &DomArena, layout: &LayoutArena) -> LayoutAudit {
    let mut out = LayoutAudit {
        viewport_width: layout.viewport_width,
        viewport_height: layout.viewport_height,
        content_width: layout.content_width,
        content_height: layout.content_height,
        total_boxes: layout.rects.len(),
        display_cmds: layout.display_list.len(),
        ..Default::default()
    };

    let vp_w = layout.viewport_width;

    // 1. Scan flat laid-out rects for horizontal overflow
    for &r in &layout.rects {
        let [x, _y, w, h] = r;
        if w <= 0.0 || h <= 0.0 {
            continue;
        }
        if x + w > vp_w + 2.0 || x < -2.0 {
            out.overflow_x_boxes += 1;
        }
    }

    if out.overflow_x_boxes > 0 || layout.content_width > vp_w + 2.0 {
        *out.feature_hits
            .entry("layout:health:horizontal-overflow".to_string())
            .or_insert(0) += out.overflow_x_boxes.max(1);
    }

    // 2. Scan DOM elements for zero-size visible boxes and sibling overlap
    let mut child_rects: Vec<[f32; 4]> = Vec::with_capacity(32);
    let mut svg_until: u32 = 0;

    for i in 0..dom.len() {
        let id = NodeId(i as u32);
        if dom.kind(id) != NodeKind::Element {
            continue;
        }
        let in_svg = (i as u32) < svg_until;
        let tag = dom.tag(id);
        let sub_end = dom.subtree_end(id);
        if tag == TagId::Svg && sub_end > svg_until {
            svg_until = sub_end;
        }
        if in_svg {
            continue;
        }
        if matches!(
            tag,
            TagId::Html
                | TagId::Head
                | TagId::Title
                | TagId::Meta
                | TagId::Link
                | TagId::Style
                | TagId::Script
                | TagId::Base
                | TagId::Noscript
                | TagId::Br
                | TagId::Wbr
                | TagId::Col
                | TagId::Colgroup
                | TagId::Source
                | TagId::Track
                | TagId::Template
        ) {
            continue;
        }

        let rect = layout.rect_of(id);
        // Check if a container element with direct text/element children collapsed to 0x0
        let has_children = dom.subtree_end(id) as usize > i + 1;
        if has_children && rect[2] <= 0.0 && rect[3] <= 0.0 {
            out.zero_size_visible_elements += 1;
        }

        // Check direct element children for significant overlap (O(k^2) capped at 32 siblings per parent)
        child_rects.clear();
        for child in dom.children(id) {
            if dom.kind(child) != NodeKind::Element {
                continue;
            }
            let cr = layout.rect_of(child);
            if cr[2] >= 4.0 && cr[3] >= 4.0 {
                child_rects.push(cr);
                if child_rects.len() >= 32 {
                    break;
                }
            }
        }

        for a_idx in 0..child_rects.len() {
            let a = child_rects[a_idx];
            let area_a = a[2] * a[3];
            for &b in &child_rects[(a_idx + 1)..] {
                let ix1 = a[0].max(b[0]);
                let iy1 = a[1].max(b[1]);
                let ix2 = (a[0] + a[2]).min(b[0] + b[2]);
                let iy2 = (a[1] + a[3]).min(b[1] + b[3]);
                if ix2 > ix1 + 1.0 && iy2 > iy1 + 1.0 {
                    let inter = (ix2 - ix1) * (iy2 - iy1);
                    let min_area = area_a.min(b[2] * b[3]);
                    if min_area > 0.0 && inter / min_area > 0.25 {
                        out.sibling_overlap_pairs += 1;
                    }
                }
            }
        }
    }

    if out.sibling_overlap_pairs > 0 {
        *out.feature_hits
            .entry("layout:health:sibling-overlap".to_string())
            .or_insert(0) += out.sibling_overlap_pairs;
    }

    out
}
