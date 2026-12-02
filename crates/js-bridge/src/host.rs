//! `pjs::HostEnv` implementation over `DomArena` using zero-wrapper `HostHandle`s.

use std::collections::{HashMap, HashSet};

use core_arena::{DomArena, NodeId, NodeKind, TagId};
use pjs::{AtomId, HostContext, HostEnv, HostHandle, JsError, Value};

use crate::handles::{
    CUSTOM_ELEMENTS_HANDLE, DOCUMENT_HANDLE, HISTORY_HANDLE, HandleKind, LOCAL_STORAGE_HANDLE,
    LOCATION_HANDLE, NAVIGATOR_HANDLE, NodeTable, SESSION_STORAGE_HANDLE, WINDOW_HANDLE,
};
use crate::helpers::{
    LocationState, camel_to_kebab, collect_text_content, cookie_path_matches, eval_match_media,
    find_element_by_id, find_first_tag, get_inline_style_priority, get_inline_style_prop,
    is_known_css_style_prop, kebab_to_camel, parse_canonical_index, parse_inline_style,
    parse_js_cookie, serialize_inner_html, serialize_outer_html, set_inline_style_prop,
    split_style_important, style_prop_to_kebab,
};

#[derive(Clone, Debug)]
pub struct EventListenerEntry {
    pub target: HostHandle,
    pub event_type: String,
    pub callback: Value,
    pub once: bool,
    pub capture: bool,
}

pub type RelayoutHook = Box<dyn FnMut(&DomArena, &css::StyleTable) -> (Vec<[f32; 4]>, f32, f32)>;

#[derive(Clone, Debug)]
pub struct PendingDispatch {
    pub target: HostHandle,
    pub event_type: String,
    pub event_val: Value,
    pub bubbles: bool,
}

#[derive(Clone, Debug)]
pub struct EventData {
    pub event_type: String,
    pub target: HostHandle,
    pub current_target: Option<HostHandle>,
    pub key: String,
    pub key_code: u32,
    pub bubbles: bool,
    pub cancelable: bool,
    pub default_prevented: bool,
    pub propagation_stopped: bool,
    pub immediate_propagation_stopped: bool,
    pub dispatching: bool,
}

#[derive(Clone, Debug)]
pub struct AttrHandleData {
    pub owner_sid: Option<u32>,
    pub name: String,
    pub detached_value: String,
}

#[derive(Clone, Debug)]
pub struct CookieRecord {
    pub name: String,
    pub value: String,
    pub path: String,
}

#[derive(Clone, Debug)]
pub struct MediaQueryData {
    pub media: String,
    pub matches: bool,
}

/// Persistent host state held by `JsRuntime` across `eval` and event dispatches.
pub struct HostState {
    pub nodes: NodeTable,
    pub dom_dirty: bool,
    pub style_dirty: bool,
    pub layout_dirty: bool,
    pub structural_style_dirty: bool,
    pub stylesheet_text_dirty: bool,
    pub recomputed_dirty: bool,
    pub style_table: Option<css::StyleTable>,
    pub recomputed_style_table: Option<css::StyleTable>,
    pub ua_style_table: Option<css::StyleTable>,
    pub external_style_sources: Vec<String>,
    pub external_style_links: Vec<(Option<u32>, Vec<String>)>,
    pub relayout_hook: Option<RelayoutHook>,
    pub style_nodes: NodeTable,
    pub mutated_style_nodes: HashSet<u32>,
    pub selector_mutated_nodes: HashSet<u32>,
    pub inline_style_mutated_nodes: HashSet<u32>,
    pub removed_inline_props: HashSet<(u32, String)>,
    pub viewport_w: f32,
    pub viewport_h: f32,
    pub layout_rects: Vec<[f32; 4]>,
    pub content_width: f32,
    pub content_height: f32,
    pub scroll_offsets: HashMap<u32, (f64, f64)>,
    pub location: LocationState,
    pub local_storage: HashMap<String, String>,
    pub local_storage_order: Vec<String>,
    pub session_storage: HashMap<String, String>,
    pub session_storage_order: Vec<String>,
    pub custom_elements: HashMap<String, Value>,
    pub listeners: HashMap<HostHandle, Vec<EventListenerEntry>>,
    pub on_handlers: HashMap<(HostHandle, String), Value>,
    pub events: Vec<EventData>,
    pub pending_dispatches: Vec<PendingDispatch>,
    pub media_queries: Vec<MediaQueryData>,
    pub pending_timers: Vec<(u32, Value)>,
    pub next_timer_id: u32,
    pub cookies: Vec<CookieRecord>,
    pub written_cookies: Vec<String>,
    pub pending_navigation: Option<String>,
    /// Stable id of a `<form>` whose `submit()` was called; drained by the embedder.
    pub pending_form_submit: Option<u32>,
    pub net_client: Option<net::NetClient>,
    pub current_script: Option<u32>,
    /// `true` while a parser-phase page script runs: `document.write` appends to
    /// `doc_write_buf` instead of being a no-op (post-load writes never wipe the page).
    pub doc_write_open: bool,
    /// Pending `document.write` output, parsed once per flush as a single fragment so markup
    /// split across several `write()` calls still balances.
    pub doc_write_buf: String,
    /// Stable id of the last top-level node inserted by a flush in the current script (next
    /// flush continues after it), and the same for content routed from `<head>` into `<body>`.
    pub doc_write_after: Option<u32>,
    pub doc_write_body_after: Option<u32>,
    /// Stable ids of `<script>` elements created by `document.write`, in document order.
    pub written_scripts: Vec<u32>,
    pub range_proto: Option<pjs::ObjectId>,
    pub dom_rect_proto: Option<pjs::ObjectId>,
    pub css_style_decl_proto: Option<pjs::ObjectId>,
    pub event_target_proto: Option<pjs::ObjectId>,
    pub node_proto: Option<pjs::ObjectId>,
    pub element_proto: Option<pjs::ObjectId>,
    pub html_element_proto: Option<pjs::ObjectId>,
    pub document_proto: Option<pjs::ObjectId>,
    pub window_proto: Option<pjs::ObjectId>,
    pub attr_handles: Vec<AttrHandleData>,
    pub attr_handle_index: HashMap<(u32, String), u32>,
    pub node_props: HashMap<(u32, String), Value>,
    pub doc_props: HashMap<String, Value>,
    pub window_props: HashMap<String, Value>,
    pub pending_upgrades: Vec<(String, Value)>,
    pub logs: Vec<String>,
    pub ready_state: &'static str,
}

impl HostState {
    pub fn new(url: &str, viewport_w: f32, viewport_h: f32) -> Self {
        Self {
            nodes: NodeTable::new(),
            dom_dirty: false,
            style_dirty: false,
            layout_dirty: false,
            structural_style_dirty: false,
            stylesheet_text_dirty: false,
            recomputed_dirty: false,
            style_table: None,
            recomputed_style_table: None,
            ua_style_table: None,
            external_style_sources: Vec::new(),
            external_style_links: Vec::new(),
            relayout_hook: None,
            style_nodes: NodeTable::new(),
            mutated_style_nodes: HashSet::new(),
            selector_mutated_nodes: HashSet::new(),
            inline_style_mutated_nodes: HashSet::new(),
            removed_inline_props: HashSet::new(),
            viewport_w,
            viewport_h,
            layout_rects: Vec::new(),
            content_width: viewport_w,
            content_height: viewport_h,
            scroll_offsets: HashMap::new(),
            location: LocationState::from_url(url),
            local_storage: HashMap::new(),
            local_storage_order: Vec::new(),
            session_storage: HashMap::new(),
            session_storage_order: Vec::new(),
            custom_elements: HashMap::new(),
            listeners: HashMap::new(),
            on_handlers: HashMap::new(),
            events: Vec::new(),
            pending_dispatches: Vec::new(),
            media_queries: Vec::new(),
            pending_timers: Vec::new(),
            next_timer_id: 1,
            cookies: Vec::new(),
            written_cookies: Vec::new(),
            pending_navigation: None,
            pending_form_submit: None,
            net_client: None,
            current_script: None,
            doc_write_open: false,
            doc_write_buf: String::new(),
            doc_write_after: None,
            doc_write_body_after: None,
            written_scripts: Vec::new(),
            range_proto: None,
            dom_rect_proto: None,
            css_style_decl_proto: None,
            event_target_proto: None,
            node_proto: None,
            element_proto: None,
            html_element_proto: None,
            document_proto: None,
            window_proto: None,
            attr_handles: Vec::new(),
            attr_handle_index: HashMap::new(),
            node_props: HashMap::new(),
            doc_props: HashMap::new(),
            window_props: HashMap::new(),
            pending_upgrades: Vec::new(),
            logs: Vec::new(),
            ready_state: "loading",
        }
    }

    /// Applies `DomArena` move batches to `NodeTable` and `style_nodes` without invalidating
    /// unaffected nodes in `StyleTable`.
    #[inline]
    pub fn apply_node_moves(&mut self, moves: &[(u32, u32, u32)]) {
        if !moves.is_empty() {
            self.nodes.apply_moves(moves);
            self.style_nodes.apply_moves(moves);
            self.recomputed_dirty = true;
            self.style_dirty = true;
            self.layout_dirty = true;
            self.structural_style_dirty = true;
            self.ua_style_table = None;
        }
    }

    pub fn is_link_active(&self, dom: &DomArena, link_sid: Option<u32>) -> bool {
        let Some(sid) = link_sid else {
            return true;
        };
        let Some(nid) = self.nodes.resolve(sid) else {
            return false;
        };
        if nid.index() >= dom.len() || dom.kind(nid) != NodeKind::Element {
            return false;
        }
        let mut cur = nid;
        let mut connected = false;
        while cur.is_some() {
            if cur == NodeId::ROOT {
                connected = true;
                break;
            }
            cur = NodeId(dom.parent[cur.index()]);
        }
        connected && dom.attr(nid, "disabled").is_none()
    }

    pub fn active_external_style_sources(&self, dom: &DomArena) -> Vec<String> {
        if self.external_style_links.is_empty() {
            return self.external_style_sources.clone();
        }
        let mut out = Vec::new();
        for (link_sid, sheets) in &self.external_style_links {
            if self.is_link_active(dom, *link_sid) {
                out.extend(sheets.iter().cloned());
            }
        }
        out
    }
}

/// Builds the DOM propagation path for `target`, bubbling through connected ancestors to
/// `document` and `window` only when `NodeId::ROOT` is reached.
pub(crate) fn build_event_path(
    dom: &DomArena,
    nodes: &mut NodeTable,
    target: HostHandle,
    bubbles: bool,
) -> Vec<HostHandle> {
    let mut path = vec![target];
    if !bubbles {
        return path;
    }
    match HandleKind::from_handle(target) {
        Some(HandleKind::Node(sid)) => {
            if let Some(nid) = nodes.resolve(sid) {
                let mut cur = NodeId(dom.parent[nid.index()]);
                while cur.is_some() {
                    if cur == NodeId::ROOT {
                        path.push(DOCUMENT_HANDLE);
                        path.push(WINDOW_HANDLE);
                        break;
                    }
                    path.push(nodes.handle_for(cur));
                    cur = NodeId(dom.parent[cur.index()]);
                }
            }
        }
        Some(HandleKind::Document) => {
            path.push(WINDOW_HANDLE);
        }
        _ => {}
    }
    path
}

/// Borrowed bridge passed to `Vm::eval` and `Vm::call_value`.
pub struct DomHost<'a> {
    pub dom: &'a mut DomArena,
    pub state: &'a mut HostState,
}

/// Elements that the HTML tree builder keeps in `<head>` ("in head" insertion mode).
fn is_head_content(dom: &DomArena, n: NodeId) -> bool {
    match dom.kind(n) {
        NodeKind::Comment => true,
        NodeKind::Text => dom.text(n).chars().all(|c| c.is_ascii_whitespace()),
        NodeKind::Element => matches!(
            dom.tag(n),
            TagId::Link | TagId::Style | TagId::Script | TagId::Meta | TagId::Title | TagId::Base
        ),
        NodeKind::Document => false,
    }
}

impl<'a> DomHost<'a> {
    /// Parses the buffered `document.write` output once and splices it into the document at
    /// the parser insertion point (after the current script, or after the previous flush's
    /// last node). A script in `<head>` keeps leading head metadata there and routes the rest
    /// to the start of `<body>`, as the HTML tree builder would. Each destination costs one
    /// batched SoA rotation (`import_subtrees_batch_remap`).
    pub(crate) fn flush_document_writes(&mut self) {
        if self.state.doc_write_buf.is_empty() {
            return;
        }
        let buf = std::mem::take(&mut self.state.doc_write_buf);
        let frag = html::parse_html_fragment(&buf);
        let roots: Vec<NodeId> = frag.dom.children(NodeId::ROOT).collect();
        if roots.is_empty() {
            return;
        }
        let script = self
            .state
            .current_script
            .and_then(|sid| self.state.nodes.resolve(sid))
            .filter(|n| n.index() < self.dom.len());
        let in_head = script.is_some_and(|s| {
            let mut cur = self.dom.parent(s);
            while let Some(p) = cur {
                if self.dom.kind(p) == NodeKind::Element && self.dom.tag(p) == TagId::Head {
                    return true;
                }
                cur = self.dom.parent(p);
            }
            false
        });
        let split = if in_head {
            roots.iter().take_while(|&&r| is_head_content(&frag.dom, r)).count()
        } else if script.is_some() {
            roots.len()
        } else {
            0
        };
        let touches_style = roots.iter().any(|&r| {
            frag.dom.descendants(r).chain(std::iter::once(r)).any(|d| {
                frag.dom.kind(d) == NodeKind::Element && frag.dom.tag(d) == TagId::Style
            })
        });
        if split > 0
            && let Some(s) = script
        {
            let anchor = self
                .state
                .doc_write_after
                .and_then(|sid| self.state.nodes.resolve(sid))
                .unwrap_or(s);
            if let Some(parent) = self.dom.parent(anchor) {
                let next = self.next_sibling(anchor);
                let range = self.import_roots(&frag.dom, &roots[..split], parent, next);
                if let Some(last) = self.last_top_level_in(range.clone(), parent) {
                    self.state.doc_write_after = Some(self.state.nodes.intern(last));
                }
                self.record_written_scripts(range);
            }
        }
        if split < roots.len() {
            let body = self.body_node();
            if let Some(body) = body {
                let after = self
                    .state
                    .doc_write_body_after
                    .and_then(|sid| self.state.nodes.resolve(sid));
                let ref_child = match (script, after) {
                    // Head-routed content goes to the start of <body>, in write order.
                    (Some(_), Some(a)) => self.next_sibling(a),
                    (Some(_), None) => self.dom.children(body).next(),
                    // No current script (e.g. a timer during loading): append to <body>.
                    (None, _) => None,
                };
                let range = self.import_roots(&frag.dom, &roots[split..], body, ref_child);
                if script.is_some()
                    && let Some(last) = self.last_top_level_in(range.clone(), body)
                {
                    self.state.doc_write_body_after = Some(self.state.nodes.intern(last));
                }
                self.record_written_scripts(range);
            }
        }
        self.mark_structural_style_mutated(touches_style);
    }

    fn import_roots(
        &mut self,
        src: &DomArena,
        roots: &[NodeId],
        parent: NodeId,
        ref_child: Option<NodeId>,
    ) -> std::ops::Range<u32> {
        let state = &mut *self.state;
        self.dom
            .import_subtrees_batch_remap(src, roots, parent, ref_child, &mut |moves| {
                state.apply_node_moves(moves)
            })
    }

    fn last_top_level_in(&self, range: std::ops::Range<u32>, parent: NodeId) -> Option<NodeId> {
        range.rev().map(NodeId).find(|&n| self.dom.parent(n) == Some(parent))
    }

    fn record_written_scripts(&mut self, range: std::ops::Range<u32>) {
        for idx in range {
            let n = NodeId(idx);
            if self.dom.kind(n) == NodeKind::Element && self.dom.tag(n) == TagId::Script {
                let sid = self.state.nodes.intern(n);
                self.state.written_scripts.push(sid);
            }
        }
    }

    /// HTML "named properties" of `Document`: a `<form>`, `<img>`, `<embed>`, `<object>` or
    /// `<iframe>` whose `name` matches (plus `<form>`/`<img>`/`<object>` by `id`).
    fn document_named_element(&self, name: &str) -> Option<NodeId> {
        if name.is_empty() {
            return None;
        }
        self.dom.descendants(NodeId::ROOT).find(|&d| {
            if self.dom.kind(d) != NodeKind::Element {
                return false;
            }
            let tag = self.dom.tag(d);
            let by_name = matches!(
                tag,
                TagId::Form | TagId::Img | TagId::Embed | TagId::Object | TagId::Iframe
            ) && self.dom.attr(d, "name") == Some(name);
            by_name
                || (matches!(tag, TagId::Form | TagId::Img | TagId::Object)
                    && self.dom.attr(d, "id") == Some(name))
        })
    }

    fn body_node(&self) -> Option<NodeId> {
        self.dom
            .descendants(NodeId::ROOT)
            .find(|&n| self.dom.kind(n) == NodeKind::Element && self.dom.tag(n) == TagId::Body)
    }

    pub(crate) fn is_truthy(&self, v: Value, ctx: &HostContext<'_>) -> bool {
        if v.is_nullish() {
            false
        } else if let Some(b) = v.as_bool() {
            b
        } else if let Some(i) = v.as_i32() {
            i != 0
        } else if let Some(n) = v.as_number() {
            n != 0.0 && !n.is_nan()
        } else if let Some(s) = ctx.value_as_str(v) {
            !s.is_empty()
        } else {
            true
        }
    }

    pub(crate) fn value_to_string(&self, v: Value, ctx: &HostContext<'_>) -> String {
        if let Some(s) = ctx.value_as_str(v) {
            s.to_string()
        } else if let Some(b) = v.as_bool() {
            if b { "true".to_string() } else { "false".to_string() }
        } else if let Some(i) = v.as_i32() {
            i.to_string()
        } else if let Some(n) = v.as_number() {
            if n.is_nan() {
                "NaN".to_string()
            } else if n.is_infinite() {
                if n.is_sign_negative() { "-Infinity".into() } else { "Infinity".into() }
            } else {
                format!("{n}")
            }
        } else if v == Value::NULL {
            "null".to_string()
        } else if v == Value::UNDEFINED {
            "undefined".to_string()
        } else {
            "[object Object]".to_string()
        }
    }

    fn alloc_node_array(&mut self, nodes: &[NodeId], ctx: &mut HostContext<'_>) -> Value {
        let vals: Vec<Value> = nodes
            .iter()
            .map(|&nid| Value::from_host(self.state.nodes.handle_for(nid)))
            .collect();
        Value::from_array(ctx.heap.alloc_array(vals))
    }

    fn node_handle_opt(&mut self, node: Option<NodeId>) -> Value {
        match node {
            Some(nid) if nid.is_some() => Value::from_host(self.state.nodes.handle_for(nid)),
            _ => Value::NULL,
        }
    }

    fn element_children(&self, node: NodeId) -> Vec<NodeId> {
        self.dom
            .children(node)
            .filter(|&c| self.dom.kind(c) == NodeKind::Element)
            .collect()
    }

    fn next_sibling(&self, node: NodeId) -> Option<NodeId> {
        let p = NodeId(self.dom.parent[node.index()]);
        if p.is_none() {
            return None;
        }
        let next_idx = self.dom.subtree_end[node.index()];
        if next_idx < self.dom.subtree_end[p.index()] {
            Some(NodeId(next_idx))
        } else {
            None
        }
    }

    fn next_element_sibling(&self, node: NodeId) -> Option<NodeId> {
        let mut cur = self.next_sibling(node);
        while let Some(c) = cur {
            if self.dom.kind(c) == NodeKind::Element {
                return Some(c);
            }
            cur = self.next_sibling(c);
        }
        None
    }

    fn prev_sibling(&self, node: NodeId) -> Option<NodeId> {
        let p = NodeId(self.dom.parent[node.index()]);
        if p.is_none() {
            return None;
        }
        let mut prev = None;
        for c in self.dom.children(p) {
            if c == node {
                return prev;
            }
            prev = Some(c);
        }
        None
    }

    fn prev_element_sibling(&self, node: NodeId) -> Option<NodeId> {
        let p = NodeId(self.dom.parent[node.index()]);
        if p.is_none() {
            return None;
        }
        let mut prev = None;
        for c in self.dom.children(p) {
            if c == node {
                return prev;
            }
            if self.dom.kind(c) == NodeKind::Element {
                prev = Some(c);
            }
        }
        None
    }

    fn parse_listener_options(
        &self,
        arg: Option<&Value>,
        ctx: &mut HostContext<'_>,
    ) -> (bool, bool) {
        let Some(&val) = arg else {
            return (false, false);
        };
        if let Some(opt_obj) = val.as_object() {
            let once_atom = ctx.intern("once");
            let cap_atom = ctx.intern("capture");
            let once = ctx
                .heap
                .get_own_object_prop(opt_obj, once_atom, ctx.shapes)
                .is_some_and(|(v, _)| self.is_truthy(v, ctx));
            let capture = ctx
                .heap
                .get_own_object_prop(opt_obj, cap_atom, ctx.shapes)
                .is_some_and(|(v, _)| self.is_truthy(v, ctx));
            (once, capture)
        } else {
            (false, self.is_truthy(val, ctx))
        }
    }

    fn add_listener(&mut self, target: HostHandle, args: &[Value], ctx: &mut HostContext<'_>) {
        let Some(&ev_val) = args.first() else { return };
        let Some(&cb) = args.get(1) else { return };
        if !cb.is_callable() {
            return;
        }
        let ev_type = self.value_to_string(ev_val, ctx);
        let (once, capture) = self.parse_listener_options(args.get(2), ctx);
        let list = self.state.listeners.entry(target).or_default();
        if list
            .iter()
            .any(|e| e.event_type == ev_type && e.callback == cb && e.capture == capture)
        {
            return;
        }
        list.push(EventListenerEntry {
            target,
            event_type: ev_type,
            callback: cb,
            once,
            capture,
        });
    }

    fn remove_listener(&mut self, target: HostHandle, args: &[Value], ctx: &mut HostContext<'_>) {
        let Some(&ev_val) = args.first() else { return };
        let Some(&cb) = args.get(1) else { return };
        let ev_type = self.value_to_string(ev_val, ctx);
        let (_, capture) = self.parse_listener_options(args.get(2), ctx);
        if let Some(list) = self.state.listeners.get_mut(&target) {
            list.retain(|e| !(e.event_type == ev_type && e.callback == cb && e.capture == capture));
            if list.is_empty() {
                self.state.listeners.remove(&target);
            }
        }
    }

    fn parse_index_arg(&self, v: Value, ctx: &HostContext<'_>) -> Option<usize> {
        if let Some(i) = v.as_i32() {
            if i >= 0 { Some(i as usize) } else { None }
        } else if let Some(n) = v.as_number() {
            if n >= 0.0 && n.is_finite() {
                Some(n as usize)
            } else {
                None
            }
        } else if let Some(s) = ctx.value_as_str(v) {
            s.trim().parse::<usize>().ok()
        } else {
            None
        }
    }

    fn intern_attr_handle(&mut self, sid: u32, name_lower: &str) -> HostHandle {
        let key = (sid, name_lower.to_string());
        if let Some(&aid) = self.state.attr_handle_index.get(&key) {
            return HandleKind::Attr(aid).to_handle();
        }
        let aid = self.state.attr_handles.len() as u32;
        self.state.attr_handles.push(AttrHandleData {
            owner_sid: Some(sid),
            name: name_lower.to_string(),
            detached_value: String::new(),
        });
        self.state.attr_handle_index.insert(key, aid);
        HandleKind::Attr(aid).to_handle()
    }

    fn detach_attr_handle(&mut self, sid: u32, name_lower: &str, old_val: &str) -> Option<HostHandle> {
        let aid = self
            .state
            .attr_handle_index
            .remove(&(sid, name_lower.to_string()))?;
        if let Some(data) = self.state.attr_handles.get_mut(aid as usize) {
            data.owner_sid = None;
            data.detached_value = old_val.to_string();
        }
        Some(HandleKind::Attr(aid).to_handle())
    }

    fn is_style_element_or_descendant(&self, nid: NodeId) -> bool {
        let mut cur = nid;
        while cur.is_some() {
            if self.dom.kind(cur) == NodeKind::Element
                && self.dom.tag_name(cur).eq_ignore_ascii_case("style")
            {
                return true;
            }
            cur = NodeId(self.dom.parent[cur.index()]);
        }
        false
    }

    fn subtree_contains_style_element(&self, nid: NodeId) -> bool {
        self.dom.descendants(nid).any(|d| {
            self.dom.kind(d) == NodeKind::Element
                && self.dom.tag_name(d).eq_ignore_ascii_case("style")
        })
    }

    fn mark_selector_mutated(&mut self, sid: u32) {
        self.state.style_dirty = true;
        self.state.layout_dirty = true;
        self.state.recomputed_dirty = true;
        self.state.ua_style_table = None;
        self.state.selector_mutated_nodes.insert(sid);
        self.state.mutated_style_nodes.insert(sid);
    }

    fn mark_inline_style_mutated(&mut self, sid: u32) {
        self.state.style_dirty = true;
        self.state.layout_dirty = true;
        self.state.recomputed_dirty = true;
        self.state.ua_style_table = None;
        self.state.inline_style_mutated_nodes.insert(sid);
        self.state.mutated_style_nodes.insert(sid);
    }

    fn mark_structural_style_mutated(&mut self, touches_style: bool) {
        self.state.dom_dirty = true;
        self.state.style_dirty = true;
        self.state.layout_dirty = true;
        self.state.recomputed_dirty = true;
        self.state.structural_style_dirty = true;
        self.state.ua_style_table = None;
        if touches_style {
            self.state.stylesheet_text_dirty = true;
        }
    }

    fn shorthand_longhands(key: &str) -> &'static [&'static str] {
        match key {
            "margin" => &["margin-top", "margin-right", "margin-bottom", "margin-left"],
            "padding" => &["padding-top", "padding-right", "padding-bottom", "padding-left"],
            "border" => &[
                "border-top-width",
                "border-right-width",
                "border-bottom-width",
                "border-left-width",
                "border-top-style",
                "border-right-style",
                "border-bottom-style",
                "border-left-style",
                "border-color",
            ],
            "border-width" => &[
                "border-top-width",
                "border-right-width",
                "border-bottom-width",
                "border-left-width",
            ],
            "border-style" => &[
                "border-top-style",
                "border-right-style",
                "border-bottom-style",
                "border-left-style",
            ],
            "border-color" => &["border-color"],
            "background" => &["background-color"],
            "font" => &[
                "font-size",
                "line-height",
                "font-weight",
                "font-family",
                "font-style",
            ],
            "inset" => &["top", "right", "bottom", "left"],
            "overflow" => &["overflow-x", "overflow-y"],
            "gap" => &["row-gap", "column-gap"],
            "flex" => &["flex-grow", "flex-shrink", "flex-basis"],
            "text-decoration" => &["text-decoration-line"],
            _ => &[],
        }
    }

    fn insert_removed_inline_prop(&mut self, sid: u32, key: String) {
        for &lh in Self::shorthand_longhands(&key) {
            self.state
                .removed_inline_props
                .insert((sid, lh.to_string()));
        }
        self.state.removed_inline_props.insert((sid, key));
    }

    fn clear_removed_inline_prop(&mut self, sid: u32, key: &str) {
        for &lh in Self::shorthand_longhands(key) {
            self.state
                .removed_inline_props
                .remove(&(sid, lh.to_string()));
        }
        self.state.removed_inline_props.remove(&(sid, key.to_string()));
    }

    fn sync_removed_inline_props(&mut self, sid: u32, old_style: Option<&str>, new_style: Option<&str>) {
        let old_pairs = old_style.map(parse_inline_style).unwrap_or_default();
        let new_pairs = new_style.map(parse_inline_style).unwrap_or_default();
        for (k, _) in old_pairs {
            if !new_pairs.iter().any(|(nk, _)| nk == &k) {
                self.insert_removed_inline_prop(sid, k);
            }
        }
        for (k, _) in new_pairs {
            self.clear_removed_inline_prop(sid, &k);
        }
    }

    fn set_dom_attr_tracked(&mut self, sid: u32, nid: NodeId, name: &str, value: &str) {
        let is_style = name.eq_ignore_ascii_case("style");
        let old_style = if is_style {
            self.dom.attr_style(nid).map(str::to_string)
        } else {
            None
        };
        self.dom.set_attr(nid, name, value);
        self.state.dom_dirty = true;
        if is_style {
            self.mark_inline_style_mutated(sid);
            self.sync_removed_inline_props(sid, old_style.as_deref(), Some(value));
        } else {
            self.mark_selector_mutated(sid);
            if self.dom.tag(nid) == TagId::Link && name.eq_ignore_ascii_case("disabled") {
                self.state.stylesheet_text_dirty = true;
            }
        }
    }

    fn set_inline_style_prop_tracked(&mut self, sid: u32, nid: NodeId, prop: &str, val: &str) {
        let old_style = self.dom.attr_style(nid).map(str::to_string);
        set_inline_style_prop(self.dom, nid, prop, val);
        self.state.dom_dirty = true;
        self.mark_inline_style_mutated(sid);
        let key = style_prop_to_kebab(prop);
        if val.trim().is_empty() {
            self.insert_removed_inline_prop(sid, key);
        } else {
            self.clear_removed_inline_prop(sid, &key);
        }
        if self.dom.attr_style(nid).is_none()
            && let Some(old) = old_style
        {
            self.detach_attr_handle(sid, "style", &old);
        }
    }

    fn remove_dom_attr(&mut self, sid: u32, nid: NodeId, name: &str) -> bool {
        let old_val = self.dom.attr(nid, name).map(str::to_string);
        if self.dom.remove_attr(nid, name) {
            self.state.dom_dirty = true;
            if name.eq_ignore_ascii_case("style") {
                self.mark_inline_style_mutated(sid);
                self.sync_removed_inline_props(sid, old_val.as_deref(), None);
            } else {
                self.mark_selector_mutated(sid);
                if self.dom.tag(nid) == TagId::Link && name.eq_ignore_ascii_case("disabled") {
                    self.state.stylesheet_text_dirty = true;
                }
            }
            if let Some(old) = old_val {
                self.detach_attr_handle(sid, &name.to_ascii_lowercase(), &old);
            }
            true
        } else {
            false
        }
    }

    /// Removes `data-<prop>` from element `sid` (helper for `delete el.dataset[prop]`).
    pub fn delete_dataset_prop(&mut self, sid: u32, prop: &str) -> bool {
        let Some(nid) = self.state.nodes.resolve(sid) else {
            return false;
        };
        let attr_name = format!("data-{}", camel_to_kebab(prop));
        self.remove_dom_attr(sid, nid, &attr_name)
    }

    /// Returns camelCase `dataset` keys for element `sid` (helper for `Object.keys(el.dataset)`).
    pub fn dataset_keys(&self, sid: u32) -> Vec<String> {
        let Some(nid) = self.state.nodes.resolve(sid) else {
            return Vec::new();
        };
        let mut keys = Vec::new();
        for attr in self.dom.attrs(nid) {
            let name = self.dom.atoms.resolve(attr.name);
            if let Some(rest) = name.strip_prefix("data-") {
                keys.push(kebab_to_camel(rest));
            }
        }
        keys
    }

    fn collect_style_sources(&self) -> Vec<String> {
        let mut sources = Vec::new();
        for nid in self.dom.descendants(NodeId::ROOT) {
            if self.dom.kind(nid) == NodeKind::Element
                && self.dom.tag_name(nid).eq_ignore_ascii_case("style")
            {
                let css_text = collect_text_content(self.dom, nid);
                if !css_text.trim().is_empty() {
                    sources.push(css_text);
                }
            }
        }
        sources
    }

    fn ensure_recomputed_style_table(&mut self, style_srcs: &[String]) {
        if !self.state.recomputed_dirty && self.state.recomputed_style_table.is_some() {
            return;
        }
        let vp = css::Viewport {
            width: self.state.viewport_w,
            height: self.state.viewport_h,
        };
        let refs: Vec<&str> = style_srcs.iter().map(String::as_str).collect();
        let table = css::compute_styles_from_css(
            self.dom,
            &refs,
            vp,
            css::InteractionState::default(),
        );
        self.state.recomputed_style_table = Some(table);
        self.state.ua_style_table = None;
        self.state.recomputed_dirty = false;
    }

    fn ensure_ua_style_table(&mut self) {
        if self.state.ua_style_table.is_some() {
            return;
        }
        let vp = css::Viewport {
            width: self.state.viewport_w,
            height: self.state.viewport_h,
        };
        let table = css::compute_styles_from_css(
            self.dom,
            &[],
            vp,
            css::InteractionState::default(),
        );
        self.state.ua_style_table = Some(table);
    }

    fn node_or_ancestor_selector_mutated(&self, nid: NodeId) -> bool {
        let mut cur = nid;
        while cur.is_some() {
            if let Some(sid) = self.state.nodes.stable_id_for(cur)
                && self.state.selector_mutated_nodes.contains(&sid)
            {
                return true;
            }
            cur = NodeId(self.dom.parent[cur.index()]);
        }
        false
    }

    fn node_or_ancestor_inline_mutated(&self, nid: NodeId) -> bool {
        let mut cur = nid;
        while cur.is_some() {
            if let Some(sid) = self.state.nodes.stable_id_for(cur)
                && self.state.inline_style_mutated_nodes.contains(&sid)
            {
                return true;
            }
            cur = NodeId(self.dom.parent[cur.index()]);
        }
        false
    }

    fn is_inherited_css_prop(key: &str) -> bool {
        matches!(
            key,
            "color"
                | "font-size"
                | "line-height"
                | "font-weight"
                | "font-family"
                | "font-style"
                | "text-align"
                | "white-space"
                | "visibility"
                | "letter-spacing"
                | "word-spacing"
                | "text-transform"
                | "text-indent"
                | "cursor"
                | "list-style"
                | "list-style-type"
                | "list-style-position"
                | "quotes"
                | "direction"
                | "overflow-wrap"
                | "word-break"
                | "border-collapse"
                | "border-spacing"
                | "empty-cells"
        )
    }

    fn ancestor_has_mutated_inherited_inline(&self, nid: NodeId, prop: &str, key: &str) -> bool {
        if !Self::is_inherited_css_prop(key) {
            return false;
        }
        let mut cur = NodeId(self.dom.parent[nid.index()]);
        while cur.is_some() {
            if let Some(anc_sid) = self.state.nodes.stable_id_for(cur)
                && self.state.inline_style_mutated_nodes.contains(&anc_sid)
                && (!get_inline_style_prop(self.dom, cur, prop).is_empty()
                    || self
                        .state
                        .removed_inline_props
                        .contains(&(anc_sid, key.to_string())))
            {
                return true;
            }
            cur = NodeId(self.dom.parent[cur.index()]);
        }
        false
    }

    fn resolve_custom_prop(&self, nid: NodeId, prop: &str, style_srcs: &[String]) -> String {
        let vp = css::Viewport {
            width: self.state.viewport_w,
            height: self.state.viewport_h,
        };
        let sheets: Vec<css::Stylesheet> = style_srcs
            .iter()
            .map(|s| css::parse_stylesheet(s, vp))
            .collect();

        let mut cur = nid;
        while cur.is_some() {
            if self.dom.kind(cur) == NodeKind::Element {
                // Priority tuple: (level: 2=author/inline normal, 3=author/inline !important, specificity, source_order)
                let mut best: Option<((u8, css::Specificity, u32), String)> = None;
                let mut src_order = 0u32;
                for sheet in &sheets {
                    for rule in &sheet.rules {
                        for sel in &rule.selectors {
                            if complex_selector_matches(self.dom, cur, sel) {
                                for decl in &rule.declarations {
                                    if decl.name == prop {
                                        let prio = (
                                            if decl.important { 3 } else { 2 },
                                            sel.specificity,
                                            src_order,
                                        );
                                        if best.as_ref().is_none_or(|(bp, _)| *bp <= prio) {
                                            best = Some((prio, decl.value.trim().to_string()));
                                        }
                                    }
                                }
                            }
                            src_order = src_order.saturating_add(1);
                        }
                    }
                }
                if let Some(raw_style) = self.dom.attr_style(cur) {
                    for (idx, (k, v)) in parse_inline_style(raw_style).into_iter().enumerate() {
                        if k == prop {
                            let (clean_v, imp) = split_style_important(&v);
                            let prio = (
                                if imp { 3 } else { 2 },
                                css::Specificity::INLINE,
                                u32::MAX - 10_000 + idx as u32,
                            );
                            if best.as_ref().is_none_or(|(bp, _)| *bp <= prio) {
                                best = Some((prio, clean_v.to_string()));
                            }
                        }
                    }
                }
                if let Some((_, val)) = best {
                    return val;
                }
            }
            cur = NodeId(self.dom.parent[cur.index()]);
        }
        String::new()
    }

    fn resolve_computed_prop(&mut self, sid: u32, nid: NodeId, prop: &str) -> String {
        let mut style_srcs = self.state.active_external_style_sources(self.dom);
        style_srcs.extend(self.collect_style_sources());
        if prop.starts_with("--") {
            return self.resolve_custom_prop(nid, prop, &style_srcs);
        }

        let orig_nid = self.state.style_nodes.stable_id_for(nid).map(NodeId);
        if !self.state.style_dirty {
            if let Some(ref styles) = self.state.style_table
                && let Some(onid) = orig_nid
                && onid.index() < styles.len()
            {
                return styles.get_computed_prop(onid, prop);
            }
            self.ensure_recomputed_style_table(&style_srcs);
            if let Some(ref table) = self.state.recomputed_style_table {
                return table.get_computed_prop(nid, prop);
            }
            return get_inline_style_prop(self.dom, nid, prop);
        }

        let struct_or_sel_dirty = self.state.structural_style_dirty
            || self.state.stylesheet_text_dirty
            || self.node_or_ancestor_selector_mutated(nid);

        if self.state.style_table.is_none()
            || !self.state.external_style_sources.is_empty()
            || !self.state.external_style_links.is_empty()
        {
            if self.state.style_table.is_some()
                && !struct_or_sel_dirty
                && !self.node_or_ancestor_inline_mutated(nid)
                && let Some(onid) = orig_nid
                && let Some(ref styles) = self.state.style_table
                && onid.index() < styles.len()
            {
                return styles.get_computed_prop(onid, prop);
            }
            self.ensure_recomputed_style_table(&style_srcs);
            if let Some(ref table) = self.state.recomputed_style_table {
                let val = table.get_computed_prop(nid, prop);
                if !val.is_empty() {
                    return val;
                }
            }
            return get_inline_style_prop(self.dom, nid, prop);
        }

        // `style_table` was provided without external CSS text.
        // Case A / structural or selector invalidation: never return stale `style_table`.
        if struct_or_sel_dirty {
            self.ensure_recomputed_style_table(&style_srcs);
            if let Some(ref table) = self.state.recomputed_style_table {
                let val = table.get_computed_prop(nid, prop);
                if !val.is_empty() {
                    return val;
                }
            }
            return get_inline_style_prop(self.dom, nid, prop);
        }

        // Only inline styles were mutated, and not `nid`'s structure/selector.
        if !self.node_or_ancestor_inline_mutated(nid)
            && let Some(onid) = orig_nid
            && let Some(ref styles) = self.state.style_table
            && onid.index() < styles.len()
        {
            return styles.get_computed_prop(onid, prop);
        }

        let key = style_prop_to_kebab(prop);
        let inline = get_inline_style_prop(self.dom, nid, prop);
        self.ensure_recomputed_style_table(&style_srcs);
        let recomputed_val = self
            .state
            .recomputed_style_table
            .as_ref()
            .map(|t| t.get_computed_prop(nid, prop))
            .unwrap_or_default();

        if !inline.is_empty() {
            if !recomputed_val.is_empty() {
                return recomputed_val;
            }
            return inline;
        }

        if self.state.removed_inline_props.contains(&(sid, key.clone()))
            || self.ancestor_has_mutated_inherited_inline(nid, prop, &key)
        {
            return recomputed_val;
        }

        // Case B: Mixed external `StyleTable` + `<style>` tags: check whether `<style>` sets a
        // non-default rule for `prop`; otherwise preserve external `style_table` rule.
        if !style_srcs.is_empty() {
            self.ensure_ua_style_table();
            let ua_val = self
                .state
                .ua_style_table
                .as_ref()
                .map(|t| t.get_computed_prop(nid, prop))
                .unwrap_or_default();
            if recomputed_val != ua_val && !recomputed_val.is_empty() {
                return recomputed_val;
            }
        }

        if let Some(onid) = orig_nid
            && let Some(ref styles) = self.state.style_table
            && onid.index() < styles.len()
        {
            return styles.get_computed_prop(onid, prop);
        }
        recomputed_val
    }

    fn resolve_anchor_url_from_raw(&self, raw: &str) -> LocationState {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            LocationState::from_url(&self.state.location.href)
        } else if trimmed.contains("://") {
            LocationState::from_url(trimmed)
        } else if let Ok(resolved) = net::resolve_url(&self.state.location.href, trimmed) {
            LocationState::from_url(&resolved)
        } else {
            LocationState::from_url(trimmed)
        }
    }

    fn resolve_anchor_url(&self, nid: NodeId) -> Option<LocationState> {
        if self.dom.kind(nid) != NodeKind::Element {
            return None;
        }
        let tag = self.dom.tag_name(nid);
        if !tag.eq_ignore_ascii_case("a") && !tag.eq_ignore_ascii_case("area") {
            return None;
        }
        self.dom
            .attr_href(nid)
            .map(|raw| self.resolve_anchor_url_from_raw(raw))
    }

    fn lookup_proto_chain(
        &self,
        protos: &[Option<pjs::ObjectId>],
        key: &str,
        ctx: &mut HostContext<'_>,
    ) -> Option<Value> {
        let atom = ctx.intern(key);
        for &proto_opt in protos {
            if let Some(pid) = proto_opt
                && let Some((val, _)) = ctx.heap.get_object_prop(pid, atom, ctx.shapes)
            {
                return Some(val);
            }
        }
        None
    }

    fn storage_parts(
        &self,
        is_session: bool,
    ) -> (&HashMap<String, String>, &Vec<String>) {
        if is_session {
            (&self.state.session_storage, &self.state.session_storage_order)
        } else {
            (&self.state.local_storage, &self.state.local_storage_order)
        }
    }

    fn storage_parts_mut(
        &mut self,
        is_session: bool,
    ) -> (&mut HashMap<String, String>, &mut Vec<String>) {
        if is_session {
            (&mut self.state.session_storage, &mut self.state.session_storage_order)
        } else {
            (&mut self.state.local_storage, &mut self.state.local_storage_order)
        }
    }

    /// Private internal bridge invoked by bootstrap prototype/dispatch closures.
    pub fn handle_dom_bridge(
        &mut self,
        args: &[Value],
        ctx: &mut HostContext<'_>,
    ) -> Result<Value, JsError> {
        let op = args
            .first()
            .map(|&v| self.value_to_string(v, ctx))
            .unwrap_or_default();
        match op.as_str() {
            "isHost" => {
                let is_h = args.get(1).and_then(|v| v.as_host()).is_some();
                Ok(Value::from_bool(is_h))
            }
            "isEventTarget" => {
                let ok = args
                    .get(1)
                    .and_then(|v| v.as_host())
                    .and_then(HandleKind::from_handle)
                    .is_some_and(|k| {
                        matches!(
                            k,
                            HandleKind::Node(_)
                                | HandleKind::Document
                                | HandleKind::Window
                                | HandleKind::MediaQueryList(_)
                        )
                    });
                Ok(Value::from_bool(ok))
            }
            "isNode" => {
                let ok = args
                    .get(1)
                    .and_then(|v| v.as_host())
                    .and_then(HandleKind::from_handle)
                    .is_some_and(|k| matches!(k, HandleKind::Node(_) | HandleKind::Document));
                Ok(Value::from_bool(ok))
            }
            "isElement" | "isHTMLElement" => {
                let ok = args
                    .get(1)
                    .and_then(|v| v.as_host())
                    .and_then(HandleKind::from_handle)
                    .is_some_and(|k| {
                        if let HandleKind::Node(sid) = k {
                            self.state
                                .nodes
                                .resolve(sid)
                                .is_some_and(|nid| self.dom.kind(nid) == NodeKind::Element)
                        } else {
                            false
                        }
                    });
                Ok(Value::from_bool(ok))
            }
            "isStyle" => {
                let ok = args
                    .get(1)
                    .and_then(|v| v.as_host())
                    .and_then(HandleKind::from_handle)
                    .is_some_and(|k| {
                        matches!(k, HandleKind::Style(_) | HandleKind::ComputedStyle(_))
                    });
                Ok(Value::from_bool(ok))
            }
            "eventPath" => {
                let Some(target) = args.get(1).and_then(|v| v.as_host()) else {
                    return Ok(Value::NULL);
                };
                let bubbles = args.get(2).is_some_and(|&v| self.is_truthy(v, ctx));
                let path = build_event_path(self.dom, &mut self.state.nodes, target, bubbles);
                let vals: Vec<Value> = path.into_iter().map(Value::from_host).collect();
                Ok(Value::from_array(ctx.heap.alloc_array(vals)))
            }
            "getListeners" => {
                let Some(target) = args.get(1).and_then(|v| v.as_host()) else {
                    return Ok(Value::from_array(ctx.heap.alloc_array(Vec::new())));
                };
                let ev_type = args
                    .get(2)
                    .map(|&v| self.value_to_string(v, ctx))
                    .unwrap_or_default();
                let phase = args
                    .get(3)
                    .map(|&v| self.value_to_string(v, ctx))
                    .unwrap_or_default();
                let mut flat = Vec::new();
                if let Some(list) = self.state.listeners.get(&target) {
                    for entry in list {
                        let phase_match = match phase.as_str() {
                            "capture" => entry.capture,
                            "bubble" => !entry.capture,
                            _ => true,
                        };
                        if entry.event_type == ev_type && phase_match {
                            flat.push(entry.callback);
                            flat.push(Value::from_bool(entry.once));
                            flat.push(Value::from_bool(entry.capture));
                        }
                    }
                }
                Ok(Value::from_array(ctx.heap.alloc_array(flat)))
            }
            "consumeListener" => {
                let Some(target) = args.get(1).and_then(|v| v.as_host()) else {
                    return Ok(Value::FALSE);
                };
                let ev_type = args
                    .get(2)
                    .map(|&v| self.value_to_string(v, ctx))
                    .unwrap_or_default();
                let Some(&cb) = args.get(3) else {
                    return Ok(Value::FALSE);
                };
                let once = args.get(4).is_some_and(|&v| self.is_truthy(v, ctx));
                let capture = args.get(5).is_some_and(|&v| self.is_truthy(v, ctx));
                if let Some(list) = self.state.listeners.get_mut(&target)
                    && let Some(pos) = list.iter().position(|e| {
                        e.event_type == ev_type && e.callback == cb && e.capture == capture
                    })
                {
                    if once || list[pos].once {
                        list.remove(pos);
                        if list.is_empty() {
                            self.state.listeners.remove(&target);
                        }
                    }
                    return Ok(Value::TRUE);
                }
                Ok(Value::FALSE)
            }
            "getOnHandler" => {
                let Some(target) = args.get(1).and_then(|v| v.as_host()) else {
                    return Ok(Value::NULL);
                };
                let ev_type = args
                    .get(2)
                    .map(|&v| self.value_to_string(v, ctx))
                    .unwrap_or_default();
                Ok(self
                    .state
                    .on_handlers
                    .get(&(target, ev_type))
                    .copied()
                    .unwrap_or(Value::NULL))
            }
            "addEventListener" => {
                if let Some(target) = args.get(1).and_then(|v| v.as_host()) {
                    self.add_listener(target, &args[2..], ctx);
                }
                Ok(Value::UNDEFINED)
            }
            "removeEventListener" => {
                if let Some(target) = args.get(1).and_then(|v| v.as_host()) {
                    self.remove_listener(target, &args[2..], ctx);
                }
                Ok(Value::UNDEFINED)
            }
            "callHost" => {
                let Some(target) = args.get(1).and_then(|v| v.as_host()) else {
                    return Err(JsError::TypeError("Illegal invocation".into()));
                };
                let method_name = args
                    .get(2)
                    .map(|&v| self.value_to_string(v, ctx))
                    .unwrap_or_default();
                let call_args: Vec<Value> = if let Some(arr_id) = args.get(3).and_then(|v| v.as_array()) {
                    ctx.heap
                        .arrays
                        .get(arr_id.0 as usize)
                        .cloned()
                        .unwrap_or_default()
                } else {
                    args.get(3..).unwrap_or(&[]).to_vec()
                };
                let atom = ctx.intern(&method_name);
                self.call_method(target, atom, &call_args, ctx)
            }
            _ => Err(JsError::TypeError(format!("unknown bridge op '{op}'"))),
        }
    }

    fn parse_css_px(raw: &str) -> Option<f32> {
        let s = raw.trim();
        let num_str = s.strip_suffix("px").unwrap_or(s).trim();
        num_str.parse::<f32>().ok().filter(|v| v.is_finite() && *v >= 0.0)
    }

    fn ensure_layout_fresh(&mut self) {
        if !self.state.layout_dirty || self.state.relayout_hook.is_none() {
            return;
        }
        let mut style_srcs = self.state.active_external_style_sources(self.dom);
        style_srcs.extend(self.collect_style_sources());
        if self.state.style_dirty || self.state.style_table.is_none() {
            self.ensure_recomputed_style_table(&style_srcs);
        }
        let Some(mut hook) = self.state.relayout_hook.take() else {
            return;
        };
        let result = if self.state.style_dirty || self.state.style_table.is_none() {
            self.state
                .recomputed_style_table
                .as_ref()
                .map(|styles| hook(self.dom, styles))
        } else {
            self.state
                .style_table
                .as_ref()
                .map(|styles| hook(self.dom, styles))
        };
        self.state.relayout_hook = Some(hook);
        if let Some((rects, cw, ch)) = result {
            self.state.layout_rects = rects;
            self.state.content_width = cw;
            self.state.content_height = ch;
            self.state.layout_dirty = false;
        }
    }

    fn element_rect(&self, nid: NodeId) -> [f32; 4] {
        if let Some(&r) = self.state.layout_rects.get(nid.index())
            && (r[0] != 0.0 || r[1] != 0.0 || r[2] != 0.0 || r[3] != 0.0)
        {
            return r;
        }
        if self.dom.kind(nid) == NodeKind::Element {
            let tag = self.dom.tag_name(nid);
            if tag.eq_ignore_ascii_case("html") || tag.eq_ignore_ascii_case("body") {
                return [0.0, 0.0, self.state.viewport_w, self.state.viewport_h];
            }
            let style_w = Self::parse_css_px(&get_inline_style_prop(self.dom, nid, "width"));
            let style_h = Self::parse_css_px(&get_inline_style_prop(self.dom, nid, "height"));
            let attr_w = self.dom.attr(nid, "width").and_then(Self::parse_css_px);
            let attr_h = self.dom.attr(nid, "height").and_then(Self::parse_css_px);
            let w = style_w.or(attr_w).unwrap_or(0.0);
            let h = style_h.or(attr_h).unwrap_or(0.0);
            return [0.0, 0.0, w, h];
        }
        [0.0, 0.0, 0.0, 0.0]
    }

    /// Executes an `XMLHttpRequest.send()` call through the attached `net::NetClient`
    /// (sharing the session cookie jar) or `data:` URL decoder.
    pub fn handle_xhr_send(
        &mut self,
        args: &[Value],
        ctx: &mut HostContext<'_>,
    ) -> Result<Value, JsError> {
        let method = args
            .first()
            .map(|&v| self.value_to_string(v, ctx))
            .unwrap_or_else(|| "GET".to_string());
        let raw_url = args
            .get(1)
            .map(|&v| self.value_to_string(v, ctx))
            .unwrap_or_default();

        let mut req_headers: Vec<(String, String)> = Vec::new();
        if let Some(arr_id) = args.get(2).and_then(|v| v.as_array())
            && let Some(elems) = ctx.heap.arrays.get(arr_id.0 as usize).cloned()
        {
            let mut i = 0;
            while i + 1 < elems.len() {
                let k = self.value_to_string(elems[i], ctx);
                let v = self.value_to_string(elems[i + 1], ctx);
                if !k.is_empty() {
                    req_headers.push((k, v));
                }
                i += 2;
            }
        }

        let body_bytes: Option<Vec<u8>> = args.get(3).and_then(|&v| {
            if v.is_nullish() {
                None
            } else {
                Some(self.value_to_string(v, ctx).into_bytes())
            }
        });

        let make_err = |msg: &str, ctx: &mut HostContext<'_>| -> Value {
            let obj = ctx.heap.alloc_object();
            let ok_atom = ctx.intern("ok");
            let err_atom = ctx.intern("error");
            let err_val = ctx.alloc_string(msg);
            ctx.heap.set_object_prop(obj, ok_atom, Value::FALSE, ctx.shapes);
            ctx.heap.set_object_prop(obj, err_atom, err_val, ctx.shapes);
            Value::from_object(obj)
        };

        let resolved_url = if raw_url.trim().starts_with("data:") {
            raw_url.trim().to_string()
        } else {
            match net::resolve_url(&self.state.location.href, &raw_url) {
                Ok(u) => u,
                Err(e) => return Ok(make_err(&e.to_string(), ctx)),
            }
        };

        if resolved_url.starts_with("data:") {
            return match crate::fetch::decode_data_url(&resolved_url) {
                Ok(mut resp) => {
                    let text = resp.text().unwrap_or_default();
                    let hdrs: Vec<(String, String)> = resp
                        .headers()
                        .iter()
                        .map(|(k, v)| (k.to_string(), v))
                        .collect();
                    Ok(Self::build_xhr_ok_result(
                        ctx,
                        resp.status(),
                        resp.status_text(),
                        &resolved_url,
                        &text,
                        &hdrs,
                    ))
                }
                Err(e) => Ok(make_err(&e.to_string(), ctx)),
            };
        }

        let Some(client) = self.state.net_client.clone() else {
            return Ok(make_err("no network client configured", ctx));
        };

        match client.send_request(&method, &resolved_url, &req_headers, body_bytes.as_deref()) {
            Ok(resp) => {
                // Sync any Set-Cookie updates from the XHR response back to `document.cookie`.
                let refreshed = client.cookies_for_url(&self.state.location.href);
                if !refreshed.is_empty() {
                    self.state.cookies = refreshed
                        .into_iter()
                        .map(|(name, value)| CookieRecord {
                            name,
                            value,
                            path: "/".to_string(),
                        })
                        .collect();
                }
                let text = String::from_utf8_lossy(&resp.body).into_owned();
                Ok(Self::build_xhr_ok_result(
                    ctx,
                    resp.status,
                    &resp.status_text,
                    &resp.final_url,
                    &text,
                    &resp.headers,
                ))
            }
            Err(e) => Ok(make_err(&e.to_string(), ctx)),
        }
    }

    fn build_xhr_ok_result(
        ctx: &mut HostContext<'_>,
        status: u16,
        status_text: &str,
        response_url: &str,
        response_text: &str,
        headers: &[(String, String)],
    ) -> Value {
        let obj = ctx.heap.alloc_object();
        let hdr_obj = ctx.heap.alloc_object();
        for (k, v) in headers {
            let k_atom = ctx.intern(&k.to_ascii_lowercase());
            let v_val = ctx.alloc_string(v);
            ctx.heap.set_object_prop(hdr_obj, k_atom, v_val, ctx.shapes);
        }

        let ok_atom = ctx.intern("ok");
        let status_atom = ctx.intern("status");
        let status_text_atom = ctx.intern("statusText");
        let response_url_atom = ctx.intern("responseURL");
        let response_text_atom = ctx.intern("responseText");
        let headers_atom = ctx.intern("headers");

        let st_val = ctx.alloc_string(status_text);
        let url_val = ctx.alloc_string(response_url);
        let body_val = ctx.alloc_string(response_text);

        ctx.heap.set_object_prop(obj, ok_atom, Value::TRUE, ctx.shapes);
        ctx.heap.set_object_prop(obj, status_atom, Value::from_i32(status as i32), ctx.shapes);
        ctx.heap.set_object_prop(obj, status_text_atom, st_val, ctx.shapes);
        ctx.heap.set_object_prop(obj, response_url_atom, url_val, ctx.shapes);
        ctx.heap.set_object_prop(obj, response_text_atom, body_val, ctx.shapes);
        ctx.heap.set_object_prop(obj, headers_atom, Value::from_object(hdr_obj), ctx.shapes);
        Value::from_object(obj)
    }

    fn get_node_property(
        &mut self,
        stable_id: u32,
        key: &str,
        ctx: &mut HostContext<'_>,
    ) -> Result<Value, JsError> {
        let Some(nid) = self.state.nodes.resolve(stable_id) else {
            return Ok(Value::UNDEFINED);
        };
        let kind = self.dom.kind(nid);
        match key {
            "nodeType" => Ok(Value::from_i32(match kind {
                NodeKind::Element => 1,
                NodeKind::Text => 3,
                NodeKind::Comment => 8,
                NodeKind::Document => 9,
            })),
            "nodeName" | "tagName" => {
                let name = match kind {
                    NodeKind::Element => self.dom.tag_name(nid).to_ascii_uppercase(),
                    NodeKind::Text => "#text".to_string(),
                    NodeKind::Comment => "#comment".to_string(),
                    NodeKind::Document => "#document".to_string(),
                };
                Ok(ctx.alloc_string(&name))
            }
            "nodeValue" | "data" => {
                match kind {
                    NodeKind::Text | NodeKind::Comment => Ok(ctx.alloc_string(self.dom.text(nid))),
                    _ => Ok(Value::NULL),
                }
            }
            "id" => Ok(ctx.alloc_string(self.dom.attr_id(nid).unwrap_or(""))),
            "className" => Ok(ctx.alloc_string(self.dom.attr_class(nid).unwrap_or(""))),
            "classList" => Ok(Value::from_host(HandleKind::ClassList(stable_id).to_handle())),
            "style" => Ok(Value::from_host(HandleKind::Style(stable_id).to_handle())),
            "dataset" => Ok(Value::from_host(HandleKind::Dataset(stable_id).to_handle())),
            "attributes" if kind == NodeKind::Element => {
                Ok(Value::from_host(HandleKind::NamedNodeMap(stable_id).to_handle()))
            }
            "textContent" | "innerText" => {
                let txt = collect_text_content(self.dom, nid);
                Ok(ctx.alloc_string(&txt))
            }
            "innerHTML" => {
                let html = serialize_inner_html(self.dom, nid);
                Ok(ctx.alloc_string(&html))
            }
            "outerHTML" => {
                let html = serialize_outer_html(self.dom, nid);
                Ok(ctx.alloc_string(&html))
            }
            "value" => Ok(ctx.alloc_string(self.dom.attr_value(nid).unwrap_or(""))),
            "selectionStart" | "selectionEnd" => {
                let len = self.dom.attr_value(nid).map(|v| v.chars().count() as i32).unwrap_or(0);
                Ok(Value::from_i32(len))
            }
            "checked" => Ok(Value::from_bool(self.dom.attr(nid, "checked").is_some())),
            "disabled" => Ok(Value::from_bool(self.dom.attr(nid, "disabled").is_some())),
            "hidden" => Ok(Value::from_bool(self.dom.attr(nid, "hidden").is_some())),
            "href" => {
                if kind == NodeKind::Element
                    && (self.dom.tag_name(nid).eq_ignore_ascii_case("a")
                        || self.dom.tag_name(nid).eq_ignore_ascii_case("area"))
                {
                    let s = self
                        .resolve_anchor_url(nid)
                        .map(|loc| loc.href)
                        .unwrap_or_default();
                    Ok(ctx.alloc_string(&s))
                } else {
                    Ok(ctx.alloc_string(self.dom.attr_href(nid).unwrap_or("")))
                }
            }
            "protocol" | "host" | "hostname" | "port" | "pathname" | "search" | "hash"
            | "origin"
                if kind == NodeKind::Element
                    && (self.dom.tag_name(nid).eq_ignore_ascii_case("a")
                        || self.dom.tag_name(nid).eq_ignore_ascii_case("area")) =>
            {
                let s = if let Some(loc) = self.resolve_anchor_url(nid) {
                    match key {
                        "protocol" => loc.protocol,
                        "host" => loc.host,
                        "hostname" => loc.hostname,
                        "port" => loc.port,
                        "pathname" => loc.pathname,
                        "search" => loc.search,
                        "hash" => loc.hash,
                        "origin" => loc.origin(),
                        _ => String::new(),
                    }
                } else {
                    String::new()
                };
                Ok(ctx.alloc_string(&s))
            }
            "src" => Ok(ctx.alloc_string(self.dom.attr_src(nid).unwrap_or(""))),
            // HTMLImageElement.width/height: unsigned-long reflection of the attribute,
            // falling back to the laid-out size.
            "width" | "height" if self.dom.tag(nid) == TagId::Img => {
                let from_attr = self
                    .dom
                    .attr(nid, key)
                    .and_then(|v| v.trim().parse::<f64>().ok())
                    .filter(|v| v.is_finite() && *v >= 0.0);
                let v = from_attr.unwrap_or_else(|| {
                    let r = self.element_rect(nid);
                    f64::from(if key == "width" { r[2] } else { r[3] })
                });
                Ok(Value::from_number(v.trunc()))
            }
            "type" => Ok(ctx.alloc_string(self.dom.attr_type(nid).unwrap_or(""))),
            "name" => Ok(ctx.alloc_string(self.dom.attr_name(nid).unwrap_or(""))),
            "placeholder" => Ok(ctx.alloc_string(self.dom.attr_placeholder(nid).unwrap_or(""))),
            "title" | "alt" | "rel" | "target" | "action" | "method" | "role" | "media"
            | "lang" | "dir" | "srcset" | "sizes" | "loading" => {
                let val = self.dom.attr(nid, key).unwrap_or("");
                Ok(ctx.alloc_string(val))
            }
            "crossOrigin" => match self.dom.attr(nid, "crossorigin") {
                Some(val) => Ok(ctx.alloc_string(val)),
                None => Ok(Value::NULL),
            },
            "tabIndex" => {
                if let Some(raw) = self.dom.attr(nid, "tabindex")
                    && let Ok(n) = raw.trim().parse::<i32>()
                {
                    Ok(Value::from_i32(n))
                } else if kind == NodeKind::Element
                    && matches!(
                        self.dom.tag_name(nid).to_ascii_lowercase().as_str(),
                        "a" | "button" | "input" | "select" | "textarea"
                    )
                {
                    Ok(Value::from_i32(0))
                } else {
                    Ok(Value::from_i32(-1))
                }
            }
            "parentElement" | "parentNode" => {
                let p = NodeId(self.dom.parent[nid.index()]);
                if p.is_none() || (key == "parentElement" && self.dom.kind(p) != NodeKind::Element) {
                    Ok(Value::NULL)
                } else if p == NodeId::ROOT {
                    Ok(Value::from_host(DOCUMENT_HANDLE))
                } else {
                    Ok(Value::from_host(self.state.nodes.handle_for(p)))
                }
            }
            "children" => {
                let kids = self.element_children(nid);
                Ok(self.alloc_node_array(&kids, ctx))
            }
            "childNodes" => {
                let kids: Vec<NodeId> = self.dom.children(nid).collect();
                Ok(self.alloc_node_array(&kids, ctx))
            }
            "firstElementChild" => {
                let first = self.dom.children(nid).find(|&c| self.dom.kind(c) == NodeKind::Element);
                Ok(self.node_handle_opt(first))
            }
            "lastElementChild" => {
                let last = self.dom.children(nid).filter(|&c| self.dom.kind(c) == NodeKind::Element).last();
                Ok(self.node_handle_opt(last))
            }
            "firstChild" => Ok(self.node_handle_opt(self.dom.children(nid).next())),
            "lastChild" => Ok(self.node_handle_opt(self.dom.children(nid).last())),
            "nextElementSibling" => Ok(self.node_handle_opt(self.next_element_sibling(nid))),
            "previousElementSibling" => Ok(self.node_handle_opt(self.prev_element_sibling(nid))),
            "nextSibling" => Ok(self.node_handle_opt(self.next_sibling(nid))),
            "previousSibling" => Ok(self.node_handle_opt(self.prev_sibling(nid))),
            "ownerDocument" => Ok(Value::from_host(DOCUMENT_HANDLE)),
            "scrollTop" => {
                let y = self.state.scroll_offsets.get(&stable_id).map(|o| o.1).unwrap_or(0.0);
                Ok(Value::from_number(y))
            }
            "scrollLeft" => {
                let x = self.state.scroll_offsets.get(&stable_id).map(|o| o.0).unwrap_or(0.0);
                Ok(Value::from_number(x))
            }
            "clientWidth" | "offsetWidth" => {
                self.ensure_layout_fresh();
                let r = self.element_rect(nid);
                Ok(Value::from_number(r[2].round() as f64))
            }
            "clientHeight" | "offsetHeight" => {
                self.ensure_layout_fresh();
                let r = self.element_rect(nid);
                Ok(Value::from_number(r[3].round() as f64))
            }
            "scrollWidth" => {
                self.ensure_layout_fresh();
                let r = self.element_rect(nid);
                let is_root_doc = kind == NodeKind::Element
                    && (self.dom.tag_name(nid).eq_ignore_ascii_case("html")
                        || self.dom.tag_name(nid).eq_ignore_ascii_case("body"));
                let w = if is_root_doc {
                    r[2].max(self.state.content_width)
                } else {
                    r[2]
                };
                Ok(Value::from_number(w.round() as f64))
            }
            "scrollHeight" => {
                self.ensure_layout_fresh();
                let r = self.element_rect(nid);
                let is_root_doc = kind == NodeKind::Element
                    && (self.dom.tag_name(nid).eq_ignore_ascii_case("html")
                        || self.dom.tag_name(nid).eq_ignore_ascii_case("body"));
                let h = if is_root_doc {
                    r[3].max(self.state.content_height)
                } else {
                    r[3]
                };
                Ok(Value::from_number(h.round() as f64))
            }
            "offsetLeft" => {
                self.ensure_layout_fresh();
                let r = self.element_rect(nid);
                Ok(Value::from_number(r[0].round() as f64))
            }
            "offsetTop" => {
                self.ensure_layout_fresh();
                let r = self.element_rect(nid);
                Ok(Value::from_number(r[1].round() as f64))
            }
            "submit" | "requestSubmit" if self.dom.tag(nid) == TagId::Form => {
                let atom = ctx.intern(key);
                let h = HandleKind::Node(stable_id).to_handle();
                let nid = ctx.heap.alloc_native_fn(atom, h.0);
                Ok(Value::from_native_fn(nid))
            }
            "getAttribute"
            | "hasAttribute"
            | "setAttribute"
            | "removeAttribute"
            | "toggleAttribute"
            | "hasAttributes"
            | "getAttributeNames"
            | "contains"
            | "cloneNode"
            | "querySelector"
            | "querySelectorAll"
            | "getElementsByTagName"
            | "getElementsByClassName"
            | "matches"
            | "closest"
            | "appendChild"
            | "removeChild"
            | "insertBefore"
            | "replaceChild"
            | "remove"
            | "append"
            | "prepend"
            | "before"
            | "after"
            | "replaceWith"
            | "replaceChildren"
            | "insertAdjacentElement"
            | "insertAdjacentText"
            | "insertAdjacentHTML"
            | "scrollIntoView"
            | "getBoundingClientRect"
            | "focus"
            | "blur"
            | "select"
            | "setSelectionRange"
            | "addEventListener"
            | "removeEventListener" => {
                let atom = ctx.intern(key);
                let h = HandleKind::Node(stable_id).to_handle();
                let nid = ctx.heap.alloc_native_fn(atom, h.0);
                Ok(Value::from_native_fn(nid))
            }
            _ => {
                if let Some(ev_name) = key.strip_prefix("on") {
                    let h = HandleKind::Node(stable_id).to_handle();
                    if let Some(&cb) = self.state.on_handlers.get(&(h, ev_name.to_string())) {
                        return Ok(cb);
                    }
                    return Ok(Value::NULL);
                }
                if let Some(&v) = self.state.node_props.get(&(stable_id, key.to_string())) {
                    return Ok(v);
                }
                if kind == NodeKind::Element {
                    let tag_lower = self.dom.tag_name(nid).to_ascii_lowercase();
                    let custom_proto = self
                        .state
                        .custom_elements
                        .get(&tag_lower)
                        .and_then(|v| v.as_closure())
                        .and_then(|cid| ctx.heap.closures.get(cid.0 as usize))
                        .and_then(|c| c.class_proto);
                    if let Some(v) = self.lookup_proto_chain(
                        &[
                            custom_proto,
                            self.state.html_element_proto,
                            self.state.element_proto,
                            self.state.node_proto,
                            self.state.event_target_proto,
                        ],
                        key,
                        ctx,
                    ) {
                        return Ok(v);
                    }
                } else if let Some(v) = self.lookup_proto_chain(
                    &[self.state.node_proto, self.state.event_target_proto],
                    key,
                    ctx,
                ) {
                    return Ok(v);
                }
                Ok(Value::UNDEFINED)
            }
        }
    }

    fn set_node_property(
        &mut self,
        stable_id: u32,
        key: &str,
        value: Value,
        ctx: &mut HostContext<'_>,
    ) -> Result<(), JsError> {
        let Some(nid) = self.state.nodes.resolve(stable_id) else {
            return Ok(());
        };
        match key {
            "id" => {
                let s = self.value_to_string(value, ctx);
                self.set_dom_attr_tracked(stable_id, nid, "id", &s);
            }
            "className" => {
                let s = self.value_to_string(value, ctx);
                if s.is_empty() {
                    self.remove_dom_attr(stable_id, nid, "class");
                } else {
                    self.set_dom_attr_tracked(stable_id, nid, "class", &s);
                }
            }
            "textContent" | "innerText" => {
                let s = if value.is_nullish() {
                    String::new()
                } else {
                    self.value_to_string(value, ctx)
                };
                let touches_style = self.is_style_element_or_descendant(nid)
                    || self.subtree_contains_style_element(nid);
                let state = &mut *self.state;
                self.dom.set_text_remap(nid, &s, &mut |moves| state.apply_node_moves(moves));
                self.mark_structural_style_mutated(touches_style);
            }
            "innerHTML" => {
                let s = if value.is_nullish() {
                    String::new()
                } else {
                    self.value_to_string(value, ctx)
                };
                let mut touches_style = self.is_style_element_or_descendant(nid)
                    || self.subtree_contains_style_element(nid);
                {
                    let state = &mut *self.state;
                    self.dom.replace_children_remap(nid, &[], &mut |moves| state.apply_node_moves(moves));
                }
                if !s.is_empty() {
                    let frag = html::parse_html_fragment(&s);
                    let cur_nid = self.state.nodes.resolve(stable_id).unwrap_or(nid);
                    let state = &mut *self.state;
                    self.dom.import_children_from_remap(
                        &frag.dom,
                        NodeId::ROOT,
                        cur_nid,
                        None,
                        &mut |moves| state.apply_node_moves(moves),
                    );
                    if !touches_style && self.subtree_contains_style_element(cur_nid) {
                        touches_style = true;
                    }
                }
                self.mark_structural_style_mutated(touches_style);
            }
            "value" => {
                let s = if value.is_nullish() {
                    String::new()
                } else {
                    self.value_to_string(value, ctx)
                };
                self.set_dom_attr_tracked(stable_id, nid, "value", &s);
            }
            "checked" => {
                if self.is_truthy(value, ctx) {
                    self.set_dom_attr_tracked(stable_id, nid, "checked", "");
                } else {
                    self.remove_dom_attr(stable_id, nid, "checked");
                }
            }
            "disabled" => {
                if self.is_truthy(value, ctx) {
                    self.set_dom_attr_tracked(stable_id, nid, "disabled", "");
                } else {
                    self.remove_dom_attr(stable_id, nid, "disabled");
                }
            }
            "hidden" => {
                if self.is_truthy(value, ctx) {
                    self.set_dom_attr_tracked(stable_id, nid, "hidden", "");
                } else {
                    self.remove_dom_attr(stable_id, nid, "hidden");
                }
            }
            "width" | "height" if self.dom.tag(nid) == TagId::Img => {
                let n = value
                    .as_number()
                    .unwrap_or_else(|| self.value_to_string(value, ctx).trim().parse().unwrap_or(0.0));
                let s = if n.is_finite() && n >= 0.0 { (n.trunc() as u64).to_string() } else { "0".into() };
                self.set_dom_attr_tracked(stable_id, nid, key, &s);
            }
            "href"
            | "src"
            | "type"
            | "name"
            | "placeholder"
            | "title"
            | "alt"
            | "rel"
            | "target"
            | "action"
            | "method"
            | "role"
            | "media"
            | "lang"
            | "dir"
            | "srcset"
            | "sizes"
            | "loading" => {
                let s = self.value_to_string(value, ctx);
                self.set_dom_attr_tracked(stable_id, nid, key, &s);
            }
            "crossOrigin" => {
                if value.is_nullish() {
                    self.remove_dom_attr(stable_id, nid, "crossorigin");
                } else {
                    let s = self.value_to_string(value, ctx);
                    self.set_dom_attr_tracked(stable_id, nid, "crossorigin", &s);
                }
            }
            "tabIndex" => {
                let n = value
                    .as_i32()
                    .or_else(|| value.as_number().map(|f| f as i32))
                    .unwrap_or(0);
                self.set_dom_attr_tracked(stable_id, nid, "tabindex", &n.to_string());
            }
            "protocol" | "host" | "hostname" | "port" | "pathname" | "search" | "hash" => {
                let is_hyperlink = self.dom.kind(nid) == NodeKind::Element
                    && (self.dom.tag_name(nid).eq_ignore_ascii_case("a")
                        || self.dom.tag_name(nid).eq_ignore_ascii_case("area"));
                if is_hyperlink {
                    if let Some(mut loc) = self.resolve_anchor_url(nid) {
                        let s = self.value_to_string(value, ctx);
                        match key {
                            "protocol" => {
                                let p = s.split(':').next().unwrap_or("").trim();
                                if !p.is_empty() {
                                    loc.protocol = format!("{}:", p.to_ascii_lowercase());
                                    loc.rebuild_href();
                                }
                            }
                            "host" => {
                                if let Some((hn, p)) = s.split_once(':') {
                                    loc.hostname = hn.to_string();
                                    loc.port = p.to_string();
                                    loc.host = if p.is_empty() { hn.to_string() } else { format!("{hn}:{p}") };
                                } else {
                                    loc.hostname = s.clone();
                                    loc.port.clear();
                                    loc.host = s;
                                }
                                loc.rebuild_href();
                            }
                            "hostname" => {
                                loc.hostname = s;
                                loc.host = if loc.port.is_empty() {
                                    loc.hostname.clone()
                                } else {
                                    format!("{}:{}", loc.hostname, loc.port)
                                };
                                loc.rebuild_href();
                            }
                            "port" => {
                                loc.port = s;
                                loc.host = if loc.port.is_empty() {
                                    loc.hostname.clone()
                                } else {
                                    format!("{}:{}", loc.hostname, loc.port)
                                };
                                loc.rebuild_href();
                            }
                            "pathname" => {
                                loc.pathname = if s.is_empty() || s.starts_with('/') {
                                    if s.is_empty() { "/".to_string() } else { s }
                                } else {
                                    format!("/{s}")
                                };
                                loc.rebuild_href();
                            }
                            "search" => {
                                loc.search = if s.is_empty() {
                                    String::new()
                                } else if s.starts_with('?') {
                                    s
                                } else {
                                    format!("?{s}")
                                };
                                loc.rebuild_href();
                            }
                            "hash" => {
                                loc.set_hash(&s);
                            }
                            _ => {}
                        }
                        self.set_dom_attr_tracked(stable_id, nid, "href", &loc.href);
                    }
                } else {
                    self.state
                        .node_props
                        .insert((stable_id, key.to_string()), value);
                }
            }
            "scrollTop" => {
                let v = value
                    .as_i32()
                    .map(|i| i as f64)
                    .or_else(|| value.as_number())
                    .unwrap_or(0.0);
                let clamped = if v.is_finite() { v.max(0.0) } else { 0.0 };
                self.state.scroll_offsets.entry(stable_id).or_insert((0.0, 0.0)).1 = clamped;
            }
            "scrollLeft" => {
                let v = value
                    .as_i32()
                    .map(|i| i as f64)
                    .or_else(|| value.as_number())
                    .unwrap_or(0.0);
                let clamped = if v.is_finite() { v.max(0.0) } else { 0.0 };
                self.state.scroll_offsets.entry(stable_id).or_insert((0.0, 0.0)).0 = clamped;
            }
            "nodeValue" | "data" => {
                let kind = self.dom.kind(nid);
                if kind == NodeKind::Text || kind == NodeKind::Comment {
                    let touches_style = self.is_style_element_or_descendant(nid);
                    let s = self.value_to_string(value, ctx);
                    let state = &mut *self.state;
                    self.dom.set_text_remap(nid, &s, &mut |moves| state.apply_node_moves(moves));
                    self.state.dom_dirty = true;
                    if touches_style {
                        self.state.style_dirty = true;
                        self.state.recomputed_dirty = true;
                        self.state.stylesheet_text_dirty = true;
                        self.state.ua_style_table = None;
                    }
                }
            }
            _ => {
                if let Some(ev_name) = key.strip_prefix("on") {
                    let h = HandleKind::Node(stable_id).to_handle();
                    if value.is_nullish() {
                        self.state.on_handlers.remove(&(h, ev_name.to_string()));
                    } else {
                        self.state.on_handlers.insert((h, ev_name.to_string()), value);
                    }
                } else {
                    self.state
                        .node_props
                        .insert((stable_id, key.to_string()), value);
                }
            }
        }
        Ok(())
    }

    fn call_node_method(
        &mut self,
        stable_id: u32,
        method: &str,
        args: &[Value],
        ctx: &mut HostContext<'_>,
    ) -> Result<Value, JsError> {
        let Some(nid) = self.state.nodes.resolve(stable_id) else {
            return match method {
                "getAttribute" => Ok(Value::NULL),
                "hasAttribute" | "contains" => Ok(Value::FALSE),
                _ => Ok(Value::UNDEFINED),
            };
        };
        match method {
            "getAttribute" => {
                let Some(&name_val) = args.first() else {
                    return Ok(Value::NULL);
                };
                if self.dom.kind(nid) != NodeKind::Element {
                    return Ok(Value::NULL);
                }
                let name = self.value_to_string(name_val, ctx);
                match self.dom.attr(nid, &name) {
                    Some(v) => Ok(ctx.alloc_string(v)),
                    None => Ok(Value::NULL),
                }
            }
            "setAttribute" => {
                if self.dom.kind(nid) == NodeKind::Element
                    && let Some(&name_val) = args.first()
                {
                    let name = self.value_to_string(name_val, ctx);
                    let val = if let Some(&v) = args.get(1) {
                        self.value_to_string(v, ctx)
                    } else {
                        "undefined".to_string()
                    };
                    self.set_dom_attr_tracked(stable_id, nid, &name, &val);
                }
                Ok(Value::UNDEFINED)
            }
            "removeAttribute" => {
                if self.dom.kind(nid) == NodeKind::Element
                    && let Some(&name_val) = args.first()
                {
                    let name = self.value_to_string(name_val, ctx);
                    self.remove_dom_attr(stable_id, nid, &name);
                }
                Ok(Value::UNDEFINED)
            }
            "hasAttribute" => {
                let Some(&name_val) = args.first() else {
                    return Ok(Value::FALSE);
                };
                if self.dom.kind(nid) != NodeKind::Element {
                    return Ok(Value::FALSE);
                }
                let name = self.value_to_string(name_val, ctx);
                Ok(Value::from_bool(self.dom.attr(nid, &name).is_some()))
            }
            "toggleAttribute" => {
                let Some(&name_val) = args.first() else {
                    return Ok(Value::FALSE);
                };
                if self.dom.kind(nid) != NodeKind::Element {
                    return Ok(Value::FALSE);
                }
                let name = self.value_to_string(name_val, ctx);
                let has = self.dom.attr(nid, &name).is_some();
                let force = args.get(1).filter(|v| !v.is_undefined()).map(|&v| self.is_truthy(v, ctx));
                let should_add = force.unwrap_or(!has);
                if should_add {
                    self.set_dom_attr_tracked(stable_id, nid, &name, "");
                    Ok(Value::TRUE)
                } else {
                    self.remove_dom_attr(stable_id, nid, &name);
                    Ok(Value::FALSE)
                }
            }
            "hasAttributes" => {
                if self.dom.kind(nid) == NodeKind::Element {
                    Ok(Value::from_bool(!self.dom.attrs(nid).is_empty()))
                } else {
                    Ok(Value::FALSE)
                }
            }
            "getAttributeNames" => {
                let mut names = Vec::new();
                if self.dom.kind(nid) == NodeKind::Element {
                    for attr in self.dom.attrs(nid) {
                        let n = self.dom.atoms.resolve(attr.name);
                        names.push(ctx.alloc_string(n));
                    }
                }
                Ok(Value::from_array(ctx.heap.alloc_array(names)))
            }
            "contains" => {
                let Some(other_h) = args.first().and_then(|v| v.as_host()) else {
                    return Ok(Value::FALSE);
                };
                let Some(HandleKind::Node(other_sid)) = HandleKind::from_handle(other_h) else {
                    return Ok(Value::FALSE);
                };
                let Some(other_nid) = self.state.nodes.resolve(other_sid) else {
                    return Ok(Value::FALSE);
                };
                if other_nid == nid {
                    return Ok(Value::TRUE);
                }
                let mut cur = NodeId(self.dom.parent[other_nid.index()]);
                while cur.is_some() {
                    if cur == nid {
                        return Ok(Value::TRUE);
                    }
                    cur = NodeId(self.dom.parent[cur.index()]);
                }
                Ok(Value::FALSE)
            }
            "cloneNode" => {
                let deep = args.first().map(|&v| self.is_truthy(v, ctx)).unwrap_or(false);
                let clone_nid = if self.dom.kind(nid) == NodeKind::Element {
                    let tag = self.dom.tag_name(nid).to_string();
                    let attrs_owned: Vec<(String, String)> = self
                        .dom
                        .attrs(nid)
                        .iter()
                        .map(|a| {
                            (
                                self.dom.atoms.resolve(a.name).to_string(),
                                self.dom.text_slice(a.value).to_string(),
                            )
                        })
                        .collect();
                    let attrs: Vec<(&str, &str)> = attrs_owned
                        .iter()
                        .map(|(k, v)| (k.as_str(), v.as_str()))
                        .collect();
                    let clone = self.dom.create_element(&tag, &attrs);
                    if deep {
                        let inner_html = serialize_inner_html(self.dom, nid);
                        if !inner_html.is_empty() {
                            let frag = html::parse_html_fragment(&inner_html);
                            let state = &mut *self.state;
                            self.dom.import_children_from_remap(
                                &frag.dom,
                                NodeId::ROOT,
                                clone,
                                None,
                                &mut |moves| state.apply_node_moves(moves),
                            );
                        }
                    }
                    clone
                } else if self.dom.kind(nid) == NodeKind::Text {
                    let text = self.dom.text(nid).to_string();
                    self.dom.create_text(&text)
                } else {
                    self.dom.create_element("div", &[])
                };
                Ok(Value::from_host(self.state.nodes.handle_for(clone_nid)))
            }
            "appendChild" => {
                let Some(child_h) = args.first().and_then(|v| v.as_host()) else {
                    return Ok(Value::NULL);
                };
                let Some(HandleKind::Node(child_sid)) = HandleKind::from_handle(child_h) else {
                    return Ok(Value::NULL);
                };
                if let Some(child_nid) = self.state.nodes.resolve(child_sid).filter(|&c| c != nid) {
                    let touches_style = self.is_style_element_or_descendant(nid)
                        || self.subtree_contains_style_element(child_nid);
                    let state = &mut *self.state;
                    self.dom.append_child_remap(nid, child_nid, &mut |moves| state.apply_node_moves(moves));
                    self.mark_structural_style_mutated(touches_style);
                }
                Ok(args[0])
            }
            "removeChild" => {
                let Some(child_h) = args.first().and_then(|v| v.as_host()) else {
                    return Ok(Value::NULL);
                };
                let Some(HandleKind::Node(child_sid)) = HandleKind::from_handle(child_h) else {
                    return Ok(Value::NULL);
                };
                if let Some(child_nid) = self.state.nodes.resolve(child_sid).filter(|&c| NodeId(self.dom.parent[c.index()]) == nid) {
                    let touches_style = self.is_style_element_or_descendant(nid)
                        || self.subtree_contains_style_element(child_nid);
                    let state = &mut *self.state;
                    self.dom.remove_child_remap(nid, child_nid, &mut |moves| state.apply_node_moves(moves));
                    self.mark_structural_style_mutated(touches_style);
                }
                Ok(args[0])
            }
            "insertBefore" => {
                let Some(new_h) = args.first().and_then(|v| v.as_host()) else {
                    return Ok(Value::NULL);
                };
                let Some(HandleKind::Node(new_sid)) = HandleKind::from_handle(new_h) else {
                    return Ok(Value::NULL);
                };
                let ref_nid = args
                    .get(1)
                    .and_then(|v| v.as_host())
                    .and_then(HandleKind::from_handle)
                    .and_then(|k| match k {
                        HandleKind::Node(s) => self.state.nodes.resolve(s),
                        _ => None,
                    })
                    .filter(|&r| NodeId(self.dom.parent[r.index()]) == nid);
                if let Some(new_nid) = self.state.nodes.resolve(new_sid).filter(|&n| n != nid) {
                    let touches_style = self.is_style_element_or_descendant(nid)
                        || self.subtree_contains_style_element(new_nid);
                    let state = &mut *self.state;
                    self.dom.insert_before_remap(nid, new_nid, ref_nid, &mut |moves| state.apply_node_moves(moves));
                    self.mark_structural_style_mutated(touches_style);
                }
                Ok(args[0])
            }
            "replaceChild" => {
                let Some(new_h) = args.first().and_then(|v| v.as_host()) else {
                    return Ok(Value::NULL);
                };
                let Some(old_h) = args.get(1).and_then(|v| v.as_host()) else {
                    return Ok(Value::NULL);
                };
                let (Some(HandleKind::Node(new_sid)), Some(HandleKind::Node(old_sid))) =
                    (HandleKind::from_handle(new_h), HandleKind::from_handle(old_h))
                else {
                    return Ok(Value::NULL);
                };
                let maybe_nodes = self.state.nodes.resolve(new_sid).zip(self.state.nodes.resolve(old_sid));
                if let Some((new_nid, old_nid)) = maybe_nodes.filter(|&(n, o)| NodeId(self.dom.parent[o.index()]) == nid && n != nid) {
                    let touches_style = self.is_style_element_or_descendant(nid)
                        || self.subtree_contains_style_element(new_nid)
                        || self.subtree_contains_style_element(old_nid);
                    let state = &mut *self.state;
                    self.dom.insert_before_remap(nid, new_nid, Some(old_nid), &mut |moves| state.apply_node_moves(moves));
                    if let (Some(cur_p), Some(cur_old)) =
                        (self.state.nodes.resolve(stable_id), self.state.nodes.resolve(old_sid))
                    {
                        let state = &mut *self.state;
                        self.dom.remove_child_remap(cur_p, cur_old, &mut |moves| state.apply_node_moves(moves));
                    }
                    self.mark_structural_style_mutated(touches_style);
                }
                Ok(args[1])
            }
            "remove" => {
                let p = NodeId(self.dom.parent[nid.index()]);
                if p.is_some() {
                    let touches_style = self.is_style_element_or_descendant(p)
                        || self.subtree_contains_style_element(nid);
                    let state = &mut *self.state;
                    self.dom.remove_child_remap(p, nid, &mut |moves| state.apply_node_moves(moves));
                    self.mark_structural_style_mutated(touches_style);
                }
                Ok(Value::UNDEFINED)
            }
            "setSelectionRange" => Ok(Value::UNDEFINED),
            "click" => Err(JsError::TypeError("Element.click delegates to prototype".into())),
            "append" => {
                for &arg in args {
                    if let Some(h) = arg.as_host()
                        && let Some(HandleKind::Node(csid)) = HandleKind::from_handle(h)
                        && let (Some(cur_p), Some(cnid)) =
                            (self.state.nodes.resolve(stable_id), self.state.nodes.resolve(csid))
                    {
                        if cnid != cur_p {
                            let touches_style = self.is_style_element_or_descendant(cur_p)
                                || self.subtree_contains_style_element(cnid);
                            let state = &mut *self.state;
                            self.dom.append_child_remap(cur_p, cnid, &mut |moves| state.apply_node_moves(moves));
                            self.mark_structural_style_mutated(touches_style);
                        }
                    } else if !arg.is_nullish() {
                        let s = self.value_to_string(arg, ctx);
                        let t = self.dom.create_text(&s);
                        if let Some(cur_p) = self.state.nodes.resolve(stable_id) {
                            let touches_style = self.is_style_element_or_descendant(cur_p);
                            let state = &mut *self.state;
                            self.dom.append_child_remap(cur_p, t, &mut |moves| state.apply_node_moves(moves));
                            self.mark_structural_style_mutated(touches_style);
                        }
                    }
                }
                Ok(Value::UNDEFINED)
            }
            "prepend" => {
                let anchor_sid = self.dom.children(nid).next().map(|c| self.state.nodes.intern(c));
                for &arg in args {
                    let ref_nid = anchor_sid.and_then(|asid| self.state.nodes.resolve(asid));
                    if let Some(h) = arg.as_host()
                        && let Some(HandleKind::Node(csid)) = HandleKind::from_handle(h)
                        && let (Some(cur_p), Some(cnid)) =
                            (self.state.nodes.resolve(stable_id), self.state.nodes.resolve(csid))
                    {
                        if cnid != cur_p && Some(cnid) != ref_nid {
                            let touches_style = self.is_style_element_or_descendant(cur_p)
                                || self.subtree_contains_style_element(cnid);
                            let state = &mut *self.state;
                            self.dom.insert_before_remap(cur_p, cnid, ref_nid, &mut |moves| state.apply_node_moves(moves));
                            self.mark_structural_style_mutated(touches_style);
                        }
                    } else if !arg.is_nullish() {
                        let s = self.value_to_string(arg, ctx);
                        let t = self.dom.create_text(&s);
                        let ref_nid = anchor_sid.and_then(|asid| self.state.nodes.resolve(asid));
                        if let Some(cur_p) = self.state.nodes.resolve(stable_id) {
                            let touches_style = self.is_style_element_or_descendant(cur_p);
                            let state = &mut *self.state;
                            self.dom.insert_before_remap(cur_p, t, ref_nid, &mut |moves| state.apply_node_moves(moves));
                            self.mark_structural_style_mutated(touches_style);
                        }
                    }
                }
                Ok(Value::UNDEFINED)
            }
            "before" => {
                let p = NodeId(self.dom.parent[nid.index()]);
                if p.is_some() {
                    let p_sid = self.state.nodes.intern(p);
                    for &arg in args {
                        if let Some(h) = arg.as_host()
                            && let Some(HandleKind::Node(csid)) = HandleKind::from_handle(h)
                            && let (Some(cur_p), Some(cur_self), Some(cnid)) = (
                                self.state.nodes.resolve(p_sid),
                                self.state.nodes.resolve(stable_id),
                                self.state.nodes.resolve(csid),
                            )
                        {
                            if cnid != cur_p && cnid != cur_self {
                                let touches_style = self.is_style_element_or_descendant(cur_p)
                                    || self.subtree_contains_style_element(cnid);
                                let state = &mut *self.state;
                                self.dom.insert_before_remap(cur_p, cnid, Some(cur_self), &mut |moves| state.apply_node_moves(moves));
                                self.mark_structural_style_mutated(touches_style);
                            }
                        } else if !arg.is_nullish() {
                            let s = self.value_to_string(arg, ctx);
                            let t = self.dom.create_text(&s);
                            if let (Some(cur_p), Some(cur_self)) = (
                                self.state.nodes.resolve(p_sid),
                                self.state.nodes.resolve(stable_id),
                            ) {
                                let touches_style = self.is_style_element_or_descendant(cur_p);
                                let state = &mut *self.state;
                                self.dom.insert_before_remap(cur_p, t, Some(cur_self), &mut |moves| state.apply_node_moves(moves));
                                self.mark_structural_style_mutated(touches_style);
                            }
                        }
                    }
                }
                Ok(Value::UNDEFINED)
            }
            "after" => {
                let p = NodeId(self.dom.parent[nid.index()]);
                if p.is_some() {
                    let p_sid = self.state.nodes.intern(p);
                    let anchor_sid = self.next_sibling(nid).map(|s| self.state.nodes.intern(s));
                    for &arg in args {
                        let ref_nid = anchor_sid.and_then(|asid| self.state.nodes.resolve(asid));
                        if let Some(h) = arg.as_host()
                            && let Some(HandleKind::Node(csid)) = HandleKind::from_handle(h)
                            && let (Some(cur_p), Some(cnid)) = (
                                self.state.nodes.resolve(p_sid),
                                self.state.nodes.resolve(csid),
                            )
                        {
                            if cnid != cur_p && Some(cnid) != ref_nid {
                                let touches_style = self.is_style_element_or_descendant(cur_p)
                                    || self.subtree_contains_style_element(cnid);
                                let state = &mut *self.state;
                                self.dom.insert_before_remap(cur_p, cnid, ref_nid, &mut |moves| state.apply_node_moves(moves));
                                self.mark_structural_style_mutated(touches_style);
                            }
                        } else if !arg.is_nullish() {
                            let s = self.value_to_string(arg, ctx);
                            let t = self.dom.create_text(&s);
                            let ref_nid = anchor_sid.and_then(|asid| self.state.nodes.resolve(asid));
                            if let Some(cur_p) = self.state.nodes.resolve(p_sid) {
                                let touches_style = self.is_style_element_or_descendant(cur_p);
                                let state = &mut *self.state;
                                self.dom.insert_before_remap(cur_p, t, ref_nid, &mut |moves| state.apply_node_moves(moves));
                                self.mark_structural_style_mutated(touches_style);
                            }
                        }
                    }
                }
                Ok(Value::UNDEFINED)
            }
            "replaceWith" => {
                let p = NodeId(self.dom.parent[nid.index()]);
                if p.is_some() {
                    let p_sid = self.state.nodes.intern(p);
                    for &arg in args {
                        if let Some(h) = arg.as_host()
                            && let Some(HandleKind::Node(csid)) = HandleKind::from_handle(h)
                            && let (Some(cur_p), Some(cur_self), Some(cnid)) = (
                                self.state.nodes.resolve(p_sid),
                                self.state.nodes.resolve(stable_id),
                                self.state.nodes.resolve(csid),
                            )
                        {
                            if cnid != cur_p && cnid != cur_self {
                                let touches_style = self.is_style_element_or_descendant(cur_p)
                                    || self.subtree_contains_style_element(cnid);
                                let state = &mut *self.state;
                                self.dom.insert_before_remap(cur_p, cnid, Some(cur_self), &mut |moves| state.apply_node_moves(moves));
                                self.mark_structural_style_mutated(touches_style);
                            }
                        } else if !arg.is_nullish() {
                            let s = self.value_to_string(arg, ctx);
                            let t = self.dom.create_text(&s);
                            if let (Some(cur_p), Some(cur_self)) = (
                                self.state.nodes.resolve(p_sid),
                                self.state.nodes.resolve(stable_id),
                            ) {
                                let touches_style = self.is_style_element_or_descendant(cur_p);
                                let state = &mut *self.state;
                                self.dom.insert_before_remap(cur_p, t, Some(cur_self), &mut |moves| state.apply_node_moves(moves));
                                self.mark_structural_style_mutated(touches_style);
                            }
                        }
                    }
                    if let (Some(cur_p), Some(cur_self)) = (
                        self.state.nodes.resolve(p_sid),
                        self.state.nodes.resolve(stable_id),
                    ) {
                        let touches_style = self.is_style_element_or_descendant(cur_p)
                            || self.subtree_contains_style_element(cur_self);
                        let state = &mut *self.state;
                        self.dom.remove_child_remap(cur_p, cur_self, &mut |moves| state.apply_node_moves(moves));
                        self.mark_structural_style_mutated(touches_style);
                    }
                }
                Ok(Value::UNDEFINED)
            }
            "replaceChildren" => {
                let mut new_kids = Vec::new();
                let mut touches_style = self.is_style_element_or_descendant(nid)
                    || self.subtree_contains_style_element(nid);
                for &arg in args {
                    if let Some(h) = arg.as_host()
                        && let Some(HandleKind::Node(csid)) = HandleKind::from_handle(h)
                        && let Some(cnid) = self.state.nodes.resolve(csid)
                    {
                        if cnid != nid {
                            if !touches_style && self.subtree_contains_style_element(cnid) {
                                touches_style = true;
                            }
                            new_kids.push(cnid);
                        }
                    } else if !arg.is_nullish() {
                        let s = self.value_to_string(arg, ctx);
                        new_kids.push(self.dom.create_text(&s));
                    }
                }
                let state = &mut *self.state;
                self.dom.replace_children_remap(nid, &new_kids, &mut |moves| state.apply_node_moves(moves));
                self.mark_structural_style_mutated(touches_style);
                Ok(Value::UNDEFINED)
            }
            "insertAdjacentElement" => {
                if let (Some(&pos_val), Some(&el_val)) = (args.first(), args.get(1))
                    && let Some(h) = el_val.as_host()
                    && let Some(HandleKind::Node(child_sid)) = HandleKind::from_handle(h)
                    && let Some(child_nid) = self.state.nodes.resolve(child_sid)
                {
                    let pos = self.value_to_string(pos_val, ctx).to_ascii_lowercase();
                    let (dst_parent, ref_child) = match pos.as_str() {
                        "beforebegin" => (NodeId(self.dom.parent[nid.index()]), Some(nid)),
                        "afterbegin" => (nid, self.dom.children(nid).next()),
                        "beforeend" => (nid, None),
                        "afterend" => (NodeId(self.dom.parent[nid.index()]), self.next_sibling(nid)),
                        _ => (NodeId::NONE, None),
                    };
                    if dst_parent.is_some() {
                        let touches_style = self.is_style_element_or_descendant(dst_parent)
                            || self.subtree_contains_style_element(child_nid);
                        let state = &mut *self.state;
                        self.dom.insert_before_remap(
                            dst_parent,
                            child_nid,
                            ref_child,
                            &mut |moves| state.apply_node_moves(moves),
                        );
                        self.mark_structural_style_mutated(touches_style);
                        return Ok(el_val);
                    }
                }
                Ok(Value::NULL)
            }
            "insertAdjacentText" => {
                if let (Some(&pos_val), Some(&txt_val)) = (args.first(), args.get(1)) {
                    let pos = self.value_to_string(pos_val, ctx).to_ascii_lowercase();
                    let txt = self.value_to_string(txt_val, ctx);
                    let (dst_parent, ref_child) = match pos.as_str() {
                        "beforebegin" => (NodeId(self.dom.parent[nid.index()]), Some(nid)),
                        "afterbegin" => (nid, self.dom.children(nid).next()),
                        "beforeend" => (nid, None),
                        "afterend" => (NodeId(self.dom.parent[nid.index()]), self.next_sibling(nid)),
                        _ => (NodeId::NONE, None),
                    };
                    if dst_parent.is_some() {
                        let touches_style = self.is_style_element_or_descendant(dst_parent);
                        let t = self.dom.create_text(&txt);
                        let state = &mut *self.state;
                        self.dom
                            .insert_before_remap(dst_parent, t, ref_child, &mut |moves| {
                                state.apply_node_moves(moves)
                            });
                        self.mark_structural_style_mutated(touches_style);
                    }
                }
                Ok(Value::UNDEFINED)
            }
            "insertAdjacentHTML" => {
                if let (Some(&pos_val), Some(&html_val)) = (args.first(), args.get(1)) {
                    let pos = self.value_to_string(pos_val, ctx).to_ascii_lowercase();
                    let html_str = self.value_to_string(html_val, ctx);
                    let frag = html::parse_html_fragment(&html_str);
                    let (dst_parent, ref_child) = match pos.as_str() {
                        "beforebegin" => (NodeId(self.dom.parent[nid.index()]), Some(nid)),
                        "afterbegin" => (nid, self.dom.children(nid).next()),
                        "beforeend" => (nid, None),
                        "afterend" => (NodeId(self.dom.parent[nid.index()]), self.next_sibling(nid)),
                        _ => (NodeId::NONE, None),
                    };
                    if dst_parent.is_some() {
                        let touches_style = self.is_style_element_or_descendant(dst_parent)
                            || frag.dom.descendants(NodeId::ROOT).any(|d| {
                                frag.dom.kind(d) == NodeKind::Element
                                    && frag.dom.tag_name(d).eq_ignore_ascii_case("style")
                            });
                        let state = &mut *self.state;
                        self.dom.import_children_from_remap(
                            &frag.dom,
                            NodeId::ROOT,
                            dst_parent,
                            ref_child,
                            &mut |moves| state.apply_node_moves(moves),
                        );
                        self.mark_structural_style_mutated(touches_style);
                    }
                }
                Ok(Value::UNDEFINED)
            }
            "querySelector" => {
                let Some(&sel_val) = args.first() else {
                    return Ok(Value::NULL);
                };
                let sel = self.value_to_string(sel_val, ctx);
                let found = css::query_selector(self.dom, nid, &sel);
                Ok(self.node_handle_opt(found))
            }
            "querySelectorAll" => {
                let Some(&sel_val) = args.first() else {
                    return Ok(Value::from_array(ctx.heap.alloc_array(Vec::new())));
                };
                let sel = self.value_to_string(sel_val, ctx);
                let found = css::query_selector_all(self.dom, nid, &sel);
                Ok(self.alloc_node_array(&found, ctx))
            }
            "matches" => {
                let Some(&sel_val) = args.first() else {
                    return Ok(Value::FALSE);
                };
                let sel = self.value_to_string(sel_val, ctx);
                Ok(Value::from_bool(css::element_matches(self.dom, nid, &sel)))
            }
            "closest" => {
                let Some(&sel_val) = args.first() else {
                    return Ok(Value::NULL);
                };
                let sel = self.value_to_string(sel_val, ctx);
                let mut cur = nid;
                while cur.is_some() {
                    if self.dom.kind(cur) == NodeKind::Element
                        && css::element_matches(self.dom, cur, &sel)
                    {
                        return Ok(Value::from_host(self.state.nodes.handle_for(cur)));
                    }
                    cur = NodeId(self.dom.parent[cur.index()]);
                }
                Ok(Value::NULL)
            }
            "getElementsByTagName" => {
                let tag = args
                    .first()
                    .map(|&v| self.value_to_string(v, ctx))
                    .unwrap_or_default();
                let mut out = Vec::new();
                for desc in self.dom.descendants(nid) {
                    if desc != nid
                        && self.dom.kind(desc) == NodeKind::Element
                        && (tag == "*" || self.dom.tag_name(desc).eq_ignore_ascii_case(&tag))
                    {
                        out.push(desc);
                    }
                }
                Ok(self.alloc_node_array(&out, ctx))
            }
            "getElementsByClassName" => {
                let cls = args
                    .first()
                    .map(|&v| self.value_to_string(v, ctx))
                    .unwrap_or_default();
                let wanted: Vec<&str> = cls.split_ascii_whitespace().collect();
                let mut out = Vec::new();
                if !wanted.is_empty() {
                    for desc in self.dom.descendants(nid) {
                        if desc != nid
                            && self.dom.kind(desc) == NodeKind::Element
                            && let Some(c) = self.dom.attr_class(desc)
                            && wanted.iter().all(|w| c.split_ascii_whitespace().any(|t| t == *w))
                        {
                            out.push(desc);
                        }
                    }
                }
                Ok(self.alloc_node_array(&out, ctx))
            }
            "addEventListener" => {
                self.add_listener(HandleKind::Node(stable_id).to_handle(), args, ctx);
                Ok(Value::UNDEFINED)
            }
            "removeEventListener" => {
                self.remove_listener(HandleKind::Node(stable_id).to_handle(), args, ctx);
                Ok(Value::UNDEFINED)
            }
            "focus" | "blur" | "scrollIntoView" | "select" => Ok(Value::UNDEFINED),
            "dispatchEvent" => Err(JsError::TypeError(
                "Node.dispatchEvent delegates to prototype".into(),
            )),
            "getBoundingClientRect" => {
                self.ensure_layout_fresh();
                let r = self.element_rect(nid);
                let x = r[0] as f64;
                let y = r[1] as f64;
                let w = r[2] as f64;
                let h = r[3] as f64;
                let obj = ctx.heap.alloc_object_with_proto(self.state.dom_rect_proto);
                for (k, v) in [
                    ("top", y),
                    ("left", x),
                    ("right", x + w),
                    ("bottom", y + h),
                    ("width", w),
                    ("height", h),
                    ("x", x),
                    ("y", y),
                ] {
                    let atom = ctx.intern(k);
                    ctx.heap.set_object_prop(obj, atom, Value::from_number(v), ctx.shapes);
                }
                Ok(Value::from_object(obj))
            }
            "submit" | "requestSubmit" if self.dom.tag(nid) == TagId::Form => {
                // The embedder performs the navigation (see `JsRuntime::take_pending_form_submit`).
                self.state.pending_form_submit = Some(stable_id);
                Ok(Value::UNDEFINED)
            }
            _ => Err(JsError::TypeError(format!(
                "Element has no method '{method}'"
            ))),
        }
    }
}

impl<'a> HostEnv for DomHost<'a> {
    fn get_property(
        &mut self,
        handle: HostHandle,
        key: AtomId,
        ctx: &mut HostContext<'_>,
    ) -> Result<Value, JsError> {
        // Flush pending writes before DOM reads, except the lookups that *are* the next write
        // call (`document` / `document.write`), so markup split across writes stays balanced.
        if !self.state.doc_write_buf.is_empty()
            && !matches!(ctx.atom_str(key), "document" | "write" | "writeln")
        {
            self.flush_document_writes();
        }
        let name = ctx.atom_str(key).to_string();
        let Some(kind) = HandleKind::from_handle(handle) else {
            return Ok(Value::UNDEFINED);
        };
        match kind {
            HandleKind::Node(sid) => self.get_node_property(sid, &name, ctx),
            HandleKind::Window => match name.as_str() {
                "window" | "self" | "globalThis" | "parent" | "top" | "frames" => {
                    Ok(Value::from_host(WINDOW_HANDLE))
                }
                "document" => Ok(Value::from_host(DOCUMENT_HANDLE)),
                "localStorage" => Ok(Value::from_host(LOCAL_STORAGE_HANDLE)),
                "sessionStorage" => Ok(Value::from_host(SESSION_STORAGE_HANDLE)),
                "location" => Ok(Value::from_host(LOCATION_HANDLE)),
                "customElements" => Ok(Value::from_host(CUSTOM_ELEMENTS_HANDLE)),
                "history" => Ok(Value::from_host(HISTORY_HANDLE)),
                "navigator" => Ok(Value::from_host(NAVIGATOR_HANDLE)),
                "innerWidth" => Ok(Value::from_number(self.state.viewport_w as f64)),
                "innerHeight" => Ok(Value::from_number(self.state.viewport_h as f64)),
                "addEventListener"
                | "removeEventListener"
                | "setTimeout"
                | "clearTimeout"
                | "setInterval"
                | "clearInterval"
                | "requestAnimationFrame"
                | "cancelAnimationFrame"
                | "matchMedia"
                | "getComputedStyle"
                | "scrollTo"
                | "alert" => {
                    let atom = ctx.intern(&name);
                    let nid = ctx.heap.alloc_native_fn(atom, WINDOW_HANDLE.0);
                    Ok(Value::from_native_fn(nid))
                }
                _ => {
                    if let Some(ev) = name.strip_prefix("on") {
                        return Ok(self
                            .state
                            .on_handlers
                            .get(&(WINDOW_HANDLE, ev.to_string()))
                            .copied()
                            .unwrap_or(Value::NULL));
                    }
                    if let Some(&v) = self.state.window_props.get(&name) {
                        return Ok(v);
                    }
                    if let Some(v) = self.lookup_proto_chain(
                        &[self.state.window_proto, self.state.event_target_proto],
                        &name,
                        ctx,
                    ) {
                        return Ok(v);
                    }
                    Ok(Value::UNDEFINED)
                }
            },
            HandleKind::Document => match name.as_str() {
                "nodeType" => Ok(Value::from_i32(9)),
                "nodeName" => Ok(ctx.alloc_string("#document")),
                "ownerDocument" => Ok(Value::NULL),
                "documentElement" => {
                    let html = find_first_tag(self.dom, NodeId::ROOT, "html");
                    Ok(self.node_handle_opt(html))
                }
                "head" => {
                    let head = find_first_tag(self.dom, NodeId::ROOT, "head");
                    Ok(self.node_handle_opt(head))
                }
                "body" => {
                    let body = find_first_tag(self.dom, NodeId::ROOT, "body");
                    Ok(self.node_handle_opt(body))
                }
                "location" => Ok(Value::from_host(LOCATION_HANDLE)),
                "defaultView" => Ok(Value::from_host(WINDOW_HANDLE)),
                "compatMode" => Ok(ctx.alloc_string("CSS1Compat")),
                "readyState" => Ok(ctx.alloc_string(self.state.ready_state)),
                // `document.domain` getter: the document's host (no port), "" for opaque origins.
                "domain" => {
                    let host = self.state.location.hostname.clone();
                    Ok(ctx.alloc_string(&host))
                }
                "title" => {
                    let t = find_first_tag(self.dom, NodeId::ROOT, "title")
                        .map(|n| collect_text_content(self.dom, n))
                        .unwrap_or_default();
                    Ok(ctx.alloc_string(&t))
                }
                "cookie" => {
                    let req_path = &self.state.location.pathname;
                    let joined: Vec<String> = self
                        .state
                        .cookies
                        .iter()
                        .filter(|c| cookie_path_matches(req_path, &c.path))
                        .map(|c| format!("{}={}", c.name, c.value))
                        .collect();
                    Ok(ctx.alloc_string(&joined.join("; ")))
                }
                "currentScript" => Ok(self
                    .state
                    .current_script
                    .map(|sid| Value::from_host(HandleKind::Node(sid).to_handle()))
                    .unwrap_or(Value::NULL)),
                "scripts" => {
                    let mut out = Vec::new();
                    for desc in self.dom.descendants(NodeId::ROOT) {
                        if self.dom.kind(desc) == NodeKind::Element
                            && self.dom.tag_name(desc).eq_ignore_ascii_case("script")
                        {
                            out.push(desc);
                        }
                    }
                    Ok(self.alloc_node_array(&out, ctx))
                }
                "forms" => {
                    let out: Vec<NodeId> = self
                        .dom
                        .descendants(NodeId::ROOT)
                        .filter(|&d| {
                            self.dom.kind(d) == NodeKind::Element && self.dom.tag(d) == TagId::Form
                        })
                        .collect();
                    Ok(self.alloc_node_array(&out, ctx))
                }
                "styleSheets" => Ok(Value::from_array(ctx.heap.alloc_array(Vec::new()))),
                "children" => {
                    let kids = self.element_children(NodeId::ROOT);
                    Ok(self.alloc_node_array(&kids, ctx))
                }
                "childNodes" => {
                    let kids: Vec<NodeId> = self.dom.children(NodeId::ROOT).collect();
                    Ok(self.alloc_node_array(&kids, ctx))
                }
                "getElementById"
                | "querySelector"
                | "querySelectorAll"
                | "getElementsByTagName"
                | "getElementsByClassName"
                | "createElement"
                | "createElementNS"
                | "createTextNode"
                | "createComment"
                | "createDocumentFragment"
                | "createRange"
                | "addEventListener"
                | "removeEventListener"
                | "contains"
                | "write"
                | "writeln" => {
                    let atom = ctx.intern(&name);
                    let nid = ctx.heap.alloc_native_fn(atom, DOCUMENT_HANDLE.0);
                    Ok(Value::from_native_fn(nid))
                }
                _ => {
                    if let Some(&v) = self.state.doc_props.get(&name) {
                        return Ok(v);
                    }
                    if let Some(v) = self.lookup_proto_chain(
                        &[
                            self.state.document_proto,
                            self.state.node_proto,
                            self.state.event_target_proto,
                        ],
                        &name,
                        ctx,
                    ) {
                        return Ok(v);
                    }
                    // Legacy named access (`document.searchsite`): only reached after expandos
                    // and the prototype chain miss, so ordinary property reads never scan.
                    match self.document_named_element(&name) {
                        Some(n) => Ok(self.node_handle_opt(Some(n))),
                        None => Ok(Value::UNDEFINED),
                    }
                }
            },
            HandleKind::LocalStorage | HandleKind::SessionStorage => {
                let is_session = matches!(kind, HandleKind::SessionStorage);
                match name.as_str() {
                    "length" => {
                        let (_, order) = self.storage_parts(is_session);
                        Ok(Value::from_i32(order.len() as i32))
                    }
                    "getItem" | "setItem" | "removeItem" | "clear" | "key" => {
                        let atom = ctx.intern(&name);
                        let nid = ctx.heap.alloc_native_fn(atom, handle.0);
                        Ok(Value::from_native_fn(nid))
                    }
                    _ => {
                        let (map, _) = self.storage_parts(is_session);
                        Ok(map
                            .get(&name)
                            .map(|s| ctx.alloc_string(s))
                            .unwrap_or(Value::UNDEFINED))
                    }
                }
            }
            HandleKind::Location => match name.as_str() {
                "assign" | "replace" | "reload" | "toString" => {
                    let atom = ctx.intern(&name);
                    let nid = ctx.heap.alloc_native_fn(atom, LOCATION_HANDLE.0);
                    Ok(Value::from_native_fn(nid))
                }
                _ => {
                    let s = match name.as_str() {
                        "href" => self.state.location.href.clone(),
                        "hash" => self.state.location.hash.clone(),
                        "pathname" => self.state.location.pathname.clone(),
                        "host" => self.state.location.host.clone(),
                        "hostname" => self.state.location.hostname.clone(),
                        "port" => self.state.location.port.clone(),
                        "protocol" => self.state.location.protocol.clone(),
                        "search" => self.state.location.search.clone(),
                        "origin" => self.state.location.origin(),
                        _ => return Ok(Value::UNDEFINED),
                    };
                    Ok(ctx.alloc_string(&s))
                }
            },
            HandleKind::ClassList(sid) => {
                let Some(nid) = self.state.nodes.resolve(sid) else {
                    return Ok(Value::UNDEFINED);
                };
                let cls = self.dom.attr_class(nid).unwrap_or("");
                match name.as_str() {
                    "length" => Ok(Value::from_i32(cls.split_ascii_whitespace().count() as i32)),
                    "value" => Ok(ctx.alloc_string(cls)),
                    "item" | "contains" | "add" | "remove" | "toggle" | "replace"
                    | "toString" => {
                        let atom = ctx.intern(&name);
                        let nid = ctx.heap.alloc_native_fn(atom, handle.0);
                        Ok(Value::from_native_fn(nid))
                    }
                    _ => {
                        if let Some(idx) = parse_canonical_index(&name) {
                            Ok(cls
                                .split_ascii_whitespace()
                                .nth(idx)
                                .map(|t| ctx.alloc_string(t))
                                .unwrap_or(Value::UNDEFINED))
                        } else {
                            Ok(Value::UNDEFINED)
                        }
                    }
                }
            }
            HandleKind::Style(sid) => {
                let Some(nid) = self.state.nodes.resolve(sid) else {
                    return Ok(Value::UNDEFINED);
                };
                match name.as_str() {
                    "getPropertyValue"
                    | "setProperty"
                    | "removeProperty"
                    | "item"
                    | "getPropertyPriority"
                    | "toString" => {
                        let atom = ctx.intern(&name);
                        let nid = ctx.heap.alloc_native_fn(atom, handle.0);
                        Ok(Value::from_native_fn(nid))
                    }
                    "cssText" => Ok(ctx.alloc_string(self.dom.attr_style(nid).unwrap_or(""))),
                    "length" => {
                        let len = self
                            .dom
                            .attr_style(nid)
                            .map(parse_inline_style)
                            .map(|p| p.len())
                            .unwrap_or(0);
                        Ok(Value::from_i32(len as i32))
                    }
                    "parentRule" => Ok(Value::NULL),
                    _ => {
                        if let Some(idx) = parse_canonical_index(&name) {
                            let prop_name = self
                                .dom
                                .attr_style(nid)
                                .map(parse_inline_style)
                                .and_then(|p| p.get(idx).map(|(k, _)| k.clone()));
                            Ok(prop_name
                                .map(|k| ctx.alloc_string(&k))
                                .unwrap_or(Value::UNDEFINED))
                        } else if let Some(proto_val) = self.lookup_proto_chain(
                            &[self.state.css_style_decl_proto],
                            &name,
                            ctx,
                        ) {
                            Ok(proto_val)
                        } else {
                            let kebab = style_prop_to_kebab(&name);
                            let has_inline = self
                                .dom
                                .attr_style(nid)
                                .is_some_and(|raw| parse_inline_style(raw).iter().any(|(k, _)| k == &kebab));
                            if has_inline || is_known_css_style_prop(&kebab) {
                                let v = get_inline_style_prop(self.dom, nid, &name);
                                Ok(ctx.alloc_string(&v))
                            } else {
                                Ok(Value::UNDEFINED)
                            }
                        }
                    }
                }
            }
            HandleKind::ComputedStyle(sid) => {
                let Some(nid) = self.state.nodes.resolve(sid) else {
                    return Ok(Value::UNDEFINED);
                };
                match name.as_str() {
                    "getPropertyValue"
                    | "getPropertyPriority"
                    | "item"
                    | "setProperty"
                    | "removeProperty"
                    | "toString" => {
                        let atom = ctx.intern(&name);
                        let nid = ctx.heap.alloc_native_fn(atom, handle.0);
                        Ok(Value::from_native_fn(nid))
                    }
                    "cssText" => Ok(ctx.alloc_string("")),
                    "length" => Ok(Value::from_i32(0)),
                    "parentRule" => Ok(Value::NULL),
                    _ => {
                        if let Some(proto_val) = self.lookup_proto_chain(
                            &[self.state.css_style_decl_proto],
                            &name,
                            ctx,
                        ) {
                            return Ok(proto_val);
                        }
                        let v = self.resolve_computed_prop(sid, nid, &name);
                        Ok(ctx.alloc_string(&v))
                    }
                }
            }
            HandleKind::Dataset(sid) => {
                let Some(nid) = self.state.nodes.resolve(sid) else {
                    return Ok(Value::UNDEFINED);
                };
                let attr_name = format!("data-{}", camel_to_kebab(&name));
                Ok(self
                    .dom
                    .attr(nid, &attr_name)
                    .map(|v| ctx.alloc_string(v))
                    .unwrap_or(Value::UNDEFINED))
            }
            HandleKind::Event(eid) => {
                let Some(ev) = self.state.events.get(eid as usize) else {
                    return Ok(Value::UNDEFINED);
                };
                match name.as_str() {
                    "type" => {
                        let t = ev.event_type.clone();
                        Ok(ctx.alloc_string(&t))
                    }
                    "target" => Ok(Value::from_host(ev.target)),
                    "currentTarget" => Ok(ev
                        .current_target
                        .map(Value::from_host)
                        .unwrap_or(Value::NULL)),
                    "key" => {
                        let k = ev.key.clone();
                        Ok(ctx.alloc_string(&k))
                    }
                    "keyCode" | "which" => Ok(Value::from_i32(ev.key_code as i32)),
                    "bubbles" => Ok(Value::from_bool(ev.bubbles)),
                    "cancelable" => Ok(Value::from_bool(ev.cancelable)),
                    "defaultPrevented" => Ok(Value::from_bool(ev.default_prevented)),
                    "cancelBubble" => Ok(Value::from_bool(ev.propagation_stopped)),
                    "returnValue" => Ok(Value::from_bool(!ev.default_prevented)),
                    "_propagationStopped" => Ok(Value::from_bool(ev.propagation_stopped)),
                    "_immediatePropagationStopped" => {
                        Ok(Value::from_bool(ev.immediate_propagation_stopped))
                    }
                    "_dispatching" => Ok(Value::from_bool(ev.dispatching)),
                    "preventDefault" | "stopPropagation" | "stopImmediatePropagation" => {
                        let atom = ctx.intern(&name);
                        let nid = ctx.heap.alloc_native_fn(atom, handle.0);
                        Ok(Value::from_native_fn(nid))
                    }
                    _ => Ok(Value::UNDEFINED),
                }
            }
            HandleKind::MediaQueryList(mq_id) => {
                let Some(mq) = self.state.media_queries.get(mq_id as usize) else {
                    return Ok(Value::UNDEFINED);
                };
                match name.as_str() {
                    "matches" => Ok(Value::from_bool(mq.matches)),
                    "media" => {
                        let m = mq.media.clone();
                        Ok(ctx.alloc_string(&m))
                    }
                    "onchange" => {
                        let h = HandleKind::MediaQueryList(mq_id).to_handle();
                        Ok(self
                            .state
                            .on_handlers
                            .get(&(h, "change".to_string()))
                            .copied()
                            .unwrap_or(Value::NULL))
                    }
                    "addListener"
                    | "removeListener"
                    | "addEventListener"
                    | "removeEventListener" => {
                        let atom = ctx.intern(&name);
                        let h = HandleKind::MediaQueryList(mq_id).to_handle();
                        let nid = ctx.heap.alloc_native_fn(atom, h.0);
                        Ok(Value::from_native_fn(nid))
                    }
                    _ => {
                        if let Some(v) = self.lookup_proto_chain(
                            &[self.state.event_target_proto],
                            &name,
                            ctx,
                        ) {
                            return Ok(v);
                        }
                        Ok(Value::UNDEFINED)
                    }
                }
            }
            HandleKind::Navigator => match name.as_str() {
                "userAgent" => Ok(ctx.alloc_string("pbrowser/0.1")),
                "language" => Ok(ctx.alloc_string("en-US")),
                "languages" => {
                    let arr = vec![ctx.alloc_string("en-US"), ctx.alloc_string("en")];
                    Ok(Value::from_array(ctx.heap.alloc_array(arr)))
                }
                "platform" => Ok(ctx.alloc_string("Linux x86_64")),
                "cookieEnabled" | "onLine" => Ok(Value::TRUE),
                "hardwareConcurrency" => Ok(Value::from_i32(4)),
                "maxTouchPoints" => Ok(Value::from_i32(0)),
                "vendor" => Ok(ctx.alloc_string("")),
                "javaEnabled" => {
                    let atom = ctx.intern("javaEnabled");
                    let nid = ctx.heap.alloc_native_fn(atom, handle.0);
                    Ok(Value::from_native_fn(nid))
                }
                _ => Ok(Value::UNDEFINED),
            },
            HandleKind::History => match name.as_str() {
                "length" => Ok(Value::from_i32(1)),
                "state" => Ok(Value::NULL),
                _ => Ok(Value::UNDEFINED),
            },
            HandleKind::CustomElements => match name.as_str() {
                "define" | "get" | "whenDefined" => {
                    let atom = ctx.intern(&name);
                    let nid = ctx.heap.alloc_native_fn(atom, CUSTOM_ELEMENTS_HANDLE.0);
                    Ok(Value::from_native_fn(nid))
                }
                _ => Ok(Value::UNDEFINED),
            },
            HandleKind::NamedNodeMap(sid) => {
                let Some(nid) = self.state.nodes.resolve(sid) else {
                    return Ok(Value::UNDEFINED);
                };
                match name.as_str() {
                    "length" => Ok(Value::from_i32(self.dom.attrs(nid).len() as i32)),
                    "item"
                    | "getNamedItem"
                    | "setNamedItem"
                    | "removeNamedItem"
                    | "getNamedItemNS"
                    | "setNamedItemNS"
                    | "removeNamedItemNS" => {
                        let atom = ctx.intern(&name);
                        let nid = ctx.heap.alloc_native_fn(atom, handle.0);
                        Ok(Value::from_native_fn(nid))
                    }
                    _ => {
                        if let Some(idx) = parse_canonical_index(&name) {
                            if let Some((attr_name, _)) = self.dom.attr_at(nid, idx) {
                                let lower = attr_name.to_ascii_lowercase();
                                Ok(Value::from_host(self.intern_attr_handle(sid, &lower)))
                            } else {
                                Ok(Value::UNDEFINED)
                            }
                        } else if self.dom.attr(nid, &name).is_some() {
                            let lower = name.to_ascii_lowercase();
                            Ok(Value::from_host(self.intern_attr_handle(sid, &lower)))
                        } else {
                            Ok(Value::UNDEFINED)
                        }
                    }
                }
            }
            HandleKind::Attr(aid) => {
                let Some(attr_data) = self.state.attr_handles.get(aid as usize).cloned() else {
                    return Ok(Value::UNDEFINED);
                };
                match name.as_str() {
                    "nodeType" => Ok(Value::from_i32(2)),
                    "specified" => Ok(Value::TRUE),
                    "name" | "nodeName" | "localName" => Ok(ctx.alloc_string(&attr_data.name)),
                    "value" | "nodeValue" | "textContent" => {
                        let val = if let Some(osid) = attr_data.owner_sid
                            && let Some(nid) = self.state.nodes.resolve(osid)
                        {
                            self.dom
                                .attr(nid, &attr_data.name)
                                .unwrap_or(&attr_data.detached_value)
                                .to_string()
                        } else {
                            attr_data.detached_value
                        };
                        Ok(ctx.alloc_string(&val))
                    }
                    "ownerElement" => {
                        if let Some(osid) = attr_data.owner_sid
                            && self.state.nodes.resolve(osid).is_some()
                        {
                            Ok(Value::from_host(HandleKind::Node(osid).to_handle()))
                        } else {
                            Ok(Value::NULL)
                        }
                    }
                    "ownerDocument" => Ok(Value::from_host(DOCUMENT_HANDLE)),
                    "namespaceURI" | "prefix" => Ok(Value::NULL),
                    _ => Ok(Value::UNDEFINED),
                }
            }
        }
    }

    fn set_property(
        &mut self,
        handle: HostHandle,
        key: AtomId,
        value: Value,
        ctx: &mut HostContext<'_>,
    ) -> Result<(), JsError> {
        if !self.state.doc_write_buf.is_empty() {
            self.flush_document_writes();
        }
        let name = ctx.atom_str(key).to_string();
        let Some(kind) = HandleKind::from_handle(handle) else {
            return Ok(());
        };
        match kind {
            HandleKind::Node(sid) => self.set_node_property(sid, &name, value, ctx),
            HandleKind::Window => {
                if let Some(ev) = name.strip_prefix("on") {
                    if value.is_nullish() {
                        self.state.on_handlers.remove(&(WINDOW_HANDLE, ev.to_string()));
                    } else {
                        self.state.on_handlers.insert((WINDOW_HANDLE, ev.to_string()), value);
                    }
                } else {
                    self.state.window_props.insert(name, value);
                }
                Ok(())
            }
            HandleKind::Document => {
                if name == "cookie" {
                    let raw = self.value_to_string(value, ctx);
                    let now_epoch = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    if let Some(parsed) = parse_js_cookie(
                        &raw,
                        &self.state.location.pathname,
                        &self.state.location.hostname,
                        now_epoch,
                    ) {
                        self.state.written_cookies.push(raw.clone());
                        if let Some(client) = &self.state.net_client {
                            client.set_cookie_from_js(&self.state.location.href, &raw);
                        }
                        self.state
                            .cookies
                            .retain(|c| !(c.name == parsed.name && c.path == parsed.path));
                        if !parsed.expired {
                            self.state.cookies.push(CookieRecord {
                                name: parsed.name,
                                value: parsed.value,
                                path: parsed.path,
                            });
                        }
                    }
                } else {
                    self.state.doc_props.insert(name, value);
                }
                Ok(())
            }
            HandleKind::Location => {
                let s = self.value_to_string(value, ctx);
                match name.as_str() {
                    "hash" => self.state.location.set_hash(&s),
                    "href" => {
                        self.state.location = LocationState::from_url(&s);
                        if !s.is_empty() {
                            self.state.pending_navigation = Some(s);
                        }
                    }
                    _ => {}
                }
                Ok(())
            }
            HandleKind::ClassList(sid) => {
                let Some(nid) = self.state.nodes.resolve(sid) else {
                    return Ok(());
                };
                if name == "value" {
                    let s = if value.is_nullish() {
                        String::new()
                    } else {
                        self.value_to_string(value, ctx)
                    };
                    if s.is_empty() {
                        self.remove_dom_attr(sid, nid, "class");
                    } else {
                        self.set_dom_attr_tracked(sid, nid, "class", &s);
                    }
                }
                Ok(())
            }
            HandleKind::Style(sid) => {
                let Some(nid) = self.state.nodes.resolve(sid) else {
                    return Ok(());
                };
                let s = if value.is_nullish() {
                    String::new()
                } else {
                    self.value_to_string(value, ctx)
                };
                if name == "cssText" {
                    if s.is_empty() {
                        self.remove_dom_attr(sid, nid, "style");
                    } else {
                        self.set_dom_attr_tracked(sid, nid, "style", &s);
                    }
                } else {
                    self.set_inline_style_prop_tracked(sid, nid, &name, &s);
                }
                Ok(())
            }
            HandleKind::ComputedStyle(_) => Ok(()),
            HandleKind::Dataset(sid) => {
                let Some(nid) = self.state.nodes.resolve(sid) else {
                    return Ok(());
                };
                if name
                    .as_bytes()
                    .windows(2)
                    .any(|w| w[0] == b'-' && w[1].is_ascii_lowercase())
                {
                    return Err(JsError::HostError(
                        "SyntaxError: dataset property name cannot contain '-' followed by lowercase ASCII letter"
                            .to_string(),
                    ));
                }
                let attr_name = format!("data-{}", camel_to_kebab(&name));
                let s = self.value_to_string(value, ctx);
                self.set_dom_attr_tracked(sid, nid, &attr_name, &s);
                Ok(())
            }
            HandleKind::LocalStorage | HandleKind::SessionStorage => {
                let is_session = matches!(kind, HandleKind::SessionStorage);
                let s = self.value_to_string(value, ctx);
                let (map, order) = self.storage_parts_mut(is_session);
                if !map.contains_key(&name) {
                    order.push(name.clone());
                }
                map.insert(name, s);
                Ok(())
            }
            HandleKind::Attr(aid) => {
                if name == "value" || name == "nodeValue" || name == "textContent" {
                    let s = if value.is_nullish() {
                        String::new()
                    } else {
                        self.value_to_string(value, ctx)
                    };
                    if let Some(attr_data) = self.state.attr_handles.get_mut(aid as usize) {
                        let owner_sid = attr_data.owner_sid;
                        let attr_name = attr_data.name.clone();
                        if let Some(osid) = owner_sid
                            && let Some(nid) = self.state.nodes.resolve(osid)
                        {
                            self.set_dom_attr_tracked(osid, nid, &attr_name, &s);
                        } else {
                            attr_data.detached_value = s;
                        }
                    }
                }
                Ok(())
            }
            HandleKind::Event(eid) => {
                let is_truthy = self.is_truthy(value, ctx);
                let host_opt = value.as_host();
                if let Some(ev) = self.state.events.get_mut(eid as usize) {
                    if name == "cancelBubble" && is_truthy {
                        ev.propagation_stopped = true;
                    } else if name == "returnValue" && !is_truthy && ev.cancelable {
                        ev.default_prevented = true;
                    } else if name == "_dispatching" {
                        ev.dispatching = is_truthy;
                    } else if name == "_propagationStopped" {
                        ev.propagation_stopped = is_truthy;
                    } else if name == "_immediatePropagationStopped" {
                        ev.immediate_propagation_stopped = is_truthy;
                        if is_truthy {
                            ev.propagation_stopped = true;
                        }
                    } else if name == "target"
                        && let Some(h) = host_opt
                    {
                        ev.target = h;
                    } else if name == "currentTarget" {
                        ev.current_target = if value.is_nullish() { None } else { host_opt };
                    }
                }
                Ok(())
            }
            HandleKind::MediaQueryList(mq_id) => {
                let h = HandleKind::MediaQueryList(mq_id).to_handle();
                if name == "onchange" {
                    if value.is_nullish() {
                        self.state.on_handlers.remove(&(h, "change".to_string()));
                    } else {
                        self.state.on_handlers.insert((h, "change".to_string()), value);
                    }
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn call_method(
        &mut self,
        handle: HostHandle,
        method: AtomId,
        args: &[Value],
        ctx: &mut HostContext<'_>,
    ) -> Result<Value, JsError> {
        let name = ctx.atom_str(method).to_string();
        // Pending `document.write` output must be in the tree before any other DOM access.
        if !self.state.doc_write_buf.is_empty() && name != "write" && name != "writeln" {
            self.flush_document_writes();
        }
        let Some(kind) = HandleKind::from_handle(handle) else {
            return Err(JsError::TypeError(format!("unknown host has no method '{name}'")));
        };
        match kind {
            HandleKind::Node(sid) => self.call_node_method(sid, &name, args, ctx),
            HandleKind::Document => match name.as_str() {
                "getElementById" => {
                    let id = args
                        .first()
                        .map(|&v| self.value_to_string(v, ctx))
                        .unwrap_or_default();
                    let found = find_element_by_id(self.dom, NodeId::ROOT, &id);
                    Ok(self.node_handle_opt(found))
                }
                "querySelector" => {
                    let sel = args
                        .first()
                        .map(|&v| self.value_to_string(v, ctx))
                        .unwrap_or_default();
                    let found = css::query_selector(self.dom, NodeId::ROOT, &sel);
                    Ok(self.node_handle_opt(found))
                }
                "querySelectorAll" => {
                    let sel = args
                        .first()
                        .map(|&v| self.value_to_string(v, ctx))
                        .unwrap_or_default();
                    let found = css::query_selector_all(self.dom, NodeId::ROOT, &sel);
                    Ok(self.alloc_node_array(&found, ctx))
                }
                "createElement" => {
                    let tag = args
                        .first()
                        .map(|&v| self.value_to_string(v, ctx))
                        .unwrap_or_else(|| "div".to_string());
                    let nid = self.dom.create_element(&tag, &[]);
                    Ok(Value::from_host(self.state.nodes.handle_for(nid)))
                }
                "createElementNS" => {
                    let tag = args
                        .get(1)
                        .map(|&v| self.value_to_string(v, ctx))
                        .unwrap_or_else(|| "div".to_string());
                    let nid = self.dom.create_element(&tag, &[]);
                    Ok(Value::from_host(self.state.nodes.handle_for(nid)))
                }
                "createTextNode" | "createComment" => {
                    let txt = args
                        .first()
                        .map(|&v| self.value_to_string(v, ctx))
                        .unwrap_or_default();
                    let nid = self.dom.create_text(&txt);
                    Ok(Value::from_host(self.state.nodes.handle_for(nid)))
                }
                "createDocumentFragment" => {
                    let nid = self.dom.create_element("fragment", &[]);
                    Ok(Value::from_host(self.state.nodes.handle_for(nid)))
                }
                "createRange" => {
                    let obj = ctx.heap.alloc_object_with_proto(self.state.range_proto);
                    for (k, v) in [
                        ("startContainer", Value::NULL),
                        ("startOffset", Value::from_i32(0)),
                        ("endContainer", Value::NULL),
                        ("endOffset", Value::from_i32(0)),
                        ("collapsed", Value::TRUE),
                        ("commonAncestorContainer", Value::NULL),
                    ] {
                        let atom = ctx.intern(k);
                        ctx.heap.set_object_prop(obj, atom, v, ctx.shapes);
                    }
                    Ok(Value::from_object(obj))
                }
                "getElementsByTagName" => {
                    let tag = args
                        .first()
                        .map(|&v| self.value_to_string(v, ctx))
                        .unwrap_or_default();
                    let mut out = Vec::new();
                    for desc in self.dom.descendants(NodeId::ROOT) {
                        if self.dom.kind(desc) == NodeKind::Element
                            && (tag == "*" || self.dom.tag_name(desc).eq_ignore_ascii_case(&tag))
                        {
                            out.push(desc);
                        }
                    }
                    Ok(self.alloc_node_array(&out, ctx))
                }
                "getElementsByClassName" => {
                    let cls = args
                        .first()
                        .map(|&v| self.value_to_string(v, ctx))
                        .unwrap_or_default();
                    let wanted: Vec<&str> = cls.split_ascii_whitespace().collect();
                    let mut out = Vec::new();
                    if !wanted.is_empty() {
                        for desc in self.dom.descendants(NodeId::ROOT) {
                            if self.dom.kind(desc) == NodeKind::Element
                                && let Some(c) = self.dom.attr_class(desc)
                                && wanted.iter().all(|w| c.split_ascii_whitespace().any(|t| t == *w))
                            {
                                out.push(desc);
                            }
                        }
                    }
                    Ok(self.alloc_node_array(&out, ctx))
                }
                "addEventListener" => {
                    self.add_listener(DOCUMENT_HANDLE, args, ctx);
                    Ok(Value::UNDEFINED)
                }
                "write" | "writeln" => {
                    if self.state.doc_write_open {
                        for &a in args {
                            let piece = self.value_to_string(a, ctx);
                            self.state.doc_write_buf.push_str(&piece);
                        }
                        if name == "writeln" {
                            self.state.doc_write_buf.push('\n');
                        }
                    }
                    Ok(Value::UNDEFINED)
                }
                "removeEventListener" => {
                    self.remove_listener(DOCUMENT_HANDLE, args, ctx);
                    Ok(Value::UNDEFINED)
                }
                "dispatchEvent" => Err(JsError::TypeError(
                    "Document.dispatchEvent delegates to prototype".into(),
                )),
                "contains" => {
                    let Some(other_h) = args.first().and_then(|v| v.as_host()) else {
                        return Ok(Value::FALSE);
                    };
                    let Some(HandleKind::Node(other_sid)) = HandleKind::from_handle(other_h) else {
                        return Ok(Value::FALSE);
                    };
                    let Some(other_nid) = self.state.nodes.resolve(other_sid) else {
                        return Ok(Value::FALSE);
                    };
                    let mut cur = other_nid;
                    while cur.is_some() {
                        if cur == NodeId::ROOT {
                            return Ok(Value::TRUE);
                        }
                        cur = NodeId(self.dom.parent[cur.index()]);
                    }
                    Ok(Value::FALSE)
                }
                _ => Err(JsError::TypeError(format!("document has no method '{name}'"))),
            },
            HandleKind::Window => match name.as_str() {
                "addEventListener" => {
                    self.add_listener(WINDOW_HANDLE, args, ctx);
                    Ok(Value::UNDEFINED)
                }
                "removeEventListener" => {
                    self.remove_listener(WINDOW_HANDLE, args, ctx);
                    Ok(Value::UNDEFINED)
                }
                "dispatchEvent" => Err(JsError::TypeError(
                    "Window.dispatchEvent delegates to prototype".into(),
                )),
                "matchMedia" => {
                    let q = args
                        .first()
                        .map(|&v| self.value_to_string(v, ctx))
                        .unwrap_or_default();
                    let matches = eval_match_media(&q, self.state.viewport_w, self.state.viewport_h);
                    let id = self.state.media_queries.len() as u32;
                    self.state.media_queries.push(MediaQueryData { media: q, matches });
                    Ok(Value::from_host(HandleKind::MediaQueryList(id).to_handle()))
                }
                "setTimeout" | "setInterval" | "requestAnimationFrame" => {
                    let id = self.state.next_timer_id;
                    self.state.next_timer_id = self.state.next_timer_id.wrapping_add(1).max(1);
                    if let Some(&cb) = args.first()
                        && cb.is_callable()
                    {
                        self.state.pending_timers.push((id, cb));
                    }
                    Ok(Value::from_i32(id as i32))
                }
                "clearTimeout" | "clearInterval" | "cancelAnimationFrame" => {
                    if let Some(id) = args.first().and_then(|v| v.as_i32())
                        && id > 0
                    {
                        let target_id = id as u32;
                        self.state.pending_timers.retain(|(tid, _)| *tid != target_id);
                    }
                    Ok(Value::UNDEFINED)
                }
                "scrollTo" | "alert" => Ok(Value::UNDEFINED),
                "getComputedStyle" => {
                    if let Some(h) = args.first().and_then(|v| v.as_host())
                        && let Some(HandleKind::Node(sid)) = HandleKind::from_handle(h)
                        && let Some(nid) = self.state.nodes.resolve(sid)
                    {
                        if self.dom.kind(nid) != NodeKind::Element {
                            return Err(JsError::TypeError(
                                "Failed to execute 'getComputedStyle': parameter 1 is not of type 'Element'."
                                    .to_string(),
                            ));
                        }
                        return Ok(Value::from_host(HandleKind::ComputedStyle(sid).to_handle()));
                    }
                    let obj = ctx.heap.alloc_object_with_proto(self.state.css_style_decl_proto);
                    let css_text_atom = ctx.intern("cssText");
                    let len_atom = ctx.intern("length");
                    let parent_atom = ctx.intern("parentRule");
                    let empty = ctx.alloc_string("");
                    ctx.heap.set_object_prop(obj, css_text_atom, empty, ctx.shapes);
                    ctx.heap.set_object_prop(obj, len_atom, Value::from_i32(0), ctx.shapes);
                    ctx.heap.set_object_prop(obj, parent_atom, Value::NULL, ctx.shapes);
                    Ok(Value::from_object(obj))
                }
                _ => {
                    if let Some(&cb) = self.state.window_props.get(&name)
                        && cb.is_callable()
                    {
                        return Err(JsError::TypeError(format!("window.{name} must be called via function value")));
                    }
                    Err(JsError::TypeError(format!("window has no method '{name}'")))
                }
            },
            HandleKind::LocalStorage | HandleKind::SessionStorage => {
                let is_session = matches!(kind, HandleKind::SessionStorage);
                match name.as_str() {
                    "getItem" => {
                        let k = args
                            .first()
                            .map(|&v| self.value_to_string(v, ctx))
                            .unwrap_or_default();
                        let (map, _) = self.storage_parts(is_session);
                        Ok(map
                            .get(&k)
                            .map(|v| ctx.alloc_string(v))
                            .unwrap_or(Value::NULL))
                    }
                    "setItem" => {
                        if let (Some(&kv), Some(&vv)) = (args.first(), args.get(1)) {
                            let k = self.value_to_string(kv, ctx);
                            let v = self.value_to_string(vv, ctx);
                            let (map, order) = self.storage_parts_mut(is_session);
                            if !map.contains_key(&k) {
                                order.push(k.clone());
                            }
                            map.insert(k, v);
                        }
                        Ok(Value::UNDEFINED)
                    }
                    "removeItem" => {
                        if let Some(&kv) = args.first() {
                            let k = self.value_to_string(kv, ctx);
                            let (map, order) = self.storage_parts_mut(is_session);
                            map.remove(&k);
                            order.retain(|x| x != &k);
                        }
                        Ok(Value::UNDEFINED)
                    }
                    "clear" => {
                        let (map, order) = self.storage_parts_mut(is_session);
                        map.clear();
                        order.clear();
                        Ok(Value::UNDEFINED)
                    }
                    "key" => {
                        let idx = args.first().and_then(|&v| self.parse_index_arg(v, ctx));
                        let (_, order) = self.storage_parts(is_session);
                        if let Some(i) = idx
                            && let Some(k) = order.get(i)
                        {
                            Ok(ctx.alloc_string(k))
                        } else {
                            Ok(Value::NULL)
                        }
                    }
                    _ => Err(JsError::TypeError(format!(
                        "Storage has no method '{name}'"
                    ))),
                }
            }
            HandleKind::Location => match name.as_str() {
                "assign" | "replace" => {
                    if let Some(&u) = args.first() {
                        let s = self.value_to_string(u, ctx);
                        self.state.location = LocationState::from_url(&s);
                        if !s.is_empty() {
                            self.state.pending_navigation = Some(s);
                        }
                    }
                    Ok(Value::UNDEFINED)
                }
                "reload" => Ok(Value::UNDEFINED),
                "toString" => {
                    let href = self.state.location.href.clone();
                    Ok(ctx.alloc_string(&href))
                }
                _ => Err(JsError::TypeError(format!(
                    "Location has no method '{name}'"
                ))),
            },
            HandleKind::ClassList(sid) => {
                let Some(nid) = self.state.nodes.resolve(sid) else {
                    return Err(JsError::TypeError(format!(
                        "DOMTokenList has no method '{name}'"
                    )));
                };
                let current = self.dom.attr_class(nid).unwrap_or("").to_string();
                let mut tokens: Vec<String> = current
                    .split_ascii_whitespace()
                    .map(str::to_string)
                    .collect();
                match name.as_str() {
                    "item" => {
                        if let Some(idx) = args.first().and_then(|&v| self.parse_index_arg(v, ctx))
                            && let Some(tok) = tokens.get(idx)
                        {
                            return Ok(ctx.alloc_string(tok));
                        }
                        Ok(Value::NULL)
                    }
                    "contains" => {
                        let tok = args
                            .first()
                            .map(|&v| self.value_to_string(v, ctx))
                            .unwrap_or_default();
                        Ok(Value::from_bool(tokens.iter().any(|t| t == &tok)))
                    }
                    "add" => {
                        let mut to_add = Vec::with_capacity(args.len());
                        for &arg in args {
                            let tok = self.value_to_string(arg, ctx);
                            if tok.bytes().any(|b| b.is_ascii_whitespace()) {
                                return Err(JsError::HostError(
                                    "InvalidCharacterError: The token provided contains HTML space characters."
                                        .to_string(),
                                ));
                            }
                            to_add.push(tok);
                        }
                        let mut changed = false;
                        for tok in to_add {
                            if !tok.is_empty() && !tokens.iter().any(|t| t == &tok) {
                                tokens.push(tok);
                                changed = true;
                            }
                        }
                        if changed {
                            let joined = tokens.join(" ");
                            self.set_dom_attr_tracked(sid, nid, "class", &joined);
                        }
                        Ok(Value::UNDEFINED)
                    }
                    "remove" => {
                        let mut to_remove = Vec::with_capacity(args.len());
                        for &arg in args {
                            let tok = self.value_to_string(arg, ctx);
                            if tok.bytes().any(|b| b.is_ascii_whitespace()) {
                                return Err(JsError::HostError(
                                    "InvalidCharacterError: The token provided contains HTML space characters."
                                        .to_string(),
                                ));
                            }
                            to_remove.push(tok);
                        }
                        let mut changed = false;
                        for tok in to_remove {
                            if tok.is_empty() {
                                continue;
                            }
                            let before = tokens.len();
                            tokens.retain(|t| t != &tok);
                            if tokens.len() != before {
                                changed = true;
                            }
                        }
                        if changed {
                            if tokens.is_empty() {
                                self.remove_dom_attr(sid, nid, "class");
                            } else {
                                let joined = tokens.join(" ");
                                self.set_dom_attr_tracked(sid, nid, "class", &joined);
                            }
                        }
                        Ok(Value::UNDEFINED)
                    }
                    "toggle" => {
                        let tok = args
                            .first()
                            .map(|&v| self.value_to_string(v, ctx))
                            .unwrap_or_default();
                        if tok.is_empty() {
                            return Ok(Value::FALSE);
                        }
                        if tok.bytes().any(|b| b.is_ascii_whitespace()) {
                            return Err(JsError::HostError(
                                "InvalidCharacterError: The token provided contains HTML space characters."
                                    .to_string(),
                            ));
                        }
                        let present = tokens.iter().any(|t| t == &tok);
                        let force = args
                            .get(1)
                            .filter(|v| !v.is_undefined())
                            .map(|&v| self.is_truthy(v, ctx));
                        let want = force.unwrap_or(!present);
                        if want && !present {
                            tokens.push(tok);
                            let joined = tokens.join(" ");
                            self.set_dom_attr_tracked(sid, nid, "class", &joined);
                        } else if !want && present {
                            tokens.retain(|t| t != &tok);
                            if tokens.is_empty() {
                                self.remove_dom_attr(sid, nid, "class");
                            } else {
                                let joined = tokens.join(" ");
                                self.set_dom_attr_tracked(sid, nid, "class", &joined);
                            }
                        }
                        Ok(Value::from_bool(want))
                    }
                    "replace" => {
                        if let (Some(&old_v), Some(&new_v)) = (args.first(), args.get(1)) {
                            let old_s = self.value_to_string(old_v, ctx);
                            let new_s = self.value_to_string(new_v, ctx);
                            if old_s.bytes().any(|b| b.is_ascii_whitespace())
                                || new_s.bytes().any(|b| b.is_ascii_whitespace())
                            {
                                return Err(JsError::HostError(
                                    "InvalidCharacterError: The token provided contains HTML space characters."
                                        .to_string(),
                                ));
                            }
                            if old_s.is_empty() || new_s.is_empty() {
                                return Ok(Value::FALSE);
                            }
                            if let Some(pos) = tokens.iter().position(|t| t == &old_s) {
                                tokens[pos] = new_s;
                                let mut deduped: Vec<String> = Vec::with_capacity(tokens.len());
                                for t in tokens {
                                    if !deduped.iter().any(|d| d == &t) {
                                        deduped.push(t);
                                    }
                                }
                                let joined = deduped.join(" ");
                                self.set_dom_attr_tracked(sid, nid, "class", &joined);
                                return Ok(Value::TRUE);
                            }
                        }
                        Ok(Value::FALSE)
                    }
                    "toString" => Ok(ctx.alloc_string(&current)),
                    _ => Err(JsError::TypeError(format!(
                        "DOMTokenList has no method '{name}'"
                    ))),
                }
            }
            HandleKind::Style(sid) => {
                let Some(nid) = self.state.nodes.resolve(sid) else {
                    return Err(JsError::TypeError(format!(
                        "CSSStyleDeclaration has no method '{name}'"
                    )));
                };
                match name.as_str() {
                    "setProperty" => {
                        if let Some(&p) = args.first() {
                            let ps = self.value_to_string(p, ctx);
                            let v_arg = args.get(1).copied().unwrap_or(Value::UNDEFINED);
                            let mut vs = if v_arg.is_nullish() {
                                String::new()
                            } else {
                                self.value_to_string(v_arg, ctx)
                            };
                            if !vs.trim().is_empty()
                                && let Some(&prio) = args.get(2)
                                && !prio.is_nullish()
                                && self.value_to_string(prio, ctx).trim().eq_ignore_ascii_case("important")
                            {
                                vs = format!("{} !important", vs.trim());
                            }
                            self.set_inline_style_prop_tracked(sid, nid, &ps, &vs);
                        }
                        Ok(Value::UNDEFINED)
                    }
                    "getPropertyValue" => {
                        let ps = args
                            .first()
                            .map(|&v| self.value_to_string(v, ctx))
                            .unwrap_or_default();
                        let val = get_inline_style_prop(self.dom, nid, &ps);
                        Ok(ctx.alloc_string(&val))
                    }
                    "removeProperty" => {
                        let ps = args
                            .first()
                            .map(|&v| self.value_to_string(v, ctx))
                            .unwrap_or_default();
                        let old = get_inline_style_prop(self.dom, nid, &ps);
                        self.set_inline_style_prop_tracked(sid, nid, &ps, "");
                        Ok(ctx.alloc_string(&old))
                    }
                    "getPropertyPriority" => {
                        let ps = args
                            .first()
                            .map(|&v| self.value_to_string(v, ctx))
                            .unwrap_or_default();
                        let prio = get_inline_style_priority(self.dom, nid, &ps);
                        Ok(ctx.alloc_string(prio))
                    }
                    "item" => {
                        if let Some(idx) = args.first().and_then(|&v| self.parse_index_arg(v, ctx))
                            && let Some(raw) = self.dom.attr_style(nid)
                        {
                            let pairs = parse_inline_style(raw);
                            if let Some((k, _)) = pairs.get(idx) {
                                return Ok(ctx.alloc_string(k));
                            }
                        }
                        Ok(ctx.alloc_string(""))
                    }
                    "toString" => Ok(ctx.alloc_string("[object CSSStyleDeclaration]")),
                    _ => Err(JsError::TypeError(format!(
                        "CSSStyleDeclaration has no method '{name}'"
                    ))),
                }
            }
            HandleKind::ComputedStyle(sid) => {
                let Some(nid) = self.state.nodes.resolve(sid) else {
                    return Err(JsError::TypeError(format!(
                        "CSSStyleDeclaration has no method '{name}'"
                    )));
                };
                match name.as_str() {
                    "getPropertyValue" => {
                        let ps = args
                            .first()
                            .map(|&v| self.value_to_string(v, ctx))
                            .unwrap_or_default();
                        let val = self.resolve_computed_prop(sid, nid, &ps);
                        Ok(ctx.alloc_string(&val))
                    }
                    "getPropertyPriority" | "item" | "removeProperty" => Ok(ctx.alloc_string("")),
                    "setProperty" => Ok(Value::UNDEFINED),
                    "toString" => Ok(ctx.alloc_string("[object CSSStyleDeclaration]")),
                    _ => Err(JsError::TypeError(format!(
                        "CSSStyleDeclaration has no method '{name}'"
                    ))),
                }
            }
            HandleKind::Event(eid) => match name.as_str() {
                "preventDefault" => {
                    if let Some(ev) = self.state.events.get_mut(eid as usize) {
                        ev.default_prevented = true;
                    }
                    Ok(Value::UNDEFINED)
                }
                "stopPropagation" => {
                    if let Some(ev) = self.state.events.get_mut(eid as usize) {
                        ev.propagation_stopped = true;
                    }
                    Ok(Value::UNDEFINED)
                }
                "stopImmediatePropagation" => {
                    if let Some(ev) = self.state.events.get_mut(eid as usize) {
                        ev.propagation_stopped = true;
                        ev.immediate_propagation_stopped = true;
                    }
                    Ok(Value::UNDEFINED)
                }
                _ => Err(JsError::TypeError(format!("Event has no method '{name}'"))),
            },
            HandleKind::CustomElements => match name.as_str() {
                "define" => {
                    if let (Some(&tag_v), Some(&ctor)) = (args.first(), args.get(1)) {
                        let tag = self.value_to_string(tag_v, ctx).to_ascii_lowercase();
                        self.state.custom_elements.insert(tag.clone(), ctor);
                        self.state.pending_upgrades.push((tag, ctor));
                    }
                    Ok(Value::UNDEFINED)
                }
                "get" => {
                    let tag = args
                        .first()
                        .map(|&v| self.value_to_string(v, ctx))
                        .unwrap_or_default();
                    Ok(self
                        .state
                        .custom_elements
                        .get(&tag)
                        .copied()
                        .unwrap_or(Value::UNDEFINED))
                }
                _ => Err(JsError::TypeError(format!(
                    "CustomElementRegistry has no method '{name}'"
                ))),
            },
            HandleKind::MediaQueryList(mq_id) => {
                let h = HandleKind::MediaQueryList(mq_id).to_handle();
                match name.as_str() {
                    "addListener" => {
                        if let Some(&cb) = args.first().filter(|cb| cb.is_callable()) {
                            let list = self.state.listeners.entry(h).or_default();
                            if !list.iter().any(|e| e.event_type == "change" && e.callback == cb) {
                                list.push(EventListenerEntry {
                                    target: h,
                                    event_type: "change".to_string(),
                                    callback: cb,
                                    once: false,
                                    capture: false,
                                });
                            }
                        }
                        Ok(Value::UNDEFINED)
                    }
                    "removeListener" => {
                        if let Some(&cb) = args.first()
                            && let Some(list) = self.state.listeners.get_mut(&h)
                        {
                            list.retain(|entry| !(entry.event_type == "change" && entry.callback == cb));
                            if list.is_empty() {
                                self.state.listeners.remove(&h);
                            }
                        }
                        Ok(Value::UNDEFINED)
                    }
                    "addEventListener" => {
                        self.add_listener(h, args, ctx);
                        Ok(Value::UNDEFINED)
                    }
                    "removeEventListener" => {
                        self.remove_listener(h, args, ctx);
                        Ok(Value::UNDEFINED)
                    }
                    "dispatchEvent" => Err(JsError::TypeError(
                        "MediaQueryList.dispatchEvent delegates to prototype".into(),
                    )),
                    _ => Err(JsError::TypeError(format!(
                        "MediaQueryList has no method '{name}'"
                    ))),
                }
            }
            HandleKind::NamedNodeMap(sid) => {
                let Some(nid) = self.state.nodes.resolve(sid) else {
                    return Err(JsError::TypeError(format!(
                        "NamedNodeMap has no method '{name}'"
                    )));
                };
                match name.as_str() {
                    "item" => {
                        if let Some(idx) = args.first().and_then(|&v| self.parse_index_arg(v, ctx))
                            && let Some((attr_name, _)) = self.dom.attr_at(nid, idx)
                        {
                            let lower = attr_name.to_ascii_lowercase();
                            return Ok(Value::from_host(self.intern_attr_handle(sid, &lower)));
                        }
                        Ok(Value::NULL)
                    }
                    "getNamedItem" | "getNamedItemNS" => {
                        let name_arg = if name == "getNamedItemNS" {
                            args.get(1)
                        } else {
                            args.first()
                        };
                        if let Some(&v) = name_arg
                            && !v.is_nullish()
                        {
                            let attr_name = self.value_to_string(v, ctx).to_ascii_lowercase();
                            if self.dom.attr(nid, &attr_name).is_some() {
                                return Ok(Value::from_host(
                                    self.intern_attr_handle(sid, &attr_name),
                                ));
                            }
                        }
                        Ok(Value::NULL)
                    }
                    "setNamedItem" | "setNamedItemNS" => {
                        if let Some(h) = args.first().and_then(|v| v.as_host())
                            && let Some(HandleKind::Attr(aid)) = HandleKind::from_handle(h)
                            && let Some(attr_data) = self.state.attr_handles.get(aid as usize).cloned()
                        {
                            if attr_data.owner_sid == Some(sid) {
                                return Ok(Value::from_host(h));
                            }
                            if let Some(other_sid) = attr_data.owner_sid
                                && self.state.nodes.resolve(other_sid).is_some()
                            {
                                return Err(JsError::HostError(
                                    "InUseAttributeError: attribute is already in use by another element".to_string(),
                                ));
                            }
                            let attr_name = attr_data.name.to_ascii_lowercase();
                            let attr_val = attr_data.detached_value;
                            let prev_val = self.dom.attr(nid, &attr_name).map(str::to_string);
                            let replaced_handle = prev_val.map(|pv| {
                                self.detach_attr_handle(sid, &attr_name, &pv)
                                    .unwrap_or_else(|| {
                                        let new_aid = self.state.attr_handles.len() as u32;
                                        self.state.attr_handles.push(AttrHandleData {
                                            owner_sid: None,
                                            name: attr_name.clone(),
                                            detached_value: pv,
                                        });
                                        HandleKind::Attr(new_aid).to_handle()
                                    })
                            });
                            self.set_dom_attr_tracked(sid, nid, &attr_name, &attr_val);
                            if let Some(entry) = self.state.attr_handles.get_mut(aid as usize) {
                                entry.owner_sid = Some(sid);
                                entry.detached_value.clear();
                            }
                            self.state.attr_handle_index.insert((sid, attr_name), aid);
                            return Ok(replaced_handle.map(Value::from_host).unwrap_or(Value::NULL));
                        }
                        Ok(Value::NULL)
                    }
                    "removeNamedItem" | "removeNamedItemNS" => {
                        let name_arg = if name == "removeNamedItemNS" {
                            args.get(1)
                        } else {
                            args.first()
                        };
                        if let Some(&v) = name_arg
                            && !v.is_nullish()
                        {
                            let attr_name = self.value_to_string(v, ctx).to_ascii_lowercase();
                            if let Some(old_val) = self.dom.attr(nid, &attr_name).map(str::to_string) {
                                self.remove_dom_attr(sid, nid, &attr_name);
                                let detached = HandleKind::Attr(
                                    self.state
                                        .attr_handles
                                        .iter()
                                        .position(|a| a.owner_sid.is_none() && a.name == attr_name && a.detached_value == old_val)
                                        .unwrap_or_else(|| {
                                            let aid = self.state.attr_handles.len();
                                            self.state.attr_handles.push(AttrHandleData {
                                                owner_sid: None,
                                                name: attr_name,
                                                detached_value: old_val,
                                            });
                                            aid
                                        }) as u32,
                                )
                                .to_handle();
                                return Ok(Value::from_host(detached));
                            }
                            return Err(JsError::HostError(format!(
                                "NotFoundError: attribute '{attr_name}' not found"
                            )));
                        }
                        Err(JsError::HostError(
                            "NotFoundError: attribute not found".to_string(),
                        ))
                    }
                    _ => Err(JsError::TypeError(format!(
                        "NamedNodeMap has no method '{name}'"
                    ))),
                }
            }
            // Legacy `navigator.javaEnabled()` (analytics feature probes): no Java, ever.
            HandleKind::Navigator if name == "javaEnabled" => Ok(Value::FALSE),
            HandleKind::Attr(_)
            | HandleKind::History
            | HandleKind::Navigator
            | HandleKind::Dataset(_) => Err(JsError::TypeError(format!(
                "Host object has no method '{name}'"
            ))),
        }
    }

    fn delete_property(
        &mut self,
        ctx: &mut HostContext<'_>,
        handle: HostHandle,
        prop: AtomId,
    ) -> Result<bool, JsError> {
        let name = ctx.atom_str(prop).to_string();
        let Some(kind) = HandleKind::from_handle(handle) else {
            return Ok(true);
        };
        match kind {
            HandleKind::Dataset(sid) => {
                self.delete_dataset_prop(sid, &name);
                Ok(true)
            }
            HandleKind::LocalStorage | HandleKind::SessionStorage => {
                let is_session = matches!(kind, HandleKind::SessionStorage);
                let (map, order) = self.storage_parts_mut(is_session);
                map.remove(&name);
                order.retain(|x| x != &name);
                Ok(true)
            }
            HandleKind::Node(sid) => {
                if let Some(ev_name) = name.strip_prefix("on") {
                    let h = HandleKind::Node(sid).to_handle();
                    self.state.on_handlers.remove(&(h, ev_name.to_string()));
                } else {
                    self.state.node_props.remove(&(sid, name));
                }
                Ok(true)
            }
            HandleKind::Window => {
                if let Some(ev_name) = name.strip_prefix("on") {
                    self.state.on_handlers.remove(&(WINDOW_HANDLE, ev_name.to_string()));
                } else {
                    self.state.window_props.remove(&name);
                }
                Ok(true)
            }
            HandleKind::Document => {
                self.state.doc_props.remove(&name);
                Ok(true)
            }
            _ => Ok(true),
        }
    }

    fn own_keys(
        &mut self,
        ctx: &mut HostContext<'_>,
        handle: HostHandle,
    ) -> Result<Vec<AtomId>, JsError> {
        let Some(kind) = HandleKind::from_handle(handle) else {
            return Ok(Vec::new());
        };
        match kind {
            HandleKind::Dataset(sid) => Ok(self
                .dataset_keys(sid)
                .into_iter()
                .map(|k| ctx.intern(&k))
                .collect()),
            HandleKind::NamedNodeMap(sid) => {
                let Some(nid) = self.state.nodes.resolve(sid) else {
                    return Ok(Vec::new());
                };
                let len = self.dom.attrs(nid).len();
                Ok((0..len).map(|i| ctx.intern(&i.to_string())).collect())
            }
            HandleKind::ClassList(sid) => {
                let Some(nid) = self.state.nodes.resolve(sid) else {
                    return Ok(Vec::new());
                };
                let len = self
                    .dom
                    .attr_class(nid)
                    .unwrap_or("")
                    .split_ascii_whitespace()
                    .count();
                Ok((0..len).map(|i| ctx.intern(&i.to_string())).collect())
            }
            HandleKind::Style(sid) => {
                let Some(nid) = self.state.nodes.resolve(sid) else {
                    return Ok(Vec::new());
                };
                let keys: Vec<String> = self
                    .dom
                    .attr_style(nid)
                    .map(parse_inline_style)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(k, _)| k)
                    .collect();
                Ok(keys.into_iter().map(|k| ctx.intern(&k)).collect())
            }
            HandleKind::LocalStorage | HandleKind::SessionStorage => {
                let is_session = matches!(kind, HandleKind::SessionStorage);
                let order = self.storage_parts(is_session).1.clone();
                Ok(order.into_iter().map(|k| ctx.intern(&k)).collect())
            }
            HandleKind::Node(sid) => {
                let keys: Vec<String> = self
                    .state
                    .node_props
                    .keys()
                    .filter(|(s, _)| *s == sid)
                    .map(|(_, k)| k.clone())
                    .collect();
                Ok(keys.into_iter().map(|k| ctx.intern(&k)).collect())
            }
            _ => Ok(Vec::new()),
        }
    }

    fn console_log(&mut self, text: &str) {
        self.state.logs.push(text.to_string());
    }
}

fn complex_selector_matches(dom: &DomArena, node: NodeId, sel: &css::ComplexSelector) -> bool {
    if sel.parts.is_empty() || dom.kind(node) != NodeKind::Element {
        return false;
    }
    let last_idx = sel.parts.len() - 1;
    if !compound_matches(dom, node, &sel.parts[last_idx]) {
        return false;
    }
    match_parts_rev(dom, node, &sel.parts[..last_idx], &sel.combinators)
}

fn match_parts_rev(
    dom: &DomArena,
    node: NodeId,
    parts: &[css::CompoundSelector],
    combinators: &[css::Combinator],
) -> bool {
    if parts.is_empty() {
        return true;
    }
    let idx = parts.len() - 1;
    let comb = combinators[idx];
    let target = &parts[idx];
    match comb {
        css::Combinator::Child => {
            let Some(p) = dom.parent(node) else {
                return false;
            };
            dom.kind(p) == NodeKind::Element
                && compound_matches(dom, p, target)
                && match_parts_rev(dom, p, &parts[..idx], &combinators[..idx])
        }
        css::Combinator::Descendant => {
            let mut cur = dom.parent(node);
            while let Some(anc) = cur {
                if dom.kind(anc) == NodeKind::Element
                    && compound_matches(dom, anc, target)
                    && match_parts_rev(dom, anc, &parts[..idx], &combinators[..idx])
                {
                    return true;
                }
                cur = dom.parent(anc);
            }
            false
        }
        css::Combinator::AdjacentSibling => {
            let Some(prev) = dom.prev_element_sibling(node) else {
                return false;
            };
            compound_matches(dom, prev, target)
                && match_parts_rev(dom, prev, &parts[..idx], &combinators[..idx])
        }
        css::Combinator::GeneralSibling => {
            let mut cur = dom.prev_element_sibling(node);
            while let Some(sib) = cur {
                if compound_matches(dom, sib, target)
                    && match_parts_rev(dom, sib, &parts[..idx], &combinators[..idx])
                {
                    return true;
                }
                cur = dom.prev_element_sibling(sib);
            }
            false
        }
    }
}

fn compound_matches(dom: &DomArena, node: NodeId, comp: &css::CompoundSelector) -> bool {
    if dom.kind(node) != NodeKind::Element || comp.pseudo_element.is_some() {
        return false;
    }
    if let Some(ref tag) = comp.tag
        && !dom.tag_name(node).eq_ignore_ascii_case(tag)
    {
        return false;
    }
    for id in &comp.ids {
        if dom.attr_id(node) != Some(id.as_str()) {
            return false;
        }
    }
    for cls in &comp.classes {
        if !dom.has_class(node, cls) {
            return false;
        }
    }
    for attr in &comp.attrs {
        let Some(val) = dom.attr(node, &attr.name) else {
            return false;
        };
        let eq = |a: &str, b: &str| {
            if attr.case_insensitive {
                a.eq_ignore_ascii_case(b)
            } else {
                a == b
            }
        };
        let ok = match &attr.op {
            css::AttrOp::Exists => true,
            css::AttrOp::Exact(target) => eq(val, target),
            css::AttrOp::Includes(target) => {
                !target.is_empty() && val.split_ascii_whitespace().any(|w| eq(w, target))
            }
            css::AttrOp::DashMatch(target) => {
                eq(val, target)
                    || (val.len() > target.len()
                        && eq(&val[..target.len()], target)
                        && val.as_bytes()[target.len()] == b'-')
            }
            css::AttrOp::Prefix(target) => {
                !target.is_empty() && val.len() >= target.len() && eq(&val[..target.len()], target)
            }
            css::AttrOp::Suffix(target) => {
                !target.is_empty()
                    && val.len() >= target.len()
                    && eq(&val[val.len() - target.len()..], target)
            }
            css::AttrOp::Substring(target) => {
                if target.is_empty() {
                    false
                } else if attr.case_insensitive {
                    val.to_ascii_lowercase().contains(&target.to_ascii_lowercase())
                } else {
                    val.contains(target.as_str())
                }
            }
        };
        if !ok {
            return false;
        }
    }
    for pseudo in &comp.pseudos {
        let ok = match pseudo {
            css::PseudoClass::Root => dom.parent(node) == Some(NodeId::ROOT),
            css::PseudoClass::FirstChild => dom.prev_element_sibling(node).is_none(),
            css::PseudoClass::Empty => dom.children(node).next().is_none(),
            css::PseudoClass::Not(inner) => !inner.iter().any(|s| complex_selector_matches(dom, node, s)),
            css::PseudoClass::Is(inner) | css::PseudoClass::Where(inner) => {
                inner.iter().any(|s| complex_selector_matches(dom, node, s))
            }
            _ => false,
        };
        if !ok {
            return false;
        }
    }
    true
}
