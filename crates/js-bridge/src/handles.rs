//! Zero-wrapper `HostHandle(u32)` encoding and stable `NodeId` mapping.
//!
//! `DomArena` maintains strict pre-order DFS invariants, so structural mutations
//! (`append_child`, `remove_child`, `insert_before`, `replace_children`, `import_children_from`)
//! can shift `NodeId` indices. `NodeTable` assigns a stable 28-bit handle ID to each
//! JS-visible node and updates the mapping in O(JS-touched nodes) via `apply_moves`.

use core_arena::NodeId;
use core_arena::dom::apply_moves_to_id;
use pjs::HostHandle;

const TAG_SHIFT: u32 = 28;
const PAYLOAD_MASK: u32 = (1 << TAG_SHIFT) - 1;

const TAG_NODE: u32 = 0x0;
const TAG_WINDOW: u32 = 0x1;
const TAG_DOCUMENT: u32 = 0x2;
/// Storage tag: payload `0` = `LocalStorage`, payload `1` = `SessionStorage`.
const TAG_LOCAL_STORAGE: u32 = 0x3;
const TAG_LOCATION: u32 = 0x4;
const TAG_CUSTOM_ELEMENTS: u32 = 0x5;
const TAG_CLASS_LIST: u32 = 0x6;
const TAG_STYLE: u32 = 0x7;
const TAG_DATASET: u32 = 0x8;
const TAG_EVENT: u32 = 0x9;
const TAG_MEDIA_QUERY_LIST: u32 = 0xA;
const TAG_HISTORY: u32 = 0xB;
const TAG_NAVIGATOR: u32 = 0xC;
const TAG_COMPUTED_STYLE: u32 = 0xD;
const TAG_NAMED_NODE_MAP: u32 = 0xE;
const TAG_ATTR: u32 = 0xF;

/// Decoded zero-wrapper host handle.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum HandleKind {
    Node(u32),
    Window,
    Document,
    LocalStorage,
    SessionStorage,
    Location,
    CustomElements,
    ClassList(u32),
    Style(u32),
    Dataset(u32),
    Event(u32),
    MediaQueryList(u32),
    History,
    Navigator,
    ComputedStyle(u32),
    NamedNodeMap(u32),
    Attr(u32),
}

impl HandleKind {
    #[inline]
    pub const fn to_handle(self) -> HostHandle {
        let (tag, payload) = match self {
            HandleKind::Node(id) => (TAG_NODE, id),
            HandleKind::Window => (TAG_WINDOW, 0),
            HandleKind::Document => (TAG_DOCUMENT, 0),
            HandleKind::LocalStorage => (TAG_LOCAL_STORAGE, 0),
            HandleKind::SessionStorage => (TAG_LOCAL_STORAGE, 1),
            HandleKind::Location => (TAG_LOCATION, 0),
            HandleKind::CustomElements => (TAG_CUSTOM_ELEMENTS, 0),
            HandleKind::ClassList(id) => (TAG_CLASS_LIST, id),
            HandleKind::Style(id) => (TAG_STYLE, id),
            HandleKind::Dataset(id) => (TAG_DATASET, id),
            HandleKind::Event(id) => (TAG_EVENT, id),
            HandleKind::MediaQueryList(id) => (TAG_MEDIA_QUERY_LIST, id),
            HandleKind::History => (TAG_HISTORY, 0),
            HandleKind::Navigator => (TAG_NAVIGATOR, 0),
            HandleKind::ComputedStyle(id) => (TAG_COMPUTED_STYLE, id),
            HandleKind::NamedNodeMap(id) => (TAG_NAMED_NODE_MAP, id),
            HandleKind::Attr(id) => (TAG_ATTR, id),
        };
        HostHandle((tag << TAG_SHIFT) | (payload & PAYLOAD_MASK))
    }

    #[inline]
    pub fn from_handle(h: HostHandle) -> Option<Self> {
        let tag = h.0 >> TAG_SHIFT;
        let payload = h.0 & PAYLOAD_MASK;
        match tag {
            TAG_NODE => Some(HandleKind::Node(payload)),
            TAG_WINDOW => Some(HandleKind::Window),
            TAG_DOCUMENT => Some(HandleKind::Document),
            TAG_LOCAL_STORAGE => {
                if payload == 1 {
                    Some(HandleKind::SessionStorage)
                } else {
                    Some(HandleKind::LocalStorage)
                }
            }
            TAG_LOCATION => Some(HandleKind::Location),
            TAG_CUSTOM_ELEMENTS => Some(HandleKind::CustomElements),
            TAG_CLASS_LIST => Some(HandleKind::ClassList(payload)),
            TAG_STYLE => Some(HandleKind::Style(payload)),
            TAG_DATASET => Some(HandleKind::Dataset(payload)),
            TAG_EVENT => Some(HandleKind::Event(payload)),
            TAG_MEDIA_QUERY_LIST => Some(HandleKind::MediaQueryList(payload)),
            TAG_HISTORY => Some(HandleKind::History),
            TAG_NAVIGATOR => Some(HandleKind::Navigator),
            TAG_COMPUTED_STYLE => Some(HandleKind::ComputedStyle(payload)),
            TAG_NAMED_NODE_MAP => Some(HandleKind::NamedNodeMap(payload)),
            TAG_ATTR => Some(HandleKind::Attr(payload)),
            _ => None,
        }
    }
}

pub const WINDOW_HANDLE: HostHandle = HandleKind::Window.to_handle();
pub const DOCUMENT_HANDLE: HostHandle = HandleKind::Document.to_handle();
pub const LOCAL_STORAGE_HANDLE: HostHandle = HandleKind::LocalStorage.to_handle();
pub const SESSION_STORAGE_HANDLE: HostHandle = HandleKind::SessionStorage.to_handle();
pub const LOCATION_HANDLE: HostHandle = HandleKind::Location.to_handle();
pub const CUSTOM_ELEMENTS_HANDLE: HostHandle = HandleKind::CustomElements.to_handle();
pub const HISTORY_HANDLE: HostHandle = HandleKind::History.to_handle();
pub const NAVIGATOR_HANDLE: HostHandle = HandleKind::Navigator.to_handle();

/// Bidirectional mapping between stable JS handle IDs and current `DomArena` `NodeId`s.
#[derive(Default, Debug)]
pub struct NodeTable {
    handle_to_node: Vec<NodeId>,
    node_to_handle: Vec<u32>,
}

impl NodeTable {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the stable handle ID for `node`, allocating one if needed.
    pub fn intern(&mut self, node: NodeId) -> u32 {
        if node.is_none() {
            return u32::MAX;
        }
        let idx = node.index();
        if idx < self.node_to_handle.len() {
            let existing = self.node_to_handle[idx];
            if existing != u32::MAX {
                return existing;
            }
        } else {
            self.node_to_handle.resize(idx + 1, u32::MAX);
        }
        let stable_id = self.handle_to_node.len() as u32;
        self.handle_to_node.push(node);
        self.node_to_handle[idx] = stable_id;
        stable_id
    }

    /// Returns the `HostHandle` for `node`.
    #[inline]
    pub fn handle_for(&mut self, node: NodeId) -> HostHandle {
        let id = self.intern(node);
        HandleKind::Node(id).to_handle()
    }

    /// Resolves a stable handle ID to the current `NodeId`, if valid.
    #[inline]
    pub fn resolve(&self, stable_id: u32) -> Option<NodeId> {
        let nid = *self.handle_to_node.get(stable_id as usize)?;
        if nid.is_some() { Some(nid) } else { None }
    }

    /// Resolves a current `NodeId` to its stable handle ID without interning a new entry.
    #[inline]
    pub fn stable_id_for(&self, node: NodeId) -> Option<u32> {
        if node.is_none() {
            return None;
        }
        let id = *self.node_to_handle.get(node.index())?;
        if id != u32::MAX { Some(id) } else { None }
    }

    /// Updates all tracked `NodeId`s after an atomic `DomArena` move batch.
    pub fn apply_moves(&mut self, moves: &[(u32, u32, u32)]) {
        if moves.is_empty() {
            return;
        }
        let mut max_idx = self.node_to_handle.len();
        for (stable_id, nid) in self.handle_to_node.iter_mut().enumerate() {
            if nid.is_some() {
                let old = *nid;
                apply_moves_to_id(nid, moves);
                if *nid != old {
                    if (old.0 as usize) < self.node_to_handle.len()
                        && self.node_to_handle[old.0 as usize] == stable_id as u32
                    {
                        self.node_to_handle[old.0 as usize] = u32::MAX;
                    }
                    if nid.index() >= max_idx {
                        max_idx = nid.index() + 1;
                    }
                }
            }
        }
        if max_idx > self.node_to_handle.len() {
            self.node_to_handle.resize(max_idx, u32::MAX);
        }
        for (stable_id, &nid) in self.handle_to_node.iter().enumerate() {
            if nid.is_some() {
                self.node_to_handle[nid.index()] = stable_id as u32;
            }
        }
    }
}
