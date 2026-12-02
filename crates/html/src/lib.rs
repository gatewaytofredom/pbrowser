//! Resilient HTML 4.01 / real-world HTML tokenizer and pre-order DFS tree builder.

pub mod entities;
pub mod srcset;
pub mod tokenizer;
pub mod tree;

pub use entities::decode_entities;
pub use srcset::{SrcsetCandidate, SrcsetDescriptor, parse_sizes, parse_srcset, select_image_src};
pub use tokenizer::{Token, tokenize, tokenize_mode};
pub use tree::{
    ParsedDocument, ScriptTag, parse_html, parse_html_fragment, parse_html_fragment_with_atoms,
    parse_html_with_atoms, parse_xhtml_with_atoms,
};
