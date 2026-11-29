//! Core SoA DOM arena, string interner, tag IDs, and bloom filter primitives for `pbrowser`.

pub mod atom;
pub mod dom;
pub mod tag;

pub use atom::{AtomId, AtomTable, CommonAtoms, TextSlice, bloom_mask, bloom_matches};
pub use dom::{AncestorsIter, Attr, AttrRange, ChildrenIter, DescendantsIter, DomArena, NodeId, NodeKind};
pub use tag::TagId;
