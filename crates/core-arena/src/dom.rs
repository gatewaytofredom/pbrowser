//! Flat pre-order DFS Struct-of-Arrays (SoA) DOM arena.

use crate::atom::{AtomId, AtomTable, CommonAtoms, TextSlice, bloom_mask, bloom_matches};
use crate::tag::TagId;

/// Handle to a node inside `DomArena`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(pub u32);

impl NodeId {
    /// Sentinel value representing "no node".
    pub const NONE: NodeId = NodeId(u32::MAX);
    /// Conventional root node ID when the document is pushed first.
    pub const ROOT: NodeId = NodeId(0);

    #[inline]
    pub const fn index(self) -> usize {
        self.0 as usize
    }

    #[inline]
    pub const fn raw(self) -> u32 {
        self.0
    }

    #[inline]
    pub const fn is_none(self) -> bool {
        self.0 == u32::MAX
    }

    #[inline]
    pub const fn is_some(self) -> bool {
        self.0 != u32::MAX
    }
}

/// Discriminant for nodes in `DomArena`.
#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum NodeKind {
    #[default]
    Document = 0,
    Element = 1,
    Text = 2,
    Comment = 3,
}

/// Single element attribute stored in `DomArena::attrs`.
///
/// `name` is an interned lowercase `AtomId`; `value` slices into `DomArena::text_arena`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct Attr {
    pub name: AtomId,
    pub value: TextSlice,
}

/// Half-open range `[start, end)` into `DomArena::attrs`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct AttrRange {
    pub start: u32,
    pub end: u32,
}

impl AttrRange {
    pub const EMPTY: AttrRange = AttrRange { start: 0, end: 0 };

    #[inline]
    pub const fn len(self) -> usize {
        (self.end - self.start) as usize
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.start == self.end
    }
}

/// Flat pre-order DFS Struct-of-Arrays (SoA) DOM arena.
///
/// # Pre-order DFS Invariant
/// After `finalize_tree()` is called, for every node `i`:
/// - All descendants of `i` occupy the contiguous index range `(i + 1)..subtree_end[i]`.
/// - Direct children of `i` are visited in O(degree) by starting at `i + 1` and jumping
///   to `subtree_end[child]`.
/// - `class_bloom[i]` is the bitwise OR of `bloom_mask(atom)` for every whitespace-separated
///   class token on element `i`.
#[derive(Clone, Debug)]
pub struct DomArena {
    pub kind: Vec<NodeKind>,
    pub tag: Vec<TagId>,
    pub tag_atom: Vec<AtomId>,
    pub parent: Vec<u32>,
    pub subtree_end: Vec<u32>,
    pub class_bloom: Vec<u64>,
    pub id_atom: Vec<AtomId>,
    pub text_slice: Vec<TextSlice>,
    pub attrs_range: Vec<AttrRange>,

    pub attrs: Vec<Attr>,
    pub text_arena: Vec<u8>,
    pub atoms: AtomTable,
    pub common: CommonAtoms,
}

impl Default for DomArena {
    fn default() -> Self {
        Self::new()
    }
}

impl DomArena {
    /// Creates an empty `DomArena` with pre-interned `CommonAtoms`.
    pub fn new() -> Self {
        let mut atoms = AtomTable::new();
        let common = CommonAtoms::new(&mut atoms);
        Self {
            kind: Vec::new(),
            tag: Vec::new(),
            tag_atom: Vec::new(),
            parent: Vec::new(),
            subtree_end: Vec::new(),
            class_bloom: Vec::new(),
            id_atom: Vec::new(),
            text_slice: Vec::new(),
            attrs_range: Vec::new(),
            attrs: Vec::new(),
            text_arena: Vec::new(),
            atoms,
            common,
        }
    }

    /// Creates a `DomArena` with pre-allocated capacity for `node_cap` nodes.
    pub fn with_capacity(node_cap: usize) -> Self {
        Self::with_atoms(AtomTable::new(), node_cap)
    }

    /// Creates a `DomArena` seeded with an existing `AtomTable` (e.g., an origin-persistent
    /// dictionary) so `AtomId`s for known classes/IDs/tags stay identical across navigations.
    pub fn with_atoms(mut atoms: AtomTable, node_cap: usize) -> Self {
        let common = CommonAtoms::new(&mut atoms);
        Self {
            kind: Vec::with_capacity(node_cap),
            tag: Vec::with_capacity(node_cap),
            tag_atom: Vec::with_capacity(node_cap),
            parent: Vec::with_capacity(node_cap),
            subtree_end: Vec::with_capacity(node_cap),
            class_bloom: Vec::with_capacity(node_cap),
            id_atom: Vec::with_capacity(node_cap),
            text_slice: Vec::with_capacity(node_cap),
            attrs_range: Vec::with_capacity(node_cap),
            attrs: Vec::with_capacity(node_cap),
            text_arena: Vec::with_capacity(node_cap * 16),
            atoms,
            common,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.kind.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.kind.is_empty()
    }

    #[inline]
    pub fn root(&self) -> Option<NodeId> {
        if self.kind.is_empty() {
            None
        } else {
            Some(NodeId(0))
        }
    }

    /// Appends UTF-8 bytes into `text_arena` and returns the `TextSlice`.
    #[inline]
    pub fn alloc_text(&mut self, s: &str) -> TextSlice {
        if s.is_empty() {
            return TextSlice::EMPTY;
        }
        let offset = self.text_arena.len() as u32;
        let len = s.len() as u32;
        self.text_arena.extend_from_slice(s.as_bytes());
        TextSlice { offset, len }
    }

    /// Pushes a `Document` root node.
    pub fn push_document(&mut self) -> NodeId {
        let id = self.kind.len() as u32;
        self.kind.push(NodeKind::Document);
        self.tag.push(TagId::Unknown);
        self.tag_atom.push(AtomId::EMPTY);
        self.parent.push(NodeId::NONE.0);
        self.subtree_end.push(id + 1);
        self.class_bloom.push(0);
        self.id_atom.push(AtomId::EMPTY);
        self.text_slice.push(TextSlice::EMPTY);
        self.attrs_range.push(AttrRange::EMPTY);
        NodeId(id)
    }

    /// Pushes an `Element` node in pre-order DFS.
    ///
    /// Tag and attribute names are normalized to ASCII lowercase.
    /// The `id` attribute is interned into `id_atom`, and whitespace-separated tokens
    /// in the `class` attribute are interned and OR-ed into `class_bloom`.
    pub fn push_element(
        &mut self,
        parent: NodeId,
        tag_name: &str,
        attrs: &[(&str, &str)],
    ) -> NodeId {
        let id = self.kind.len() as u32;
        let tag_id = TagId::from_str_ignore_ascii_case(tag_name);
        let tag_atom = self.atoms.intern_ascii_lowercase(tag_name);

        let attr_start = self.attrs.len() as u32;
        let mut bloom = 0u64;
        let mut elem_id_atom = AtomId::EMPTY;

        for &(raw_name, raw_value) in attrs {
            if raw_name.is_empty() {
                continue;
            }
            let name_atom = self.atoms.intern_ascii_lowercase(raw_name);
            let val_slice = self.alloc_text(raw_value);
            if name_atom == self.common.id && elem_id_atom.is_empty() && !raw_value.is_empty() {
                elem_id_atom = self.atoms.intern(raw_value);
            } else if name_atom == self.common.class {
                for cls in raw_value.split_ascii_whitespace() {
                    if !cls.is_empty() {
                        let cls_atom = self.atoms.intern(cls);
                        bloom |= bloom_mask(cls_atom);
                    }
                }
            }
            self.attrs.push(Attr {
                name: name_atom,
                value: val_slice,
            });
        }
        let attr_end = self.attrs.len() as u32;

        self.kind.push(NodeKind::Element);
        self.tag.push(tag_id);
        self.tag_atom.push(tag_atom);
        self.parent.push(parent.0);
        self.subtree_end.push(id + 1);
        self.class_bloom.push(bloom);
        self.id_atom.push(elem_id_atom);
        self.text_slice.push(TextSlice::EMPTY);
        self.attrs_range.push(AttrRange {
            start: attr_start,
            end: attr_end,
        });
        NodeId(id)
    }

    /// Pushes a `Text` node in pre-order DFS.
    pub fn push_text(&mut self, parent: NodeId, text: &str) -> NodeId {
        let id = self.kind.len() as u32;
        let slice = self.alloc_text(text);
        self.kind.push(NodeKind::Text);
        self.tag.push(TagId::Unknown);
        self.tag_atom.push(AtomId::EMPTY);
        self.parent.push(parent.0);
        self.subtree_end.push(id + 1);
        self.class_bloom.push(0);
        self.id_atom.push(AtomId::EMPTY);
        self.text_slice.push(slice);
        self.attrs_range.push(AttrRange::EMPTY);
        NodeId(id)
    }

    /// Pushes a `Comment` node in pre-order DFS.
    pub fn push_comment(&mut self, parent: NodeId, text: &str) -> NodeId {
        let id = self.kind.len() as u32;
        let slice = self.alloc_text(text);
        self.kind.push(NodeKind::Comment);
        self.tag.push(TagId::Unknown);
        self.tag_atom.push(AtomId::EMPTY);
        self.parent.push(parent.0);
        self.subtree_end.push(id + 1);
        self.class_bloom.push(0);
        self.id_atom.push(AtomId::EMPTY);
        self.text_slice.push(slice);
        self.attrs_range.push(AttrRange::EMPTY);
        NodeId(id)
    }

    /// Computes `subtree_end` for every node in O(N), assuming nodes were inserted
    /// in strict pre-order DFS order.
    pub fn finalize_tree(&mut self) {
        let n = self.kind.len();
        for (i, slot) in self.subtree_end.iter_mut().enumerate().take(n) {
            *slot = (i + 1) as u32;
        }
        for i in (1..n).rev() {
            let p = self.parent[i];
            if p != NodeId::NONE.0 && (p as usize) < i {
                let end = self.subtree_end[i];
                if end > self.subtree_end[p as usize] {
                    self.subtree_end[p as usize] = end;
                }
            }
        }
    }

    // ---- Live DOM mutation ----

    /// Creates a detached `Element` node (`parent = NodeId::NONE`).
    /// Does not shift any existing `NodeId`s.
    pub fn create_element(&mut self, tag_name: &str, attrs: &[(&str, &str)]) -> NodeId {
        self.push_element(NodeId::NONE, tag_name, attrs)
    }

    /// Creates a detached `Text` node (`parent = NodeId::NONE`).
    /// Does not shift any existing `NodeId`s.
    pub fn create_text(&mut self, text: &str) -> NodeId {
        self.push_text(NodeId::NONE, text)
    }

    /// Sets or updates an attribute on `id` (case-insensitive ASCII attribute name).
    /// Updates `id_atom` and `class_bloom` when `id` or `class` is modified.
    /// Does not shift any `NodeId`s.
    pub fn set_attr(&mut self, id: NodeId, name: &str, value: &str) {
        if self.kind[id.index()] != NodeKind::Element || name.is_empty() {
            return;
        }
        let name_atom = self.atoms.intern_ascii_lowercase(name);
        let val_slice = self.alloc_text(value);

        let r = self.attrs_range[id.index()];
        let mut found = false;
        for attr in &mut self.attrs[r.start as usize..r.end as usize] {
            if attr.name == name_atom {
                attr.value = val_slice;
                found = true;
                break;
            }
        }
        if !found {
            let new_attr = Attr {
                name: name_atom,
                value: val_slice,
            };
            if r.end as usize == self.attrs.len() {
                self.attrs.push(new_attr);
                self.attrs_range[id.index()].end += 1;
            } else {
                let new_start = self.attrs.len() as u32;
                self.attrs.extend_from_within(r.start as usize..r.end as usize);
                self.attrs.push(new_attr);
                let new_end = self.attrs.len() as u32;
                self.attrs_range[id.index()] = AttrRange {
                    start: new_start,
                    end: new_end,
                };
            }
        }

        if name_atom == self.common.id {
            self.id_atom[id.index()] = if value.is_empty() {
                AtomId::EMPTY
            } else {
                self.atoms.intern(value)
            };
        } else if name_atom == self.common.class {
            let mut bloom = 0u64;
            for cls in value.split_ascii_whitespace() {
                if !cls.is_empty() {
                    let cls_atom = self.atoms.intern(cls);
                    bloom |= bloom_mask(cls_atom);
                }
            }
            self.class_bloom[id.index()] = bloom;
        }
    }

    /// Removes an attribute from `id` (case-insensitive ASCII attribute name).
    /// Returns `true` if the attribute existed and was removed.
    /// Updates `id_atom` and `class_bloom` when `id` or `class` is removed.
    /// Does not shift any `NodeId`s.
    pub fn remove_attr(&mut self, id: NodeId, name: &str) -> bool {
        if self.kind[id.index()] != NodeKind::Element || name.is_empty() {
            return false;
        }
        let Some(name_atom) = self.atoms.lookup_ascii_lowercase(name) else {
            return false;
        };
        let r = self.attrs_range[id.index()];
        let found_idx = self.attrs[r.start as usize..r.end as usize]
            .iter()
            .position(|a| a.name == name_atom)
            .map(|offset| r.start as usize + offset);
        let Some(pos) = found_idx else {
            return false;
        };

        let end = r.end as usize;
        if pos + 1 < end {
            self.attrs.copy_within((pos + 1)..end, pos);
        }
        self.attrs_range[id.index()].end -= 1;

        if name_atom == self.common.id {
            self.id_atom[id.index()] = AtomId::EMPTY;
        } else if name_atom == self.common.class {
            self.class_bloom[id.index()] = 0;
        }
        true
    }

    /// Sets the text content of `id`.
    /// - For `Text` or `Comment` nodes, updates `text_slice` in-place (no `NodeId`s shift).
    /// - For `Element` nodes, replaces all children with a single `Text` node (or removes all
    ///   children if `text` is empty).
    pub fn set_text(&mut self, id: NodeId, text: &str) {
        self.set_text_remap(id, text, &mut |_| {});
    }

    /// Like [`DomArena::set_text`], invoking `on_move` for any shifted node blocks when `id` is an `Element`.
    pub fn set_text_remap(
        &mut self,
        id: NodeId,
        text: &str,
        on_move: &mut impl FnMut(&[(u32, u32, u32)]),
    ) {
        match self.kind[id.index()] {
            NodeKind::Text | NodeKind::Comment => {
                self.text_slice[id.index()] = self.alloc_text(text);
            }
            NodeKind::Element => {
                if text.is_empty() {
                    self.replace_children_remap(id, &[], on_move);
                } else {
                    let t = self.create_text(text);
                    self.replace_children_remap(id, &[t], on_move);
                }
            }
            NodeKind::Document => {}
        }
    }

    /// Appends `child` (and its subtree) as the last child of `parent`, returning `child`'s
    /// updated `NodeId`. Maintains pre-order DFS invariants.
    pub fn append_child(&mut self, parent: NodeId, child: NodeId) -> NodeId {
        self.append_child_remap(parent, child, &mut |_| {})
    }

    /// Like [`DomArena::append_child`], invoking `on_move` for each atomic block rotation
    /// with simultaneous `(old_start, len, new_start)` moves.
    pub fn append_child_remap(
        &mut self,
        mut parent: NodeId,
        mut child: NodeId,
        on_move: &mut impl FnMut(&[(u32, u32, u32)]),
    ) -> NodeId {
        if parent == child {
            return child;
        }
        if self.parent[child.index()] != NodeId::NONE.0 {
            child = self.detach_subtree_remap(child, &mut |moves| {
                apply_moves_to_id(&mut parent, moves);
                on_move(moves);
            });
        }
        let insert_pos = self.subtree_end[parent.index()];
        self.attach_detached_subtree_remap(parent, child, insert_pos, on_move)
    }

    /// Detaches `child` (and its subtree) from `parent`, returning the detached `child`'s
    /// updated `NodeId`, or `None` if `child` is not a direct child of `parent`.
    pub fn remove_child(&mut self, parent: NodeId, child: NodeId) -> Option<NodeId> {
        self.remove_child_remap(parent, child, &mut |_| {})
    }

    /// Like [`DomArena::remove_child`], invoking `on_move` for each atomic block rotation.
    pub fn remove_child_remap(
        &mut self,
        parent: NodeId,
        child: NodeId,
        on_move: &mut impl FnMut(&[(u32, u32, u32)]),
    ) -> Option<NodeId> {
        if self.parent[child.index()] != parent.0 {
            return None;
        }
        Some(self.detach_subtree_remap(child, on_move))
    }

    /// Inserts `new_child` (and its subtree) under `parent` immediately before `ref_child`
    /// (or at the end of `parent` if `ref_child` is `None`). Returns `new_child`'s updated `NodeId`.
    pub fn insert_before(
        &mut self,
        parent: NodeId,
        new_child: NodeId,
        ref_child: Option<NodeId>,
    ) -> NodeId {
        self.insert_before_remap(parent, new_child, ref_child, &mut |_| {})
    }

    /// Like [`DomArena::insert_before`], invoking `on_move` for each atomic block rotation.
    pub fn insert_before_remap(
        &mut self,
        mut parent: NodeId,
        mut new_child: NodeId,
        mut ref_child: Option<NodeId>,
        on_move: &mut impl FnMut(&[(u32, u32, u32)]),
    ) -> NodeId {
        let Some(rc) = ref_child else {
            return self.append_child_remap(parent, new_child, on_move);
        };
        if self.parent[rc.index()] != parent.0 {
            return self.append_child_remap(parent, new_child, on_move);
        }
        if new_child == rc {
            return new_child;
        }
        if self.parent[new_child.index()] != NodeId::NONE.0 {
            new_child = self.detach_subtree_remap(new_child, &mut |moves| {
                apply_moves_to_id(&mut parent, moves);
                if let Some(ref mut r) = ref_child {
                    apply_moves_to_id(r, moves);
                }
                on_move(moves);
            });
        }
        let insert_pos = ref_child.map_or(self.subtree_end[parent.index()], |r| r.0);
        self.attach_detached_subtree_remap(parent, new_child, insert_pos, on_move)
    }

    /// Replaces all children of `parent` with `new_children` in the given order.
    pub fn replace_children(&mut self, parent: NodeId, new_children: &[NodeId]) {
        self.replace_children_remap(parent, new_children, &mut |_| {});
    }

    /// Like [`DomArena::replace_children`], invoking `on_move` for each atomic block rotation.
    pub fn replace_children_remap(
        &mut self,
        mut parent: NodeId,
        new_children: &[NodeId],
        on_move: &mut impl FnMut(&[(u32, u32, u32)]),
    ) {
        let mut pending: Vec<NodeId> = new_children.to_vec();
        // Detach all current children of `parent` from last to first.
        loop {
            let last_child = self.children(parent).last();
            let Some(child) = last_child else {
                break;
            };
            self.detach_subtree_remap(child, &mut |moves| {
                apply_moves_to_id(&mut parent, moves);
                for id in &mut pending {
                    apply_moves_to_id(id, moves);
                }
                on_move(moves);
            });
        }
        for i in 0..pending.len() {
            let child = pending[i];
            self.append_child_remap(parent, child, &mut |moves| {
                apply_moves_to_id(&mut parent, moves);
                for id in &mut pending[(i + 1)..] {
                    apply_moves_to_id(id, moves);
                }
                on_move(moves);
            });
        }
    }

    /// Imports all children of `src_parent` from `src` into `self` under `dst_parent`
    /// immediately before `ref_child` (or at the end if `None`).
    pub fn import_children_from(
        &mut self,
        src: &DomArena,
        src_parent: NodeId,
        dst_parent: NodeId,
        ref_child: Option<NodeId>,
    ) {
        self.import_children_from_remap(src, src_parent, dst_parent, ref_child, &mut |_| {});
    }

    /// Like [`DomArena::import_children_from`], invoking `on_move` for each atomic block rotation.
    pub fn import_children_from_remap(
        &mut self,
        src: &DomArena,
        src_parent: NodeId,
        mut dst_parent: NodeId,
        mut ref_child: Option<NodeId>,
        on_move: &mut impl FnMut(&[(u32, u32, u32)]),
    ) {
        let src_children: Vec<NodeId> = src.children(src_parent).collect();
        for sc in src_children {
            let cloned = self.clone_subtree_detached(src, sc);
            self.insert_before_remap(dst_parent, cloned, ref_child, &mut |moves| {
                apply_moves_to_id(&mut dst_parent, moves);
                if let Some(ref mut r) = ref_child {
                    apply_moves_to_id(r, moves);
                }
                on_move(moves);
            });
        }
    }

    /// Batched [`DomArena::import_children_from_remap`]: clones every child subtree of
    /// `src_parent` into one contiguous detached block, then splices the whole block before
    /// `ref_child` (or at the end of `dst_parent`) with a **single** SoA rotation, i.e. one
    /// O(N) pass per call instead of one per top-level child. `on_move` receives one batch of
    /// moves. Returns the half-open index range `[start, end)` the imported nodes now occupy
    /// (pre-order, so callers can scan just the new nodes).
    pub fn import_children_batch_remap(
        &mut self,
        src: &DomArena,
        src_parent: NodeId,
        dst_parent: NodeId,
        ref_child: Option<NodeId>,
        on_move: &mut impl FnMut(&[(u32, u32, u32)]),
    ) -> std::ops::Range<u32> {
        let roots: Vec<NodeId> = src.children(src_parent).collect();
        self.import_subtrees_batch_remap(src, &roots, dst_parent, ref_child, on_move)
    }

    /// Like [`DomArena::import_children_batch_remap`] for an explicit, document-ordered list of
    /// `src` subtree roots (e.g. a contiguous subset of a fragment's top-level nodes).
    pub fn import_subtrees_batch_remap(
        &mut self,
        src: &DomArena,
        src_roots: &[NodeId],
        dst_parent: NodeId,
        ref_child: Option<NodeId>,
        on_move: &mut impl FnMut(&[(u32, u32, u32)]),
    ) -> std::ops::Range<u32> {
        let ref_child = ref_child.filter(|r| self.parent[r.index()] == dst_parent.0);
        let insert_pos = ref_child.map_or(self.subtree_end[dst_parent.index()], |r| r.0);
        let block_start = self.kind.len() as u32;
        for &sc in src_roots {
            self.clone_subtree_detached(src, sc);
        }
        let block_end = self.kind.len() as u32;
        let len = block_end - block_start;
        if len == 0 {
            return insert_pos..insert_pos;
        }

        // Grow `subtree_end` on the destination parent and all its ancestors.
        let mut cur = Some(dst_parent);
        while let Some(anc) = cur {
            self.subtree_end[anc.index()] += len;
            cur = self.parent(anc);
        }

        if insert_pos == block_start {
            // Appending at the very end of the arena: no rotation needed.
            for idx in block_start..block_end {
                if self.parent[idx as usize] == NodeId::NONE.0 {
                    self.parent[idx as usize] = dst_parent.0;
                }
            }
            return block_start..block_end;
        }
        debug_assert!(insert_pos < block_start);

        // Move `[block_start..block_end)` left to `insert_pos` in one rotation.
        self.rotate_soa_right(insert_pos as usize, block_end as usize, len as usize);
        let shift_left = block_start - insert_pos;
        for idx in insert_pos..(insert_pos + len) {
            let i = idx as usize;
            self.subtree_end[i] -= shift_left;
            self.parent[i] = if self.parent[i] == NodeId::NONE.0 {
                dst_parent.0
            } else {
                self.parent[i] - shift_left
            };
        }
        for idx in (insert_pos + len)..block_end {
            let i = idx as usize;
            self.subtree_end[i] += len;
            let p = self.parent[i];
            if p != NodeId::NONE.0 && p >= insert_pos {
                self.parent[i] = p + len;
            }
        }
        on_move(&[
            (block_start, len, insert_pos),
            (insert_pos, shift_left, insert_pos + len),
        ]);
        insert_pos..insert_pos + len
    }

    fn clone_subtree_detached(&mut self, src: &DomArena, src_root: NodeId) -> NodeId {
        let base = self.kind.len() as u32;
        let src_start = src_root.0;
        let src_end = src.subtree_end[src_root.index()];
        for idx in src_start..src_end {
            let s_id = NodeId(idx);
            let rel_parent = if idx == src_start {
                NodeId::NONE
            } else {
                NodeId(base + (src.parent[idx as usize] - src_start))
            };
            match src.kind(s_id) {
                NodeKind::Element => {
                    let tag_name = src.tag_name(s_id).to_owned();
                    let attr_pairs: Vec<(String, String)> = src
                        .attrs(s_id)
                        .iter()
                        .map(|a| {
                            (
                                src.atoms.resolve(a.name).to_owned(),
                                src.text_slice(a.value).to_owned(),
                            )
                        })
                        .collect();
                    let refs: Vec<(&str, &str)> = attr_pairs
                        .iter()
                        .map(|(k, v)| (k.as_str(), v.as_str()))
                        .collect();
                    self.push_element(rel_parent, &tag_name, &refs);
                }
                NodeKind::Text => {
                    let txt = src.text(s_id).to_owned();
                    self.push_text(rel_parent, &txt);
                }
                NodeKind::Comment => {
                    let txt = src.text(s_id).to_owned();
                    self.push_comment(rel_parent, &txt);
                }
                NodeKind::Document => {
                    self.push_document();
                }
            }
        }
        let len = src_end - src_start;
        for offset in 0..len {
            let s_end = src.subtree_end[(src_start + offset) as usize];
            self.subtree_end[(base + offset) as usize] = base + (s_end - src_start);
        }
        NodeId(base)
    }

    fn rotate_soa_left(&mut self, start: usize, end: usize, mid_offset: usize) {
        self.kind[start..end].rotate_left(mid_offset);
        self.tag[start..end].rotate_left(mid_offset);
        self.tag_atom[start..end].rotate_left(mid_offset);
        self.parent[start..end].rotate_left(mid_offset);
        self.subtree_end[start..end].rotate_left(mid_offset);
        self.class_bloom[start..end].rotate_left(mid_offset);
        self.id_atom[start..end].rotate_left(mid_offset);
        self.text_slice[start..end].rotate_left(mid_offset);
        self.attrs_range[start..end].rotate_left(mid_offset);
    }

    fn rotate_soa_right(&mut self, start: usize, end: usize, k: usize) {
        self.kind[start..end].rotate_right(k);
        self.tag[start..end].rotate_right(k);
        self.tag_atom[start..end].rotate_right(k);
        self.parent[start..end].rotate_right(k);
        self.subtree_end[start..end].rotate_right(k);
        self.class_bloom[start..end].rotate_right(k);
        self.id_atom[start..end].rotate_right(k);
        self.text_slice[start..end].rotate_right(k);
        self.attrs_range[start..end].rotate_right(k);
    }

    fn detach_subtree_remap(
        &mut self,
        child: NodeId,
        on_move: &mut impl FnMut(&[(u32, u32, u32)]),
    ) -> NodeId {
        let src_start = child.0;
        let src_end = self.subtree_end[child.index()];
        let len = src_end - src_start;

        // Subtract `len` from every ancestor of `child`.
        let mut cur = self.parent(child);
        while let Some(anc) = cur {
            self.subtree_end[anc.index()] -= len;
            cur = self.parent(anc);
        }
        self.parent[child.index()] = NodeId::NONE.0;

        let n = self.kind.len() as u32;
        if src_end == n {
            return child;
        }

        // Move `[src_start..src_end)` to the end `[n - len .. n)`.
        self.rotate_soa_left(src_start as usize, n as usize, len as usize);
        let new_start = n - len;
        let shift_up = new_start - src_start;

        // Nodes in `[src_start..new_start)` shifted left by `len`.
        for idx in src_start..new_start {
            self.subtree_end[idx as usize] -= len;
            let p = self.parent[idx as usize];
            if p != NodeId::NONE.0 && p >= src_end {
                self.parent[idx as usize] = p - len;
            }
        }
        // Moved subtree `[new_start..n)` shifted right by `shift_up`.
        for idx in new_start..n {
            self.subtree_end[idx as usize] += shift_up;
            if idx > new_start {
                self.parent[idx as usize] += shift_up;
            }
        }

        let moves = [(src_start, len, new_start), (src_end, n - src_end, src_start)];
        on_move(&moves);
        NodeId(new_start)
    }

    fn attach_detached_subtree_remap(
        &mut self,
        parent: NodeId,
        child: NodeId,
        insert_pos: u32,
        on_move: &mut impl FnMut(&[(u32, u32, u32)]),
    ) -> NodeId {
        debug_assert_eq!(self.parent[child.index()], NodeId::NONE.0);
        let src_start = child.0;
        let src_end = self.subtree_end[child.index()];
        let len = src_end - src_start;

        // Grow `subtree_end` on `parent` and all its ancestors.
        let mut cur = Some(parent);
        while let Some(anc) = cur {
            self.subtree_end[anc.index()] += len;
            cur = self.parent(anc);
        }

        if insert_pos == src_start {
            self.parent[src_start as usize] = parent.0;
            return child;
        }

        if insert_pos < src_start {
            // Move `[src_start..src_end)` left to `insert_pos`.
            self.rotate_soa_right(insert_pos as usize, src_end as usize, len as usize);
            let shift_left = src_start - insert_pos;
            for idx in insert_pos..(insert_pos + len) {
                self.subtree_end[idx as usize] -= shift_left;
                if idx > insert_pos {
                    self.parent[idx as usize] -= shift_left;
                }
            }
            for idx in (insert_pos + len)..src_end {
                self.subtree_end[idx as usize] += len;
                let p = self.parent[idx as usize];
                if p != NodeId::NONE.0 && p >= insert_pos {
                    self.parent[idx as usize] = p + len;
                }
            }
            self.parent[insert_pos as usize] = parent.0;
            let moves = [
                (src_start, len, insert_pos),
                (insert_pos, shift_left, insert_pos + len),
            ];
            on_move(&moves);
            NodeId(insert_pos)
        } else {
            // `insert_pos >= src_end`: move `[src_start..src_end)` right to `insert_pos - len`.
            self.rotate_soa_left(src_start as usize, insert_pos as usize, len as usize);
            let new_start = insert_pos - len;
            let shift_right = new_start - src_start;
            for idx in src_start..new_start {
                self.subtree_end[idx as usize] -= len;
                let p = self.parent[idx as usize];
                if p != NodeId::NONE.0 && p >= src_end {
                    self.parent[idx as usize] = p - len;
                }
            }
            for idx in new_start..insert_pos {
                self.subtree_end[idx as usize] += shift_right;
                if idx > new_start {
                    self.parent[idx as usize] += shift_right;
                }
            }
            let parent_remapped = if parent.0 >= src_end && parent.0 < insert_pos {
                parent.0 - len
            } else {
                parent.0
            };
            self.parent[new_start as usize] = parent_remapped;
            let moves = [
                (src_start, len, new_start),
                (src_end, insert_pos - src_end, src_start),
            ];
            on_move(&moves);
            NodeId(new_start)
        }
    }

    /// Validates all pre-order DFS and bloom filter invariants.
    /// Useful for tests and verification.
    pub fn validate_invariants(&self) -> Result<(), String> {
        let n = self.kind.len();
        if self.tag.len() != n
            || self.tag_atom.len() != n
            || self.parent.len() != n
            || self.subtree_end.len() != n
            || self.class_bloom.len() != n
            || self.id_atom.len() != n
            || self.text_slice.len() != n
            || self.attrs_range.len() != n
        {
            return Err("SoA vector length mismatch".to_string());
        }
        for i in 0..n {
            let p = self.parent[i];
            if i == 0 {
                if p != NodeId::NONE.0 {
                    return Err(format!("root node 0 has non-NONE parent {p}"));
                }
            } else if p != NodeId::NONE.0 && (p as usize) >= i {
                return Err(format!("node {i} has parent {p} >= {i} (violates pre-order DFS)"));
            }
            let end = self.subtree_end[i] as usize;
            if end < i + 1 || end > n {
                return Err(format!("node {i} has invalid subtree_end {end} (n={n})"));
            }
            if p != NodeId::NONE.0 {
                let p_end = self.subtree_end[p as usize] as usize;
                if end > p_end {
                    return Err(format!(
                        "node {i} subtree_end {end} exceeds parent {p} subtree_end {p_end}"
                    ));
                }
            }
            // Verify every node in (i+1)..end has an ancestor chain reaching i
            for (j, &jp) in self.parent.iter().enumerate().take(end).skip(i + 1) {
                if jp == NodeId::NONE.0 || (jp as usize) < i {
                    return Err(format!(
                        "node {j} inside subtree of {i} ({}..{end}) has parent {jp} < {i}",
                        i + 1
                    ));
                }
            }
            // Verify class_bloom has zero false negatives
            if self.kind[i] == NodeKind::Element
                && let Some(cls_str) = self.attr_class(NodeId(i as u32))
            {
                let node_bloom = self.class_bloom[i];
                for cls in cls_str.split_ascii_whitespace() {
                    if !cls.is_empty() {
                        let atom = self
                            .atoms
                            .lookup(cls)
                            .ok_or_else(|| format!("class '{cls}' on node {i} not interned"))?;
                        let mask = bloom_mask(atom);
                        if !bloom_matches(node_bloom, mask) {
                            return Err(format!(
                                "class_bloom false negative for '{cls}' on node {i}"
                            ));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    // ---- Node accessors ----

    #[inline]
    pub fn kind(&self, id: NodeId) -> NodeKind {
        self.kind[id.index()]
    }

    #[inline]
    pub fn tag(&self, id: NodeId) -> TagId {
        self.tag[id.index()]
    }

    #[inline]
    pub fn tag_atom(&self, id: NodeId) -> AtomId {
        self.tag_atom[id.index()]
    }

    #[inline]
    pub fn tag_name(&self, id: NodeId) -> &str {
        self.atoms.resolve(self.tag_atom[id.index()])
    }

    #[inline]
    pub fn parent(&self, id: NodeId) -> Option<NodeId> {
        let p = self.parent[id.index()];
        if p == NodeId::NONE.0 {
            None
        } else {
            Some(NodeId(p))
        }
    }

    #[inline]
    pub fn subtree_end(&self, id: NodeId) -> u32 {
        self.subtree_end[id.index()]
    }

    #[inline]
    pub fn class_bloom(&self, id: NodeId) -> u64 {
        self.class_bloom[id.index()]
    }

    #[inline]
    pub fn id_atom(&self, id: NodeId) -> AtomId {
        self.id_atom[id.index()]
    }

    #[inline]
    pub fn text_slice(&self, slice: TextSlice) -> &str {
        if slice.is_empty() {
            return "";
        }
        let bytes = &self.text_arena[slice.start()..slice.end()];
        // SAFETY: `alloc_text` only ever writes valid UTF-8 `&str` bytes.
        unsafe { std::str::from_utf8_unchecked(bytes) }
    }

    #[inline]
    pub fn text(&self, id: NodeId) -> &str {
        self.text_slice(self.text_slice[id.index()])
    }

    #[inline]
    pub fn atoms(&self) -> &AtomTable {
        &self.atoms
    }

    #[inline]
    pub fn atoms_mut(&mut self) -> &mut AtomTable {
        &mut self.atoms
    }

    #[inline]
    pub fn common_atoms(&self) -> &CommonAtoms {
        &self.common
    }

    // ---- Traversal iterators ----

    /// Iterates direct children of `id` in document order in O(number of direct children).
    #[inline]
    pub fn children(&self, id: NodeId) -> ChildrenIter<'_> {
        let start = id.0 + 1;
        let end = self.subtree_end[id.index()];
        ChildrenIter {
            arena: self,
            cur: start,
            end,
        }
    }

    /// Iterates all descendants of `id` in pre-order DFS.
    #[inline]
    pub fn descendants(&self, id: NodeId) -> DescendantsIter {
        DescendantsIter {
            cur: id.0 + 1,
            end: self.subtree_end[id.index()],
        }
    }

    /// Iterates ancestors of `id`, starting at `parent(id)` up to the root.
    #[inline]
    pub fn ancestors(&self, id: NodeId) -> AncestorsIter<'_> {
        AncestorsIter {
            arena: self,
            cur: self.parent(id),
        }
    }

    /// Returns the immediately preceding `Element` sibling of `id`, if any.
    pub fn prev_element_sibling(&self, id: NodeId) -> Option<NodeId> {
        let parent = self.parent(id)?;
        let mut prev = None;
        for child in self.children(parent) {
            if child == id {
                return prev;
            }
            if self.kind(child) == NodeKind::Element {
                prev = Some(child);
            }
        }
        None
    }

    // ---- Attribute & class helpers ----

    #[inline]
    pub fn attrs(&self, id: NodeId) -> &[Attr] {
        let r = self.attrs_range[id.index()];
        &self.attrs[r.start as usize..r.end as usize]
    }

    /// Looks up an attribute by its pre-interned lowercase `AtomId`.
    #[inline]
    pub fn attr_by_atom(&self, id: NodeId, name: AtomId) -> Option<&str> {
        for attr in self.attrs(id) {
            if attr.name == name {
                return Some(self.text_slice(attr.value));
            }
        }
        None
    }

    /// Looks up an attribute by name (case-insensitive ASCII).
    #[inline]
    pub fn attr(&self, id: NodeId, name: &str) -> Option<&str> {
        let atom = self.atoms.lookup_ascii_lowercase(name)?;
        self.attr_by_atom(id, atom)
    }

    /// Returns the `(name, value)` pair for the `index`-th attribute on `id`, if present.
    #[inline]
    pub fn attr_at(&self, id: NodeId, index: usize) -> Option<(&str, &str)> {
        let attr = self.attrs(id).get(index)?;
        Some((self.atoms.resolve(attr.name), self.text_slice(attr.value)))
    }

    /// Returns `true` if `id` has an attribute with the given `AtomId` (even if empty).
    #[inline]
    pub fn has_attr_by_atom(&self, id: NodeId, name: AtomId) -> bool {
        self.attrs(id).iter().any(|a| a.name == name)
    }

    /// Bloom-accelerated check for whether element `id` has class `class_atom`.
    #[inline]
    pub fn has_class_atom(&self, id: NodeId, class_atom: AtomId) -> bool {
        let mask = bloom_mask(class_atom);
        if !bloom_matches(self.class_bloom[id.index()], mask) {
            return false;
        }
        let target = self.atoms.resolve(class_atom);
        self.attr_class(id)
            .is_some_and(|cls| cls.split_ascii_whitespace().any(|c| c == target))
    }

    /// Bloom-accelerated check for whether element `id` has class `class_name`.
    #[inline]
    pub fn has_class(&self, id: NodeId, class_name: &str) -> bool {
        let Some(atom) = self.atoms.lookup(class_name) else {
            return false;
        };
        self.has_class_atom(id, atom)
    }

    #[inline]
    pub fn attr_id(&self, id: NodeId) -> Option<&str> {
        self.attr_by_atom(id, self.common.id)
    }

    #[inline]
    pub fn attr_class(&self, id: NodeId) -> Option<&str> {
        self.attr_by_atom(id, self.common.class)
    }

    #[inline]
    pub fn attr_href(&self, id: NodeId) -> Option<&str> {
        self.attr_by_atom(id, self.common.href)
    }

    #[inline]
    pub fn attr_src(&self, id: NodeId) -> Option<&str> {
        self.attr_by_atom(id, self.common.src)
    }

    #[inline]
    pub fn attr_style(&self, id: NodeId) -> Option<&str> {
        self.attr_by_atom(id, self.common.style)
    }

    #[inline]
    pub fn attr_type(&self, id: NodeId) -> Option<&str> {
        self.attr_by_atom(id, self.common.r#type)
    }

    #[inline]
    pub fn attr_name(&self, id: NodeId) -> Option<&str> {
        self.attr_by_atom(id, self.common.name)
    }

    #[inline]
    pub fn attr_value(&self, id: NodeId) -> Option<&str> {
        self.attr_by_atom(id, self.common.value)
    }

    #[inline]
    pub fn attr_action(&self, id: NodeId) -> Option<&str> {
        self.attr_by_atom(id, self.common.action)
    }

    #[inline]
    pub fn attr_method(&self, id: NodeId) -> Option<&str> {
        self.attr_by_atom(id, self.common.method)
    }

    #[inline]
    pub fn attr_colspan(&self, id: NodeId) -> Option<&str> {
        self.attr_by_atom(id, self.common.colspan)
    }

    #[inline]
    pub fn attr_rowspan(&self, id: NodeId) -> Option<&str> {
        self.attr_by_atom(id, self.common.rowspan)
    }

    #[inline]
    pub fn attr_width(&self, id: NodeId) -> Option<&str> {
        self.attr_by_atom(id, self.common.width)
    }

    #[inline]
    pub fn attr_height(&self, id: NodeId) -> Option<&str> {
        self.attr_by_atom(id, self.common.height)
    }

    #[inline]
    pub fn attr_alt(&self, id: NodeId) -> Option<&str> {
        self.attr_by_atom(id, self.common.alt)
    }

    #[inline]
    pub fn attr_placeholder(&self, id: NodeId) -> Option<&str> {
        self.attr_by_atom(id, self.common.placeholder)
    }

    #[inline]
    pub fn attr_rel(&self, id: NodeId) -> Option<&str> {
        self.attr_by_atom(id, self.common.rel)
    }

    #[inline]
    pub fn attr_bgcolor(&self, id: NodeId) -> Option<&str> {
        self.attr_by_atom(id, self.common.bgcolor)
    }

    /// Returns the total number of nodes in the subtree rooted at `id` (including `id` itself).
    #[inline]
    pub fn subtree_len(&self, id: NodeId) -> usize {
        (self.subtree_end[id.index()] - id.0) as usize
    }

    /// Computes a bottom-up 64-bit structural Merkle hash for every node's subtree in O(N) time.
    ///
    /// Hashes are completely independent of `AtomTable` ID assignment and node indices, so
    /// structurally identical subtrees across two different `DomArena`s (e.g., shared headers,
    /// sidebars, nav items, or footers across pages on the same site) produce identical hashes.
    pub fn compute_subtree_hashes(&self) -> Vec<u64> {
        const FNV_OFFSET: u64 = 0xcbf29ce484222325;
        const FNV_PRIME: u64 = 0x100000001b3;

        #[inline]
        fn mix_u64(mut h: u64, v: u64) -> u64 {
            h ^= v;
            h = h.wrapping_mul(FNV_PRIME);
            h ^ (h >> 33)
        }

        #[inline]
        fn mix_bytes(mut h: u64, bytes: &[u8]) -> u64 {
            h = mix_u64(h, bytes.len() as u64);
            for &b in bytes {
                h ^= b as u64;
                h = h.wrapping_mul(FNV_PRIME);
            }
            h
        }

        let n = self.kind.len();
        let mut hashes = vec![0u64; n];

        for i in (0..n).rev() {
            let id = NodeId(i as u32);
            let kind = self.kind[i];
            let mut h = mix_u64(FNV_OFFSET, kind as u64);

            match kind {
                NodeKind::Element => {
                    let tag = self.tag[i];
                    if tag != TagId::Unknown {
                        h = mix_u64(h, tag.as_u16() as u64);
                    } else {
                        h = mix_u64(h, 0xFFFF_u64);
                        h = mix_bytes(h, self.atoms.resolve(self.tag_atom[i]).as_bytes());
                    }

                    let attrs = self.attrs(id);
                    h = mix_u64(h, attrs.len() as u64);
                    for attr in attrs {
                        h = mix_bytes(h, self.atoms.resolve(attr.name).as_bytes());
                        h = mix_bytes(h, self.text_slice(attr.value).as_bytes());
                    }
                }
                NodeKind::Text => {
                    h = mix_bytes(h, self.text_slice(self.text_slice[i]).as_bytes());
                }
                NodeKind::Comment | NodeKind::Document => {}
            }

            // Mix direct children's subtree hashes in document order.
            let end = self.subtree_end[i] as usize;
            let mut child = i + 1;
            let mut child_count = 0u64;
            while child < end {
                h = mix_u64(h, hashes[child]);
                child_count += 1;
                child = self.subtree_end[child] as usize;
            }
            hashes[i] = mix_u64(h, child_count);
        }

        hashes
    }

    #[inline]
    pub fn attr_color(&self, id: NodeId) -> Option<&str> {
        self.attr_by_atom(id, self.common.color)
    }

    #[inline]
    pub fn attr_align(&self, id: NodeId) -> Option<&str> {
        self.attr_by_atom(id, self.common.align)
    }

    #[inline]
    pub fn attr_valign(&self, id: NodeId) -> Option<&str> {
        self.attr_by_atom(id, self.common.valign)
    }

    #[inline]
    pub fn attr_border(&self, id: NodeId) -> Option<&str> {
        self.attr_by_atom(id, self.common.border)
    }

    #[inline]
    pub fn attr_cellpadding(&self, id: NodeId) -> Option<&str> {
        self.attr_by_atom(id, self.common.cellpadding)
    }

    #[inline]
    pub fn attr_cellspacing(&self, id: NodeId) -> Option<&str> {
        self.attr_by_atom(id, self.common.cellspacing)
    }

    // ---- Memory accounting ----

    /// Total heap memory used by `DomArena` (all SoA vectors, attrs, text arena, and atoms).
    pub fn memory_bytes(&self) -> usize {
        self.kind.capacity() * std::mem::size_of::<NodeKind>()
            + self.tag.capacity() * std::mem::size_of::<TagId>()
            + self.tag_atom.capacity() * std::mem::size_of::<AtomId>()
            + self.parent.capacity() * std::mem::size_of::<u32>()
            + self.subtree_end.capacity() * std::mem::size_of::<u32>()
            + self.class_bloom.capacity() * std::mem::size_of::<u64>()
            + self.id_atom.capacity() * std::mem::size_of::<AtomId>()
            + self.text_slice.capacity() * std::mem::size_of::<TextSlice>()
            + self.attrs_range.capacity() * std::mem::size_of::<AttrRange>()
            + self.attrs.capacity() * std::mem::size_of::<Attr>()
            + self.text_arena.capacity()
            + self.atoms.memory_bytes()
    }

    /// Average heap memory per DOM node (`0.0` if empty).
    pub fn bytes_per_node(&self) -> f64 {
        if self.kind.is_empty() {
            0.0
        } else {
            self.memory_bytes() as f64 / self.kind.len() as f64
        }
    }
}

/// Helper to update a tracked `NodeId` from a slice of simultaneous `(old_start, len, new_start)` moves.
#[inline]
pub fn apply_moves_to_id(id: &mut NodeId, moves: &[(u32, u32, u32)]) {
    if id.is_none() {
        return;
    }
    for &(old_start, len, new_start) in moves {
        if id.0 >= old_start && id.0 < old_start + len {
            id.0 = new_start + (id.0 - old_start);
            return;
        }
    }
}

/// Direct-children iterator using `subtree_end` jumps.
pub struct ChildrenIter<'a> {
    arena: &'a DomArena,
    cur: u32,
    end: u32,
}

impl Iterator for ChildrenIter<'_> {
    type Item = NodeId;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.cur >= self.end {
            return None;
        }
        let id = NodeId(self.cur);
        self.cur = self.arena.subtree_end[self.cur as usize];
        Some(id)
    }
}

/// Pre-order DFS descendants iterator.
pub struct DescendantsIter {
    cur: u32,
    end: u32,
}

impl Iterator for DescendantsIter {
    type Item = NodeId;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.cur >= self.end {
            return None;
        }
        let id = NodeId(self.cur);
        self.cur += 1;
        Some(id)
    }
}

/// Ancestor chain iterator walking `parent` links toward root.
pub struct AncestorsIter<'a> {
    arena: &'a DomArena,
    cur: Option<NodeId>,
}

impl Iterator for AncestorsIter<'_> {
    type Item = NodeId;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let id = self.cur?;
        self.cur = self.arena.parent(id);
        Some(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_id_size_and_roundtrip() {
        assert_eq!(std::mem::size_of::<TagId>(), 2);
        assert_eq!(TagId::from_str_ignore_ascii_case("DIV"), TagId::Div);
        assert_eq!(TagId::from_str_ignore_ascii_case("Table"), TagId::Table);
        assert_eq!(TagId::from_str_ignore_ascii_case("x-custom"), TagId::Unknown);
        assert!(TagId::Br.is_void());
        assert!(TagId::Img.is_void());
        assert!(!TagId::Div.is_void());
        assert!(TagId::Style.is_raw_text());
        assert!(TagId::Script.is_raw_text());
    }

    #[test]
    fn atom_table_interning_and_case_folding() {
        let mut table = AtomTable::new();
        assert_eq!(table.resolve(AtomId::EMPTY), "");
        let a1 = table.intern("hello");
        let a2 = table.intern("hello");
        assert_eq!(a1, a2);
        assert_eq!(table.resolve(a1), "hello");

        let b1 = table.intern_ascii_lowercase("HREF");
        let b2 = table.intern("href");
        assert_eq!(b1, b2);
        assert_eq!(table.lookup_ascii_lowercase("HrEf"), Some(b1));
        assert_eq!(table.lookup("HREF"), None);

        // Stress table growth
        for i in 0..500 {
            let s = format!("atom_{i}");
            let id = table.intern(&s);
            assert_eq!(table.resolve(id), s);
            assert_eq!(table.lookup(&s), Some(id));
        }
    }

    #[test]
    fn dom_arena_preorder_dfs_and_bloom_invariants() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "HTML", &[]);
        let body = dom.push_element(html, "body", &[("id", "main"), ("class", "page dark-mode")]);
        let div = dom.push_element(body, "div", &[("class", "card featured"), ("data-x", "1")]);
        let p = dom.push_element(div, "p", &[]);
        let t1 = dom.push_text(p, "Hello world");
        let link = dom.push_element(body, "a", &[("href", "https://example.com")]);
        let t2 = dom.push_text(link, "Click");
        dom.finalize_tree();

        dom.validate_invariants().expect("invariants must hold");

        assert_eq!(dom.subtree_end(doc), dom.len() as u32);
        assert_eq!(dom.subtree_end(div), link.0);
        assert_eq!(dom.children(body).collect::<Vec<_>>(), vec![div, link]);
        assert_eq!(dom.descendants(div).collect::<Vec<_>>(), vec![p, t1]);
        assert_eq!(dom.ancestors(t1).collect::<Vec<_>>(), vec![p, div, body, html, doc]);
        assert_eq!(dom.prev_element_sibling(link), Some(div));
        assert_eq!(dom.prev_element_sibling(div), None);

        assert_eq!(dom.text(t1), "Hello world");
        assert_eq!(dom.text(t2), "Click");
        assert_eq!(dom.attr_id(body), Some("main"));
        assert_eq!(dom.attr_href(link), Some("https://example.com"));
        assert_eq!(dom.attr(div, "DATA-X"), Some("1"));

        assert!(dom.has_class(body, "page"));
        assert!(dom.has_class(body, "dark-mode"));
        assert!(!dom.has_class(body, "card"));
        assert!(dom.has_class(div, "featured"));

        assert!(dom.memory_bytes() > 0);
        assert!(dom.bytes_per_node() > 0.0);
    }

    #[test]
    fn subtree_merkle_hashes_are_atom_independent_and_partial_diff_safe() {
        // Build two separate DomArenas with different prior atoms (forcing different AtomIds)
        // and a single changed <li> in a nav list.
        let mut dom_a = DomArena::new();
        let doc_a = dom_a.push_document();
        let body_a = dom_a.push_element(doc_a, "body", &[("data-page", "one")]);
        let nav_a = dom_a.push_element(body_a, "nav", &[("class", "sidebar")]);
        let li1_a = dom_a.push_element(nav_a, "li", &[("class", "active")]);
        dom_a.push_text(li1_a, "Chapter 1");
        let li2_a = dom_a.push_element(nav_a, "li", &[]);
        dom_a.push_text(li2_a, "Chapter 2");
        let li3_a = dom_a.push_element(nav_a, "li", &[]);
        dom_a.push_text(li3_a, "Chapter 3");
        dom_a.finalize_tree();

        let mut dom_b = DomArena::new();
        // Pre-intern unrelated atoms so AtomIds diverge completely from dom_a.
        let _ = dom_b.atoms.intern("unrelated-atom-1");
        let _ = dom_b.atoms.intern("unrelated-atom-2");
        let doc_b = dom_b.push_document();
        let body_b = dom_b.push_element(doc_b, "body", &[("data-page", "two")]);
        let nav_b = dom_b.push_element(body_b, "nav", &[("class", "sidebar")]);
        let li1_b = dom_b.push_element(nav_b, "li", &[]);
        dom_b.push_text(li1_b, "Chapter 1");
        let li2_b = dom_b.push_element(nav_b, "li", &[("class", "active")]);
        dom_b.push_text(li2_b, "Chapter 2");
        let li3_b = dom_b.push_element(nav_b, "li", &[]);
        dom_b.push_text(li3_b, "Chapter 3");
        dom_b.finalize_tree();

        let ha = dom_a.compute_subtree_hashes();
        let hb = dom_b.compute_subtree_hashes();

        // Identical subtree (Chapter 3) must match across arenas despite different AtomIds.
        assert_eq!(ha[li3_a.index()], hb[li3_b.index()]);
        assert_eq!(dom_a.subtree_len(li3_a), 2);
        // Modified subtrees (Chapter 1, Chapter 2, nav, body) must differ.
        assert_ne!(ha[li1_a.index()], hb[li1_b.index()]);
        assert_ne!(ha[li2_a.index()], hb[li2_b.index()]);
        assert_ne!(ha[nav_a.index()], hb[nav_b.index()]);
        assert_ne!(ha[body_a.index()], hb[body_b.index()]);
    }

    #[test]
    fn live_dom_mutations_preserve_invariants() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let ul = dom.push_element(body, "ul", &[("id", "list"), ("class", "todos")]);
        let footer = dom.push_element(body, "footer", &[]);
        dom.finalize_tree();
        dom.validate_invariants().expect("initial invariants");

        // set_attr / remove_attr update id_atom and class_bloom
        dom.set_attr(ul, "class", "todos active");
        dom.set_attr(ul, "data-count", "2");
        assert!(dom.has_class(ul, "active"));
        assert!(dom.has_class(ul, "todos"));
        assert_eq!(dom.attr(ul, "data-count"), Some("2"));
        dom.validate_invariants().expect("after set_attr");

        assert!(dom.remove_attr(ul, "data-count"));
        assert!(!dom.remove_attr(ul, "data-count"));
        assert_eq!(dom.attr(ul, "data-count"), None);
        dom.set_attr(ul, "id", "new-list");
        assert_eq!(dom.atoms.resolve(dom.id_atom(ul)), "new-list");
        assert!(dom.remove_attr(ul, "id"));
        assert_eq!(dom.id_atom(ul), AtomId::EMPTY);
        dom.validate_invariants().expect("after remove_attr");

        // create_element + create_text + append_child (moves into middle of tree)
        let mut tracked_footer = footer;
        let li1 = dom.create_element("li", &[("class", "item")]);
        let t1 = dom.create_text("First");
        let li1 = dom.append_child_remap(li1, t1, &mut |m| apply_moves_to_id(&mut tracked_footer, m));
        // Note: append_child_remap returns child's new id; li1 was parent of t1.
        // Let's re-fetch li1 via parent of t1:
        let t1_id = li1;
        let mut li1 = dom.parent(t1_id).unwrap();
        let mut tracked_ul = ul;
        li1 = dom.append_child_remap(tracked_ul, li1, &mut |m| {
            apply_moves_to_id(&mut tracked_ul, m);
            apply_moves_to_id(&mut tracked_footer, m);
        });
        dom.validate_invariants().expect("after append_child li1");
        assert_eq!(dom.children(tracked_ul).collect::<Vec<_>>(), vec![li1]);

        // set_text on Text node
        let first_text = dom.children(li1).next().unwrap();
        dom.set_text(first_text, "First edited");
        assert_eq!(dom.text(first_text), "First edited");

        // insert_before
        let li0 = dom.create_element("li", &[]);
        let t0 = dom.create_text("Zero");
        dom.append_child(li0, t0);
        // li0 is right before t0, so li0 didn't move:
        let li0_inserted = dom.insert_before_remap(tracked_ul, li0, Some(li1), &mut |m| {
            apply_moves_to_id(&mut tracked_ul, m);
            apply_moves_to_id(&mut li1, m);
            apply_moves_to_id(&mut tracked_footer, m);
        });
        dom.validate_invariants().expect("after insert_before");
        assert_eq!(
            dom.children(tracked_ul).collect::<Vec<_>>(),
            vec![li0_inserted, li1]
        );

        // remove_child
        let detached = dom
            .remove_child_remap(tracked_ul, li0_inserted, &mut |m| {
                apply_moves_to_id(&mut tracked_ul, m);
                apply_moves_to_id(&mut li1, m);
                apply_moves_to_id(&mut tracked_footer, m);
            })
            .expect("li0 was child of ul");
        dom.validate_invariants().expect("after remove_child");
        assert_eq!(dom.parent(detached), None);
        assert_eq!(dom.children(tracked_ul).collect::<Vec<_>>(), vec![li1]);

        // replace_children (re-attach detached li0 and a new li2)
        let li2 = dom.create_element("li", &[]);
        dom.replace_children_remap(tracked_ul, &[li2, detached], &mut |m| {
            apply_moves_to_id(&mut tracked_ul, m);
            apply_moves_to_id(&mut tracked_footer, m);
        });
        dom.validate_invariants().expect("after replace_children");
        assert_eq!(dom.children(tracked_ul).count(), 2);

        // set_text on Element
        dom.set_text_remap(tracked_footer, "Copyright", &mut |m| {
            apply_moves_to_id(&mut tracked_ul, m);
            apply_moves_to_id(&mut tracked_footer, m);
        });
        dom.validate_invariants().expect("after set_text on element");
        let fc = dom.children(tracked_footer).next().unwrap();
        assert_eq!(dom.text(fc), "Copyright");
    }

    #[test]
    fn import_children_from_preserves_invariants() {
        let mut dst = DomArena::new();
        let doc = dst.push_document();
        let body = dst.push_element(doc, "body", &[]);
        let container = dst.push_element(body, "div", &[("id", "c")]);
        let after = dst.push_element(body, "p", &[]);
        dst.finalize_tree();

        let mut src = DomArena::new();
        let sdoc = src.push_document();
        let s1 = src.push_element(sdoc, "span", &[("class", "a b")]);
        src.push_text(s1, "hi");
        let s2 = src.push_element(sdoc, "em", &[]);
        src.push_text(s2, "!");
        src.finalize_tree();

        let mut tracked_after = after;
        dst.import_children_from_remap(&src, sdoc, container, None, &mut |m| {
            apply_moves_to_id(&mut tracked_after, m);
        });
        dst.validate_invariants().expect("after import_children_from");
        assert_eq!(dst.children(container).count(), 2);
        assert_eq!(dst.tag_name(tracked_after), "p");
    }

    #[test]
    fn attr_at_returns_indexed_pair() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let div = dom.push_element(doc, "div", &[("id", "main"), ("data-x", "1")]);
        dom.finalize_tree();

        assert_eq!(dom.attr_at(div, 0), Some(("id", "main")));
        assert_eq!(dom.attr_at(div, 1), Some(("data-x", "1")));
        assert_eq!(dom.attr_at(div, 2), None);
        assert_eq!(dom.attr_at(doc, 0), None);
    }

    #[test]
    fn import_children_batch_matches_per_child_import() {
        fn build_dst() -> (DomArena, NodeId, NodeId, NodeId) {
            let mut dst = DomArena::new();
            let doc = dst.push_document();
            let body = dst.push_element(doc, "body", &[]);
            let p = dst.push_element(body, "p", &[]);
            let script = dst.push_element(p, "script", &[]);
            dst.push_text(p, " | tail");
            let after = dst.push_element(body, "div", &[("id", "after")]);
            dst.push_text(after, "x");
            dst.finalize_tree();
            (dst, p, script, after)
        }
        let mut src = DomArena::new();
        let sdoc = src.push_document();
        let a = src.push_element(sdoc, "a", &[("href", "mailto:x@y")]);
        src.push_text(a, "x@y");
        src.push_text(sdoc, " and ");
        let b = src.push_element(sdoc, "b", &[]);
        let i = src.push_element(b, "i", &[]);
        src.push_text(i, "deep");
        src.finalize_tree();

        // Reference: existing per-child import (one rotation per top-level node).
        let (mut ref_dom, p, script, _) = build_dst();
        let next = ref_dom.children(p).find(|&c| c.0 > script.0);
        ref_dom.import_children_from_remap(&src, sdoc, p, next, &mut |_| {});

        // Batched import with the same insertion point (after the script).
        let (mut dst, p2, script2, after2) = build_dst();
        let mut tracked_after = after2;
        let mut move_batches = 0;
        let next2 = dst.children(p2).find(|&c| c.0 > script2.0);
        let range = dst.import_children_batch_remap(&src, sdoc, p2, next2, &mut |m| {
            move_batches += 1;
            apply_moves_to_id(&mut tracked_after, m);
        });
        dst.validate_invariants().expect("after batch import");
        assert_eq!(move_batches, 1, "whole fragment spliced with a single rotation");
        assert_eq!(range.end - range.start, 6);
        assert_eq!(dst.tag_name(NodeId(range.start)), "a");
        assert_eq!(dst.tag_name(tracked_after), "div");
        assert_eq!(dst.len(), ref_dom.len());
        for idx in 0..dst.len() as u32 {
            let (n1, n2) = (NodeId(idx), NodeId(idx));
            assert_eq!(dst.kind(n1), ref_dom.kind(n2), "kind @{idx}");
            assert_eq!(dst.parent(n1), ref_dom.parent(n2), "parent @{idx}");
            if dst.kind(n1) == NodeKind::Element {
                assert_eq!(dst.tag_name(n1), ref_dom.tag_name(n2), "tag @{idx}");
            } else {
                assert_eq!(dst.text(n1), ref_dom.text(n2), "text @{idx}");
            }
        }

        // Appending at the very end of the arena takes the no-rotation path.
        let (mut tail, _, _, after3) = build_dst();
        let r = tail.import_children_batch_remap(&src, sdoc, after3, None, &mut |_| {
            panic!("no move expected when appending at the arena end")
        });
        tail.validate_invariants().expect("after tail append");
        assert_eq!(tail.children(after3).count(), 4);
        assert_eq!(r.end as usize, tail.len());
    }
}
