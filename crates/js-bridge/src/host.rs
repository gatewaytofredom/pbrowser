//! `pjs::HostEnv` implementation over `DomArena` using zero-wrapper `HostHandle`s.

use std::collections::HashMap;

use core_arena::{DomArena, NodeId, NodeKind};
use pjs::{AtomId, HostContext, HostEnv, HostHandle, JsError, Value};

use crate::handles::{
    CUSTOM_ELEMENTS_HANDLE, DOCUMENT_HANDLE, HISTORY_HANDLE, HandleKind, LOCAL_STORAGE_HANDLE,
    LOCATION_HANDLE, NAVIGATOR_HANDLE, NodeTable, WINDOW_HANDLE,
};
use crate::helpers::{
    LocationState, camel_to_kebab, collect_text_content, eval_match_media, find_element_by_id,
    find_first_tag, get_inline_style_prop, serialize_inner_html, serialize_outer_html,
    set_inline_style_prop,
};

#[derive(Clone, Debug)]
pub struct EventListenerEntry {
    pub target: HostHandle,
    pub event_type: String,
    pub callback: Value,
    pub once: bool,
}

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
    pub current_target: HostHandle,
    pub key: String,
    pub key_code: u32,
    pub default_prevented: bool,
    pub propagation_stopped: bool,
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
    pub viewport_w: f32,
    pub viewport_h: f32,
    pub layout_rects: Vec<[f32; 4]>,
    pub content_width: f32,
    pub content_height: f32,
    pub scroll_offsets: HashMap<u32, (f64, f64)>,
    pub location: LocationState,
    pub local_storage: HashMap<String, String>,
    pub local_storage_order: Vec<String>,
    pub custom_elements: HashMap<String, Value>,
    pub listeners: Vec<EventListenerEntry>,
    pub on_handlers: HashMap<(HostHandle, String), Value>,
    pub events: Vec<EventData>,
    pub pending_dispatches: Vec<PendingDispatch>,
    pub media_queries: Vec<MediaQueryData>,
    pub pending_timers: Vec<(u32, Value)>,
    pub next_timer_id: u32,
    pub cookies: Vec<(String, String)>,
    pub written_cookies: Vec<String>,
    pub pending_navigation: Option<String>,
    pub net_client: Option<net::NetClient>,
    pub current_script: Option<u32>,
    pub range_proto: Option<pjs::ObjectId>,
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
            viewport_w,
            viewport_h,
            layout_rects: Vec::new(),
            content_width: viewport_w,
            content_height: viewport_h,
            scroll_offsets: HashMap::new(),
            location: LocationState::from_url(url),
            local_storage: HashMap::new(),
            local_storage_order: Vec::new(),
            custom_elements: HashMap::new(),
            listeners: Vec::new(),
            on_handlers: HashMap::new(),
            events: Vec::new(),
            pending_dispatches: Vec::new(),
            media_queries: Vec::new(),
            pending_timers: Vec::new(),
            next_timer_id: 1,
            cookies: Vec::new(),
            written_cookies: Vec::new(),
            pending_navigation: None,
            net_client: None,
            current_script: None,
            range_proto: None,
            node_props: HashMap::new(),
            doc_props: HashMap::new(),
            window_props: HashMap::new(),
            pending_upgrades: Vec::new(),
            logs: Vec::new(),
            ready_state: "loading",
        }
    }
}

/// Borrowed bridge passed to `Vm::eval` and `Vm::call_value`.
pub struct DomHost<'a> {
    pub dom: &'a mut DomArena,
    pub state: &'a mut HostState,
}

impl<'a> DomHost<'a> {
    fn is_truthy(&self, v: Value, ctx: &HostContext<'_>) -> bool {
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

    fn value_to_string(&self, v: Value, ctx: &HostContext<'_>) -> String {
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

    fn add_listener(&mut self, target: HostHandle, args: &[Value], ctx: &mut HostContext<'_>) {
        let Some(&ev_val) = args.first() else { return };
        let Some(&cb) = args.get(1) else { return };
        if !cb.is_callable() {
            return;
        }
        let ev_type = self.value_to_string(ev_val, ctx);
        let once = if let Some(opt_obj) = args.get(2).and_then(|v| v.as_object()) {
            let once_atom = ctx.intern("once");
            ctx.heap
                .get_own_object_prop(opt_obj, once_atom, ctx.shapes)
                .is_some_and(|(v, _)| self.is_truthy(v, ctx))
        } else {
            false
        };
        if self.state.listeners.iter().any(|e| {
            e.target == target && e.event_type == ev_type && e.callback == cb
        }) {
            return;
        }
        self.state.listeners.push(EventListenerEntry {
            target,
            event_type: ev_type,
            callback: cb,
            once,
        });
    }

    fn remove_listener(&mut self, target: HostHandle, args: &[Value], ctx: &HostContext<'_>) {
        let Some(&ev_val) = args.first() else { return };
        let Some(&cb) = args.get(1) else { return };
        let ev_type = self.value_to_string(ev_val, ctx);
        self.state
            .listeners
            .retain(|e| !(e.target == target && e.event_type == ev_type && e.callback == cb));
    }

    fn dispatch_event_on_handle(
        &mut self,
        target: HostHandle,
        args: &[Value],
        ctx: &mut HostContext<'_>,
    ) -> Value {
        let Some(&ev_arg) = args.first() else {
            return Value::TRUE;
        };
        let (event_type, bubbles, default_prevented) = if let Some(oid) = ev_arg.as_object() {
            let type_atom = ctx.intern("type");
            let bubbles_atom = ctx.intern("bubbles");
            let dp_atom = ctx.intern("defaultPrevented");
            let target_atom = ctx.intern("target");
            let cur_target_atom = ctx.intern("currentTarget");
            ctx.heap
                .set_object_prop(oid, target_atom, Value::from_host(target), ctx.shapes);
            ctx.heap
                .set_object_prop(oid, cur_target_atom, Value::from_host(target), ctx.shapes);
            let ev_type = ctx
                .heap
                .get_own_object_prop(oid, type_atom, ctx.shapes)
                .map(|(v, _)| self.value_to_string(v, ctx))
                .unwrap_or_default();
            let bubbles = ctx
                .heap
                .get_own_object_prop(oid, bubbles_atom, ctx.shapes)
                .is_some_and(|(v, _)| self.is_truthy(v, ctx));
            let dp = ctx
                .heap
                .get_own_object_prop(oid, dp_atom, ctx.shapes)
                .is_some_and(|(v, _)| self.is_truthy(v, ctx));
            (ev_type, bubbles, dp)
        } else if let Some(ev_h) = ev_arg.as_host()
            && let Some(HandleKind::Event(eid)) = HandleKind::from_handle(ev_h)
            && let Some(ev_data) = self.state.events.get(eid as usize)
        {
            (ev_data.event_type.clone(), false, ev_data.default_prevented)
        } else {
            let ev_type = self.value_to_string(ev_arg, ctx);
            (ev_type, false, false)
        };

        if !event_type.is_empty() {
            self.state.pending_dispatches.push(PendingDispatch {
                target,
                event_type,
                event_val: ev_arg,
                bubbles,
            });
        }
        Value::from_bool(!default_prevented)
    }

    fn parse_css_px(raw: &str) -> Option<f32> {
        let s = raw.trim();
        let num_str = s.strip_suffix("px").unwrap_or(s).trim();
        num_str.parse::<f32>().ok().filter(|v| v.is_finite() && *v >= 0.0)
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
                    self.state.cookies = refreshed;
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
            "href" => Ok(ctx.alloc_string(self.dom.attr_href(nid).unwrap_or(""))),
            "src" => Ok(ctx.alloc_string(self.dom.attr_src(nid).unwrap_or(""))),
            "type" => Ok(ctx.alloc_string(self.dom.attr_type(nid).unwrap_or(""))),
            "name" => Ok(ctx.alloc_string(self.dom.attr_name(nid).unwrap_or(""))),
            "placeholder" => Ok(ctx.alloc_string(self.dom.attr_placeholder(nid).unwrap_or(""))),
            "title" | "alt" | "rel" | "target" | "action" | "method" | "role" => {
                let val = self.dom.attr(nid, key).unwrap_or("");
                Ok(ctx.alloc_string(val))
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
                let r = self.element_rect(nid);
                Ok(Value::from_number(r[2].round() as f64))
            }
            "clientHeight" | "offsetHeight" => {
                let r = self.element_rect(nid);
                Ok(Value::from_number(r[3].round() as f64))
            }
            "scrollWidth" => {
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
                let r = self.element_rect(nid);
                Ok(Value::from_number(r[0].round() as f64))
            }
            "offsetTop" => {
                let r = self.element_rect(nid);
                Ok(Value::from_number(r[1].round() as f64))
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
            | "getBoundingClientRect"
            | "focus"
            | "blur"
            | "click"
            | "select"
            | "setSelectionRange"
            | "addEventListener"
            | "removeEventListener"
            | "dispatchEvent" => {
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
                Ok(self
                    .state
                    .node_props
                    .get(&(stable_id, key.to_string()))
                    .copied()
                    .unwrap_or(Value::UNDEFINED))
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
                self.dom.set_attr(nid, "id", &s);
                self.state.dom_dirty = true;
            }
            "className" => {
                let s = self.value_to_string(value, ctx);
                if s.is_empty() {
                    self.dom.remove_attr(nid, "class");
                } else {
                    self.dom.set_attr(nid, "class", &s);
                }
                self.state.dom_dirty = true;
            }
            "textContent" | "innerText" => {
                let s = if value.is_nullish() {
                    String::new()
                } else {
                    self.value_to_string(value, ctx)
                };
                let nodes = &mut self.state.nodes;
                self.dom.set_text_remap(nid, &s, &mut |moves| nodes.apply_moves(moves));
                self.state.dom_dirty = true;
            }
            "innerHTML" => {
                let s = if value.is_nullish() {
                    String::new()
                } else {
                    self.value_to_string(value, ctx)
                };
                {
                    let nodes = &mut self.state.nodes;
                    self.dom.replace_children_remap(nid, &[], &mut |moves| nodes.apply_moves(moves));
                }
                if !s.is_empty() {
                    let frag = html::parse_html_fragment(&s);
                    let cur_nid = self.state.nodes.resolve(stable_id).unwrap_or(nid);
                    let nodes = &mut self.state.nodes;
                    self.dom.import_children_from_remap(
                        &frag.dom,
                        NodeId::ROOT,
                        cur_nid,
                        None,
                        &mut |moves| nodes.apply_moves(moves),
                    );
                }
                self.state.dom_dirty = true;
            }
            "value" => {
                let s = if value.is_nullish() {
                    String::new()
                } else {
                    self.value_to_string(value, ctx)
                };
                self.dom.set_attr(nid, "value", &s);
                self.state.dom_dirty = true;
            }
            "checked" => {
                if self.is_truthy(value, ctx) {
                    self.dom.set_attr(nid, "checked", "");
                } else {
                    self.dom.remove_attr(nid, "checked");
                }
                self.state.dom_dirty = true;
            }
            "disabled" => {
                if self.is_truthy(value, ctx) {
                    self.dom.set_attr(nid, "disabled", "");
                } else {
                    self.dom.remove_attr(nid, "disabled");
                }
                self.state.dom_dirty = true;
            }
            "hidden" => {
                if self.is_truthy(value, ctx) {
                    self.dom.set_attr(nid, "hidden", "");
                } else {
                    self.dom.remove_attr(nid, "hidden");
                }
                self.state.dom_dirty = true;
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
            | "role" => {
                let s = self.value_to_string(value, ctx);
                self.dom.set_attr(nid, key, &s);
                self.state.dom_dirty = true;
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
                    let s = self.value_to_string(value, ctx);
                    let nodes = &mut self.state.nodes;
                    self.dom.set_text_remap(nid, &s, &mut |moves| nodes.apply_moves(moves));
                    self.state.dom_dirty = true;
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
                    self.dom.set_attr(nid, &name, &val);
                    self.state.dom_dirty = true;
                }
                Ok(Value::UNDEFINED)
            }
            "removeAttribute" => {
                if self.dom.kind(nid) == NodeKind::Element
                    && let Some(&name_val) = args.first()
                {
                    let name = self.value_to_string(name_val, ctx);
                    if self.dom.remove_attr(nid, &name) {
                        self.state.dom_dirty = true;
                    }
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
                let force = args.get(1).map(|&v| self.is_truthy(v, ctx));
                let should_add = force.unwrap_or(!has);
                if should_add {
                    self.dom.set_attr(nid, &name, "");
                    self.state.dom_dirty = true;
                    Ok(Value::TRUE)
                } else {
                    if self.dom.remove_attr(nid, &name) {
                        self.state.dom_dirty = true;
                    }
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
                            let nodes = &mut self.state.nodes;
                            self.dom.import_children_from_remap(
                                &frag.dom,
                                NodeId::ROOT,
                                clone,
                                None,
                                &mut |moves| nodes.apply_moves(moves),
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
                    let nodes = &mut self.state.nodes;
                    self.dom.append_child_remap(nid, child_nid, &mut |moves| nodes.apply_moves(moves));
                    self.state.dom_dirty = true;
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
                    let nodes = &mut self.state.nodes;
                    self.dom.remove_child_remap(nid, child_nid, &mut |moves| nodes.apply_moves(moves));
                    self.state.dom_dirty = true;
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
                    let nodes = &mut self.state.nodes;
                    self.dom.insert_before_remap(nid, new_nid, ref_nid, &mut |moves| nodes.apply_moves(moves));
                    self.state.dom_dirty = true;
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
                    let nodes = &mut self.state.nodes;
                    self.dom.insert_before_remap(nid, new_nid, Some(old_nid), &mut |moves| nodes.apply_moves(moves));
                    if let (Some(cur_p), Some(cur_old)) =
                        (self.state.nodes.resolve(stable_id), self.state.nodes.resolve(old_sid))
                    {
                        let nodes = &mut self.state.nodes;
                        self.dom.remove_child_remap(cur_p, cur_old, &mut |moves| nodes.apply_moves(moves));
                    }
                    self.state.dom_dirty = true;
                }
                Ok(args[1])
            }
            "remove" => {
                let p = NodeId(self.dom.parent[nid.index()]);
                if p.is_some() {
                    let nodes = &mut self.state.nodes;
                    self.dom.remove_child_remap(p, nid, &mut |moves| nodes.apply_moves(moves));
                    self.state.dom_dirty = true;
                }
                Ok(Value::UNDEFINED)
            }
            "setSelectionRange" | "click" => {
                Ok(Value::UNDEFINED)
            }
            "append" => {
                for &arg in args {
                    if let Some(h) = arg.as_host()
                        && let Some(HandleKind::Node(csid)) = HandleKind::from_handle(h)
                        && let (Some(cur_p), Some(cnid)) =
                            (self.state.nodes.resolve(stable_id), self.state.nodes.resolve(csid))
                    {
                        let nodes = &mut self.state.nodes;
                        self.dom.append_child_remap(cur_p, cnid, &mut |moves| nodes.apply_moves(moves));
                        self.state.dom_dirty = true;
                    } else if !arg.is_nullish() {
                        let s = self.value_to_string(arg, ctx);
                        let t = self.dom.create_text(&s);
                        if let Some(cur_p) = self.state.nodes.resolve(stable_id) {
                            let nodes = &mut self.state.nodes;
                            self.dom.append_child_remap(cur_p, t, &mut |moves| nodes.apply_moves(moves));
                            self.state.dom_dirty = true;
                        }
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
                        let nodes = &mut self.state.nodes;
                        self.dom.import_children_from_remap(
                            &frag.dom,
                            NodeId::ROOT,
                            dst_parent,
                            ref_child,
                            &mut |moves| nodes.apply_moves(moves),
                        );
                        self.state.dom_dirty = true;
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
            "dispatchEvent" => {
                let h = HandleKind::Node(stable_id).to_handle();
                Ok(self.dispatch_event_on_handle(h, args, ctx))
            }
            "getBoundingClientRect" => {
                let r = self.element_rect(nid);
                let x = r[0] as f64;
                let y = r[1] as f64;
                let w = r[2] as f64;
                let h = r[3] as f64;
                let obj = ctx.heap.alloc_object();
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
                "localStorage" | "sessionStorage" => Ok(Value::from_host(LOCAL_STORAGE_HANDLE)),
                "location" => Ok(Value::from_host(LOCATION_HANDLE)),
                "customElements" => Ok(Value::from_host(CUSTOM_ELEMENTS_HANDLE)),
                "history" => Ok(Value::from_host(HISTORY_HANDLE)),
                "navigator" => Ok(Value::from_host(NAVIGATOR_HANDLE)),
                "innerWidth" => Ok(Value::from_number(self.state.viewport_w as f64)),
                "innerHeight" => Ok(Value::from_number(self.state.viewport_h as f64)),
                "addEventListener"
                | "removeEventListener"
                | "dispatchEvent"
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
                    Ok(self
                        .state
                        .window_props
                        .get(&name)
                        .copied()
                        .unwrap_or(Value::UNDEFINED))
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
                "title" => {
                    let t = find_first_tag(self.dom, NodeId::ROOT, "title")
                        .map(|n| collect_text_content(self.dom, n))
                        .unwrap_or_default();
                    Ok(ctx.alloc_string(&t))
                }
                "cookie" => {
                    let joined: Vec<String> = self
                        .state
                        .cookies
                        .iter()
                        .map(|(k, v)| format!("{k}={v}"))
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
                | "dispatchEvent"
                | "contains"
                | "write"
                | "writeln" => {
                    let atom = ctx.intern(&name);
                    let nid = ctx.heap.alloc_native_fn(atom, DOCUMENT_HANDLE.0);
                    Ok(Value::from_native_fn(nid))
                }
                _ => Ok(self
                    .state
                    .doc_props
                    .get(&name)
                    .copied()
                    .unwrap_or(Value::UNDEFINED)),
            },
            HandleKind::LocalStorage => match name.as_str() {
                "length" => Ok(Value::from_i32(self.state.local_storage_order.len() as i32)),
                _ => Ok(self
                    .state
                    .local_storage
                    .get(&name)
                    .map(|s| ctx.alloc_string(s))
                    .unwrap_or(Value::UNDEFINED)),
            },
            HandleKind::Location => {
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
            HandleKind::ClassList(sid) => {
                let Some(nid) = self.state.nodes.resolve(sid) else {
                    return Ok(Value::UNDEFINED);
                };
                let cls = self.dom.attr_class(nid).unwrap_or("");
                match name.as_str() {
                    "length" => Ok(Value::from_i32(cls.split_ascii_whitespace().count() as i32)),
                    "value" => Ok(ctx.alloc_string(cls)),
                    _ => Ok(Value::UNDEFINED),
                }
            }
            HandleKind::Style(sid) => {
                let Some(nid) = self.state.nodes.resolve(sid) else {
                    return Ok(Value::UNDEFINED);
                };
                if name == "cssText" {
                    Ok(ctx.alloc_string(self.dom.attr_style(nid).unwrap_or("")))
                } else {
                    let v = get_inline_style_prop(self.dom, nid, &name);
                    Ok(ctx.alloc_string(&v))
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
                    "currentTarget" => Ok(Value::from_host(ev.current_target)),
                    "key" => {
                        let k = ev.key.clone();
                        Ok(ctx.alloc_string(&k))
                    }
                    "keyCode" | "which" => Ok(Value::from_i32(ev.key_code as i32)),
                    "defaultPrevented" => Ok(Value::from_bool(ev.default_prevented)),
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
                    | "removeEventListener"
                    | "dispatchEvent" => {
                        let atom = ctx.intern(&name);
                        let h = HandleKind::MediaQueryList(mq_id).to_handle();
                        let nid = ctx.heap.alloc_native_fn(atom, h.0);
                        Ok(Value::from_native_fn(nid))
                    }
                    _ => Ok(Value::UNDEFINED),
                }
            }
            HandleKind::Navigator => match name.as_str() {
                "userAgent" => Ok(ctx.alloc_string("pbrowser/0.1")),
                "language" => Ok(ctx.alloc_string("en-US")),
                _ => Ok(Value::UNDEFINED),
            },
            HandleKind::History => match name.as_str() {
                "length" => Ok(Value::from_i32(1)),
                "state" => Ok(Value::NULL),
                _ => Ok(Value::UNDEFINED),
            },
            HandleKind::CustomElements => Ok(Value::UNDEFINED),
        }
    }

    fn set_property(
        &mut self,
        handle: HostHandle,
        key: AtomId,
        value: Value,
        ctx: &mut HostContext<'_>,
    ) -> Result<(), JsError> {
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
                    self.state.written_cookies.push(raw.clone());
                    if let Some(client) = &self.state.net_client {
                        client.set_cookie_from_js(&self.state.location.href, &raw);
                    }
                    if let Some(pair) = raw.split(';').next() {
                        let pair = pair.trim();
                        if let Some((k, v)) = pair.split_once('=') {
                            let k = k.trim().to_string();
                            let v = v.trim().to_string();
                            let expired = raw
                                .split(';')
                                .skip(1)
                                .any(|attr| attr.trim().eq_ignore_ascii_case("max-age=0"));
                            self.state.cookies.retain(|(ek, _)| ek != &k);
                            if !expired {
                                self.state.cookies.push((k, v));
                            }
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
                        self.dom.remove_attr(nid, "style");
                    } else {
                        self.dom.set_attr(nid, "style", &s);
                    }
                } else {
                    set_inline_style_prop(self.dom, nid, &name, &s);
                }
                self.state.dom_dirty = true;
                Ok(())
            }
            HandleKind::Dataset(sid) => {
                let Some(nid) = self.state.nodes.resolve(sid) else {
                    return Ok(());
                };
                let attr_name = format!("data-{}", camel_to_kebab(&name));
                let s = self.value_to_string(value, ctx);
                self.dom.set_attr(nid, &attr_name, &s);
                self.state.dom_dirty = true;
                Ok(())
            }
            HandleKind::LocalStorage => {
                let s = self.value_to_string(value, ctx);
                if !self.state.local_storage.contains_key(&name) {
                    self.state.local_storage_order.push(name.clone());
                }
                self.state.local_storage.insert(name, s);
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
        let Some(kind) = HandleKind::from_handle(handle) else {
            return Ok(Value::UNDEFINED);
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
                    let obj = ctx.heap.alloc_object();
                    ctx.heap.objects[obj.0 as usize].prototype = self.state.range_proto;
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
                "write" | "writeln" => Ok(Value::UNDEFINED),
                "removeEventListener" => {
                    self.remove_listener(DOCUMENT_HANDLE, args, ctx);
                    Ok(Value::UNDEFINED)
                }
                "dispatchEvent" => Ok(self.dispatch_event_on_handle(DOCUMENT_HANDLE, args, ctx)),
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
                "dispatchEvent" => Ok(self.dispatch_event_on_handle(WINDOW_HANDLE, args, ctx)),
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
                    {
                        return Ok(Value::from_host(HandleKind::Style(sid).to_handle()));
                    }
                    let obj = ctx.heap.alloc_object();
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
            HandleKind::LocalStorage => match name.as_str() {
                "getItem" => {
                    let k = args
                        .first()
                        .map(|&v| self.value_to_string(v, ctx))
                        .unwrap_or_default();
                    Ok(self
                        .state
                        .local_storage
                        .get(&k)
                        .map(|v| ctx.alloc_string(v))
                        .unwrap_or(Value::NULL))
                }
                "setItem" => {
                    if let (Some(&kv), Some(&vv)) = (args.first(), args.get(1)) {
                        let k = self.value_to_string(kv, ctx);
                        let v = self.value_to_string(vv, ctx);
                        if !self.state.local_storage.contains_key(&k) {
                            self.state.local_storage_order.push(k.clone());
                        }
                        self.state.local_storage.insert(k, v);
                    }
                    Ok(Value::UNDEFINED)
                }
                "removeItem" => {
                    if let Some(&kv) = args.first() {
                        let k = self.value_to_string(kv, ctx);
                        self.state.local_storage.remove(&k);
                        self.state.local_storage_order.retain(|x| x != &k);
                    }
                    Ok(Value::UNDEFINED)
                }
                "clear" => {
                    self.state.local_storage.clear();
                    self.state.local_storage_order.clear();
                    Ok(Value::UNDEFINED)
                }
                "key" => {
                    let idx = args.first().and_then(|v| v.as_i32()).unwrap_or(-1);
                    if idx >= 0
                        && let Some(k) = self.state.local_storage_order.get(idx as usize)
                    {
                        Ok(ctx.alloc_string(k))
                    } else {
                        Ok(Value::NULL)
                    }
                }
                _ => Ok(Value::UNDEFINED),
            },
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
                "toString" => {
                    let href = self.state.location.href.clone();
                    Ok(ctx.alloc_string(&href))
                }
                _ => Ok(Value::UNDEFINED),
            },
            HandleKind::ClassList(sid) => {
                let Some(nid) = self.state.nodes.resolve(sid) else {
                    return Ok(Value::UNDEFINED);
                };
                let current = self.dom.attr_class(nid).unwrap_or("");
                let mut tokens: Vec<String> = current
                    .split_ascii_whitespace()
                    .map(str::to_string)
                    .collect();
                match name.as_str() {
                    "contains" => {
                        let tok = args
                            .first()
                            .map(|&v| self.value_to_string(v, ctx))
                            .unwrap_or_default();
                        Ok(Value::from_bool(tokens.iter().any(|t| t == &tok)))
                    }
                    "add" => {
                        let mut changed = false;
                        for &arg in args {
                            let tok = self.value_to_string(arg, ctx);
                            if !tok.is_empty() && !tokens.iter().any(|t| t == &tok) {
                                tokens.push(tok);
                                changed = true;
                            }
                        }
                        if changed {
                            let joined = tokens.join(" ");
                            self.dom.set_attr(nid, "class", &joined);
                            self.state.dom_dirty = true;
                        }
                        Ok(Value::UNDEFINED)
                    }
                    "remove" => {
                        let mut changed = false;
                        for &arg in args {
                            let tok = self.value_to_string(arg, ctx);
                            let before = tokens.len();
                            tokens.retain(|t| t != &tok);
                            if tokens.len() != before {
                                changed = true;
                            }
                        }
                        if changed {
                            if tokens.is_empty() {
                                self.dom.remove_attr(nid, "class");
                            } else {
                                let joined = tokens.join(" ");
                                self.dom.set_attr(nid, "class", &joined);
                            }
                            self.state.dom_dirty = true;
                        }
                        Ok(Value::UNDEFINED)
                    }
                    "toggle" => {
                        let tok = args
                            .first()
                            .map(|&v| self.value_to_string(v, ctx))
                            .unwrap_or_default();
                        let present = tokens.iter().any(|t| t == &tok);
                        let force = args.get(1).map(|&v| self.is_truthy(v, ctx));
                        let want = force.unwrap_or(!present);
                        if want && !present && !tok.is_empty() {
                            tokens.push(tok);
                            let joined = tokens.join(" ");
                            self.dom.set_attr(nid, "class", &joined);
                            self.state.dom_dirty = true;
                        } else if !want && present {
                            tokens.retain(|t| t != &tok);
                            if tokens.is_empty() {
                                self.dom.remove_attr(nid, "class");
                            } else {
                                let joined = tokens.join(" ");
                                self.dom.set_attr(nid, "class", &joined);
                            }
                            self.state.dom_dirty = true;
                        }
                        Ok(Value::from_bool(want))
                    }
                    "replace" => {
                        if let (Some(&old_v), Some(&new_v)) = (args.first(), args.get(1)) {
                            let old_s = self.value_to_string(old_v, ctx);
                            let new_s = self.value_to_string(new_v, ctx);
                            if let Some(pos) = tokens.iter().position(|t| t == &old_s) {
                                tokens[pos] = new_s;
                                let joined = tokens.join(" ");
                                self.dom.set_attr(nid, "class", &joined);
                                self.state.dom_dirty = true;
                                return Ok(Value::TRUE);
                            }
                        }
                        Ok(Value::FALSE)
                    }
                    "toString" => Ok(ctx.alloc_string(current)),
                    _ => Ok(Value::UNDEFINED),
                }
            }
            HandleKind::Style(sid) => {
                let Some(nid) = self.state.nodes.resolve(sid) else {
                    return Ok(Value::UNDEFINED);
                };
                match name.as_str() {
                    "setProperty" => {
                        if let (Some(&p), Some(&v)) = (args.first(), args.get(1)) {
                            let ps = self.value_to_string(p, ctx);
                            let vs = self.value_to_string(v, ctx);
                            set_inline_style_prop(self.dom, nid, &ps, &vs);
                            self.state.dom_dirty = true;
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
                        set_inline_style_prop(self.dom, nid, &ps, "");
                        self.state.dom_dirty = true;
                        Ok(ctx.alloc_string(&old))
                    }
                    _ => Ok(Value::UNDEFINED),
                }
            }
            HandleKind::Event(eid) => match name.as_str() {
                "preventDefault" => {
                    if let Some(ev) = self.state.events.get_mut(eid as usize) {
                        ev.default_prevented = true;
                    }
                    Ok(Value::UNDEFINED)
                }
                "stopPropagation" | "stopImmediatePropagation" => {
                    if let Some(ev) = self.state.events.get_mut(eid as usize) {
                        ev.propagation_stopped = true;
                    }
                    Ok(Value::UNDEFINED)
                }
                _ => Ok(Value::UNDEFINED),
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
                _ => Ok(Value::UNDEFINED),
            },
            HandleKind::MediaQueryList(mq_id) => {
                let h = HandleKind::MediaQueryList(mq_id).to_handle();
                match name.as_str() {
                    "addListener" => {
                        if let Some(&cb) = args.first().filter(|cb| cb.is_callable()) {
                            self.state.listeners.push(EventListenerEntry {
                                target: h,
                                event_type: "change".to_string(),
                                callback: cb,
                                once: false,
                            });
                        }
                        Ok(Value::UNDEFINED)
                    }
                    "removeListener" => {
                        if let Some(&cb) = args.first() {
                            self.state.listeners.retain(|entry| {
                                !(entry.target == h && entry.event_type == "change" && entry.callback == cb)
                            });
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
                    "dispatchEvent" => Ok(self.dispatch_event_on_handle(h, args, ctx)),
                    _ => Ok(Value::UNDEFINED),
                }
            }
            HandleKind::History => Ok(Value::UNDEFINED),
            HandleKind::Navigator | HandleKind::Dataset(_) => Ok(Value::UNDEFINED),
        }
    }

    fn console_log(&mut self, text: &str) {
        self.state.logs.push(text.to_string());
    }
}
