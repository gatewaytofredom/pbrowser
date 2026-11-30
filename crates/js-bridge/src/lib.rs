//! `js-bridge` — Zero-wrapper `pjs::HostEnv` bridge over `core_arena::DomArena`
//! and public JS runtime API for `pbrowser`.

pub mod handles;
pub mod helpers;
pub mod host;

use core_arena::{DomArena, NodeId};
use pjs::{DefaultHostEnv, HostContext, HostEnv, HostHandle, JsError, NativeFnId, Value, Vm};

use crate::handles::{
    CUSTOM_ELEMENTS_HANDLE, DOCUMENT_HANDLE, HISTORY_HANDLE, HandleKind, LOCAL_STORAGE_HANDLE,
    LOCATION_HANDLE, NAVIGATOR_HANDLE, WINDOW_HANDLE,
};
use crate::helpers::LocationState;
use crate::host::{DomHost, EventData, HostState};

/// Outcome of dispatching a DOM event.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct DispatchResult {
    pub dom_dirty: bool,
    pub default_prevented: bool,
}

/// Public JavaScript runtime embedding `pjs::Vm` and DOM host state.
pub struct JsRuntime {
    vm: Vm,
    state: HostState,
    native_window_methods: Vec<(NativeFnId, &'static str)>,
}

impl JsRuntime {
    /// Creates a new JS runtime initialized for `url` and viewport `(viewport_w, viewport_h)`.
    pub fn new(url: &str, viewport_w: f32, viewport_h: f32) -> Self {
        let mut vm = Vm::new();
        vm.set_global("window", Value::from_host(WINDOW_HANDLE));
        vm.set_global("self", Value::from_host(WINDOW_HANDLE));
        vm.set_global("globalThis", Value::from_host(WINDOW_HANDLE));
        vm.set_global("parent", Value::from_host(WINDOW_HANDLE));
        vm.set_global("top", Value::from_host(WINDOW_HANDLE));
        vm.set_global("frames", Value::from_host(WINDOW_HANDLE));
        vm.set_global("document", Value::from_host(DOCUMENT_HANDLE));
        vm.set_global("localStorage", Value::from_host(LOCAL_STORAGE_HANDLE));
        vm.set_global("sessionStorage", Value::from_host(LOCAL_STORAGE_HANDLE));
        vm.set_global("location", Value::from_host(LOCATION_HANDLE));
        vm.set_global("customElements", Value::from_host(CUSTOM_ELEMENTS_HANDLE));
        vm.set_global("history", Value::from_host(HISTORY_HANDLE));
        vm.set_global("navigator", Value::from_host(NAVIGATOR_HANDLE));
        vm.set_global("innerWidth", Value::from_number(viewport_w as f64));
        vm.set_global("innerHeight", Value::from_number(viewport_h as f64));

        let global_window_fns = [
            "addEventListener",
            "removeEventListener",
            "setTimeout",
            "clearTimeout",
            "setInterval",
            "clearInterval",
            "requestAnimationFrame",
            "cancelAnimationFrame",
            "matchMedia",
            "getComputedStyle",
            "parseFloat",
            "parseInt",
            "isNaN",
            "isFinite",
            "encodeURIComponent",
            "decodeURIComponent",
            "encodeURI",
            "decodeURI",
        ];
        let mut native_window_methods = Vec::with_capacity(global_window_fns.len());
        for &name in &global_window_fns {
            let atom = vm.atoms.intern(name);
            let nid = vm.heap.alloc_native_fn(atom, 0);
            vm.set_global(name, Value::from_native_fn(nid));
            native_window_methods.push((nid, name));
        }

        let mut init_host = DefaultHostEnv::capturing();
        let _ = vm.eval(
            "class Node {}\n\
             class Element extends Node {}\n\
             class HTMLElement extends Element {}\n\
             class HTMLLinkElement extends HTMLElement {}\n\
             class HTMLScriptElement extends HTMLElement {}\n\
             class HTMLInputElement extends HTMLElement {}\n\
             class HTMLDivElement extends HTMLElement {}\n\
             class HTMLSpanElement extends HTMLElement {}\n\
             class HTMLStyleElement extends HTMLElement {}\n\
             class HTMLAnchorElement extends HTMLElement {}\n\
             class HTMLImageElement extends HTMLElement {}\n\
             class HTMLButtonElement extends HTMLElement {}\n\
             class HTMLFormElement extends HTMLElement {}\n\
             class SVGElement extends Element {}\n\
             class DocumentFragment extends Node {}\n\
             class NodeList {}\n\
             class HTMLCollection {}\n\
             class Event { constructor(type) { this.type = type; } }\n\
             class CustomEvent extends Event { constructor(type, opts) { super(type); this.detail = opts ? opts.detail : undefined; } }\n\
             class Date { constructor() {} static now() { return 1700000000000; } getTime() { return 1700000000000; } }\n\
             function __getConnected(Ctor) { return (Ctor && Ctor.prototype) ? Ctor.prototype.connectedCallback : undefined; }",
            &mut init_host,
        );

        Self {
            vm,
            state: HostState::new(url, viewport_w, viewport_h),
            native_window_methods,
        }
    }

    /// Updates viewport dimensions exposed via `window.innerWidth` / `innerHeight` / `matchMedia`.
    pub fn set_viewport(&mut self, width: f32, height: f32) {
        self.state.viewport_w = width;
        self.state.viewport_h = height;
        self.vm.set_global("innerWidth", Value::from_number(width as f64));
        self.vm.set_global("innerHeight", Value::from_number(height as f64));
    }

    /// Evaluates a script against `dom`, draining any queued micro-timers.
    pub fn exec_script(&mut self, dom: &mut DomArena, source: &str) -> Result<(), String> {
        let mut bridge = GlobalForwardingHost {
            inner: DomHost {
                dom,
                state: &mut self.state,
            },
            native_window_methods: &self.native_window_methods,
        };
        let res = self.vm.eval(source, &mut bridge).map(|_| ()).map_err(|e| e.to_string());
        self.drain_upgrades(dom);
        self.drain_timers(dom);
        res
    }

    /// Returns and clears the `dom_dirty` flag.
    pub fn take_dom_dirty(&mut self) -> bool {
        let dirty = self.state.dom_dirty;
        self.state.dom_dirty = false;
        dirty
    }

    /// Returns captured `console.log` messages.
    pub fn logs(&self) -> &[String] {
        &self.state.logs
    }

    /// Dispatches `DOMContentLoaded` on `document` and `window`.
    pub fn dispatch_dom_content_loaded(&mut self, dom: &mut DomArena) -> DispatchResult {
        self.state.ready_state = "complete";
        self.dispatch_simple_event(dom, DOCUMENT_HANDLE, "DOMContentLoaded", "", 0, true)
    }

    /// Dispatches a `click` event on `target`, bubbling up through ancestors to `document` and `window`.
    pub fn dispatch_click(&mut self, dom: &mut DomArena, target: NodeId) -> DispatchResult {
        let h = self.state.nodes.handle_for(target);
        self.dispatch_bubbling_event(dom, h, "click", "", 0)
    }

    /// Dispatches a `keydown` event on `target`.
    pub fn dispatch_keydown(
        &mut self,
        dom: &mut DomArena,
        target: NodeId,
        key: &str,
    ) -> DispatchResult {
        let h = self.state.nodes.handle_for(target);
        let key_code = key_to_code(key);
        self.dispatch_bubbling_event(dom, h, "keydown", key, key_code)
    }

    /// Updates `target`'s `value` attribute in `dom` and dispatches an `input` event.
    pub fn dispatch_input(
        &mut self,
        dom: &mut DomArena,
        target: NodeId,
        value: &str,
    ) -> DispatchResult {
        dom.set_attr(target, "value", value);
        self.state.dom_dirty = true;
        let h = self.state.nodes.handle_for(target);
        self.dispatch_bubbling_event(dom, h, "input", "", 0)
    }

    /// Dispatches a `change` event on `target`.
    pub fn dispatch_change(&mut self, dom: &mut DomArena, target: NodeId) -> DispatchResult {
        let h = self.state.nodes.handle_for(target);
        self.dispatch_bubbling_event(dom, h, "change", "", 0)
    }

    /// Updates `location` to `new_url` and dispatches `hashchange` on `window`.
    pub fn dispatch_hashchange(&mut self, dom: &mut DomArena, new_url: &str) -> DispatchResult {
        self.state.location = LocationState::from_url(new_url);
        self.dispatch_simple_event(dom, WINDOW_HANDLE, "hashchange", "", 0, false)
    }

    fn drain_upgrades(&mut self, dom: &mut DomArena) {
        if self.state.pending_upgrades.is_empty() {
            return;
        }
        let Some(get_conn) = self.vm.get_global("__getConnected") else {
            self.state.pending_upgrades.clear();
            return;
        };
        let upgrades = std::mem::take(&mut self.state.pending_upgrades);
        for (tag, ctor) in upgrades {
            let cb = {
                let mut bridge = GlobalForwardingHost {
                    inner: DomHost {
                        dom,
                        state: &mut self.state,
                    },
                    native_window_methods: &self.native_window_methods,
                };
                self.vm
                    .call_value(get_conn, Value::UNDEFINED, &[ctor], &mut bridge)
                    .unwrap_or(Value::UNDEFINED)
            };
            if !cb.is_callable() {
                continue;
            }
            let matching: Vec<NodeId> = dom
                .descendants(NodeId::ROOT)
                .filter(|&nid| {
                    dom.kind(nid) == core_arena::NodeKind::Element
                        && dom.tag_name(nid).eq_ignore_ascii_case(&tag)
                })
                .collect();
            for nid in matching {
                let h = self.state.nodes.handle_for(nid);
                let mut bridge = GlobalForwardingHost {
                    inner: DomHost {
                        dom,
                        state: &mut self.state,
                    },
                    native_window_methods: &self.native_window_methods,
                };
                let _ = self
                    .vm
                    .call_value(cb, Value::from_host(h), &[], &mut bridge);
            }
        }
    }

    fn drain_timers(&mut self, dom: &mut DomArena) {
        let mut depth = 0;
        while !self.state.pending_timers.is_empty() && depth < 16 {
            depth += 1;
            let timers = std::mem::take(&mut self.state.pending_timers);
            for (_id, cb) in timers {
                let mut bridge = GlobalForwardingHost {
                    inner: DomHost {
                        dom,
                        state: &mut self.state,
                    },
                    native_window_methods: &self.native_window_methods,
                };
                let _ = self
                    .vm
                    .call_value(cb, Value::from_host(WINDOW_HANDLE), &[], &mut bridge);
            }
        }
    }

    fn dispatch_simple_event(
        &mut self,
        dom: &mut DomArena,
        target: HostHandle,
        event_type: &str,
        key: &str,
        key_code: u32,
        include_window: bool,
    ) -> DispatchResult {
        let eid = self.state.events.len() as u32;
        self.state.events.push(EventData {
            event_type: event_type.to_string(),
            target,
            current_target: target,
            key: key.to_string(),
            key_code,
            default_prevented: false,
            propagation_stopped: false,
        });
        let ev_val = Value::from_host(HandleKind::Event(eid).to_handle());
        let mut targets = vec![target];
        if include_window && target != WINDOW_HANDLE {
            targets.push(WINDOW_HANDLE);
        }
        self.run_listeners_for_path(dom, eid, ev_val, event_type, &targets);
        self.drain_timers(dom);
        DispatchResult {
            dom_dirty: self.take_dom_dirty(),
            default_prevented: self.state.events[eid as usize].default_prevented,
        }
    }

    fn dispatch_bubbling_event(
        &mut self,
        dom: &mut DomArena,
        target: HostHandle,
        event_type: &str,
        key: &str,
        key_code: u32,
    ) -> DispatchResult {
        let eid = self.state.events.len() as u32;
        self.state.events.push(EventData {
            event_type: event_type.to_string(),
            target,
            current_target: target,
            key: key.to_string(),
            key_code,
            default_prevented: false,
            propagation_stopped: false,
        });
        let ev_val = Value::from_host(HandleKind::Event(eid).to_handle());

        let mut path = Vec::new();
        if let Some(HandleKind::Node(sid)) = HandleKind::from_handle(target)
            && let Some(mut cur) = self.state.nodes.resolve(sid)
        {
            while cur.is_some() {
                path.push(self.state.nodes.handle_for(cur));
                cur = NodeId(dom.parent[cur.index()]);
            }
        }
        path.push(DOCUMENT_HANDLE);
        path.push(WINDOW_HANDLE);

        self.run_listeners_for_path(dom, eid, ev_val, event_type, &path);
        self.drain_timers(dom);
        DispatchResult {
            dom_dirty: self.take_dom_dirty(),
            default_prevented: self.state.events[eid as usize].default_prevented,
        }
    }

    fn run_listeners_for_path(
        &mut self,
        dom: &mut DomArena,
        eid: u32,
        ev_val: Value,
        event_type: &str,
        path: &[HostHandle],
    ) {
        for &cur_target in path {
            if self.state.events[eid as usize].propagation_stopped {
                break;
            }
            self.state.events[eid as usize].current_target = cur_target;

            let mut callbacks: Vec<Value> = self
                .state
                .listeners
                .iter()
                .filter(|e| e.target == cur_target && e.event_type == event_type)
                .map(|e| e.callback)
                .collect();
            if let Some(&on_cb) = self.state.on_handlers.get(&(cur_target, event_type.to_string()))
                && on_cb.is_callable()
            {
                callbacks.push(on_cb);
            }

            let this_val = Value::from_host(cur_target);
            for cb in callbacks {
                let mut bridge = GlobalForwardingHost {
                    inner: DomHost {
                        dom,
                        state: &mut self.state,
                    },
                    native_window_methods: &self.native_window_methods,
                };
                let _ = self.vm.call_value(cb, this_val, &[ev_val], &mut bridge);
            }
        }
    }
}

struct GlobalForwardingHost<'a, 'b> {
    inner: DomHost<'a>,
    native_window_methods: &'b [(NativeFnId, &'static str)],
}

impl<'a, 'b> HostEnv for GlobalForwardingHost<'a, 'b> {
    fn get_property(
        &mut self,
        handle: HostHandle,
        key: pjs::AtomId,
        ctx: &mut HostContext<'_>,
    ) -> Result<Value, JsError> {
        self.inner.get_property(handle, key, ctx)
    }

    fn set_property(
        &mut self,
        handle: HostHandle,
        key: pjs::AtomId,
        value: Value,
        ctx: &mut HostContext<'_>,
    ) -> Result<(), JsError> {
        self.inner.set_property(handle, key, value, ctx)
    }

    fn call_method(
        &mut self,
        handle: HostHandle,
        method: pjs::AtomId,
        args: &[Value],
        ctx: &mut HostContext<'_>,
    ) -> Result<Value, JsError> {
        self.inner.call_method(handle, method, args, ctx)
    }

    fn call_native(
        &mut self,
        id: NativeFnId,
        _this: Value,
        args: &[Value],
        ctx: &mut HostContext<'_>,
    ) -> Result<Value, JsError> {
        if let Some(&(_, name)) = self.native_window_methods.iter().find(|&&(nid, _)| nid == id) {
            if let Some(val) = eval_standard_global_fn(name, args, ctx) {
                return Ok(val);
            }
            let atom = ctx.intern(name);
            return self.inner.call_method(WINDOW_HANDLE, atom, args, ctx);
        }
        Err(JsError::HostError(format!("unhandled native fn {}", id.0)))
    }

    fn console_log(&mut self, text: &str) {
        self.inner.console_log(text);
    }
}

fn eval_standard_global_fn(
    name: &str,
    args: &[Value],
    ctx: &mut HostContext<'_>,
) -> Option<Value> {
    let first_str = |ctx: &HostContext<'_>| -> String {
        let v = args.first().copied().unwrap_or(Value::UNDEFINED);
        if let Some(n) = v.as_f64() {
            if n.fract() == 0.0 && n.abs() < 1e15 {
                format!("{}", n as i64)
            } else {
                format!("{n}")
            }
        } else {
            ctx.value_as_str(v).unwrap_or("").to_string()
        }
    };

    match name {
        "parseFloat" => {
            let s = first_str(ctx);
            let trimmed = s.trim_start();
            // Parse longest valid leading float prefix.
            let mut end = 0;
            let bytes = trimmed.as_bytes();
            if end < bytes.len() && (bytes[end] == b'+' || bytes[end] == b'-') {
                end += 1;
            }
            let mut saw_dot = false;
            let mut saw_exp = false;
            while end < bytes.len() {
                let b = bytes[end];
                if b.is_ascii_digit() {
                    end += 1;
                } else if b == b'.' && !saw_dot && !saw_exp {
                    saw_dot = true;
                    end += 1;
                } else if (b == b'e' || b == b'E') && !saw_exp && end > 0 {
                    saw_exp = true;
                    end += 1;
                    if end < bytes.len() && (bytes[end] == b'+' || bytes[end] == b'-') {
                        end += 1;
                    }
                } else {
                    break;
                }
            }
            let n = trimmed[..end].parse::<f64>().unwrap_or(f64::NAN);
            Some(Value::from_f64(n))
        }
        "parseInt" => {
            let s = first_str(ctx);
            let trimmed = s.trim_start();
            let (neg, rest) = if let Some(r) = trimmed.strip_prefix('-') {
                (true, r)
            } else if let Some(r) = trimmed.strip_prefix('+') {
                (false, r)
            } else {
                (false, trimmed)
            };
            let mut radix = args
                .get(1)
                .and_then(|v| v.as_f64())
                .map(|n| n as i32)
                .unwrap_or(0);
            let digits_str = if radix == 0 || radix == 16 {
                if let Some(r) = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X")) {
                    radix = 16;
                    r
                } else {
                    if radix == 0 {
                        radix = 10;
                    }
                    rest
                }
            } else {
                rest
            };
            if !(2..=36).contains(&radix) {
                return Some(Value::from_f64(f64::NAN));
            }
            let r = radix as u32;
            let valid_len = digits_str
                .bytes()
                .take_while(|&b| (b as char).is_digit(r))
                .count();
            if valid_len == 0 {
                return Some(Value::from_f64(f64::NAN));
            }
            let val = i64::from_str_radix(&digits_str[..valid_len], r)
                .map(|n| if neg { -(n as f64) } else { n as f64 })
                .unwrap_or(f64::NAN);
            Some(Value::from_f64(val))
        }
        "isNaN" => {
            let v = args.first().copied().unwrap_or(Value::UNDEFINED);
            let is_nan = if let Some(n) = v.as_f64() {
                n.is_nan()
            } else if let Some(s) = ctx.value_as_str(v) {
                s.trim().parse::<f64>().is_err() && !s.trim().is_empty()
            } else {
                v.is_undefined()
            };
            Some(Value::from_bool(is_nan))
        }
        "isFinite" => {
            let v = args.first().copied().unwrap_or(Value::UNDEFINED);
            let finite = if let Some(n) = v.as_f64() {
                n.is_finite()
            } else if let Some(s) = ctx.value_as_str(v) {
                s.trim().parse::<f64>().is_ok_and(f64::is_finite)
            } else {
                false
            };
            Some(Value::from_bool(finite))
        }
        "encodeURIComponent" | "encodeURI" => {
            let s = first_str(ctx);
            let allow_uri_reserved = name == "encodeURI";
            let mut out = String::with_capacity(s.len());
            for b in s.bytes() {
                let keep = b.is_ascii_alphanumeric()
                    || matches!(b, b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')')
                    || (allow_uri_reserved
                        && matches!(b, b';' | b',' | b'/' | b'?' | b':' | b'@' | b'&' | b'=' | b'+' | b'$' | b'#'));
                if keep {
                    out.push(b as char);
                } else {
                    out.push_str(&format!("%{b:02X}"));
                }
            }
            Some(ctx.alloc_string(&out))
        }
        "decodeURIComponent" | "decodeURI" => {
            let s = first_str(ctx);
            let bytes = s.as_bytes();
            let mut out = Vec::with_capacity(bytes.len());
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'%'
                    && i + 2 < bytes.len()
                    && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
                    && let Ok(val) = u8::from_str_radix(hex, 16)
                {
                    out.push(val);
                    i += 3;
                    continue;
                }
                out.push(bytes[i]);
                i += 1;
            }
            let decoded = String::from_utf8_lossy(&out);
            Some(ctx.alloc_string(&decoded))
        }
        _ => None,
    }
}

fn key_to_code(key: &str) -> u32 {
    match key {
        "Enter" => 13,
        "Escape" | "Esc" => 27,
        "Tab" => 9,
        "Backspace" => 8,
        " " | "Space" => 32,
        "ArrowLeft" => 37,
        "ArrowUp" => 38,
        "ArrowRight" => 39,
        "ArrowDown" => 40,
        _ => key.chars().next().map(|c| c as u32).unwrap_or(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use html::parse_html;

    #[test]
    fn dom_query_mutate_and_classlist() {
        let mut doc = parse_html(
            r#"<!doctype html><html><body>
            <div id="app" class="box active" data-item-id="42">Hello</div>
            </body></html>"#,
        );
        let mut rt = JsRuntime::new("https://example.com/", 1280.0, 900.0);
        rt.exec_script(
            &mut doc.dom,
            r#"
            const app = document.getElementById("app");
            app.classList.remove("active");
            app.classList.add("ready");
            app.style.backgroundColor = "red";
            app.dataset.itemName = "milk";
            const span = document.createElement("span");
            span.textContent = "World";
            app.appendChild(span);
            "#,
        )
        .expect("script should succeed");

        assert!(rt.take_dom_dirty());
        doc.dom.validate_invariants().unwrap();

        let app = css::query_selector(&doc.dom, NodeId::ROOT, "#app").unwrap();
        assert_eq!(doc.dom.attr_class(app), Some("box ready"));
        assert_eq!(doc.dom.attr_style(app), Some("background-color: red;"));
        assert_eq!(doc.dom.attr(app, "data-item-name"), Some("milk"));
        let span = css::query_selector(&doc.dom, NodeId::ROOT, "#app span").unwrap();
        assert_eq!(crate::helpers::collect_text_content(&doc.dom, span), "World");
    }

    #[test]
    fn inner_html_and_insert_adjacent_html() {
        let mut doc = parse_html(r#"<html><body><ul id="list"></ul></body></html>"#);
        let mut rt = JsRuntime::new("https://example.com/", 1280.0, 900.0);
        rt.exec_script(
            &mut doc.dom,
            r#"
            const ul = document.getElementById("list");
            ul.innerHTML = "<li class='a'>One</li>";
            ul.insertAdjacentHTML("beforeend", "<li class='b'>Two</li>");
            "#,
        )
        .expect("script should succeed");

        doc.dom.validate_invariants().unwrap();
        let items = css::query_selector_all(&doc.dom, NodeId::ROOT, "#list li");
        assert_eq!(items.len(), 2);
        assert_eq!(crate::helpers::collect_text_content(&doc.dom, items[0]), "One");
        assert_eq!(crate::helpers::collect_text_content(&doc.dom, items[1]), "Two");
    }

    #[test]
    fn todomvc_es6_snippet_end_to_end() {
        let mut doc = parse_html(
            r#"<!doctype html><html><body>
            <section class="todoapp">
                <header class="header">
                    <h1>todos</h1>
                    <input class="new-todo" placeholder="What needs to be done?" autofocus>
                </header>
                <section class="main">
                    <ul class="todo-list"></ul>
                </section>
                <footer class="footer">
                    <span class="todo-count"></span>
                </footer>
            </section>
            </body></html>"#,
        );
        let mut rt = JsRuntime::new("https://todomvc.com/examples/javascript-es6/dist/#/", 1280.0, 900.0);
        rt.exec_script(
            &mut doc.dom,
            r#"
            class Store {
                constructor(name) {
                    this.name = name;
                }
                load() {
                    const raw = localStorage.getItem(this.name);
                    return raw ? JSON.parse(raw) : [];
                }
                save(items) {
                    localStorage.setItem(this.name, JSON.stringify(items));
                }
            }

            const store = new Store("todos-es6");
            const input = document.querySelector(".new-todo");
            const list = document.querySelector(".todo-list");
            const count = document.querySelector(".todo-count");

            function render(todos) {
                list.innerHTML = todos.map(t =>
                    `<li data-id="${t.id}" class="${t.completed ? 'completed' : ''}"><label>${t.title}</label></li>`
                ).join("");
                const active = todos.filter(t => !t.completed).length;
                count.textContent = `${active} item${active === 1 ? '' : 's'} left`;
            }

            input.addEventListener("keydown", (e) => {
                if (e.key === "Enter" && input.value.trim() !== "") {
                    const todos = store.load();
                    todos.push({ id: todos.length + 1, title: input.value.trim(), completed: false });
                    store.save(todos);
                    input.value = "";
                    render(todos);
                }
            });

            render(store.load());
            "#,
        )
        .expect("TodoMVC script should run");

        assert!(rt.take_dom_dirty());
        let input = css::query_selector(&doc.dom, NodeId::ROOT, ".new-todo").unwrap();
        rt.dispatch_input(&mut doc.dom, input, "Buy milk");
        let res = rt.dispatch_keydown(&mut doc.dom, input, "Enter");
        assert!(res.dom_dirty);
        doc.dom.validate_invariants().unwrap();

        // Input cleared and written through to DomArena
        let input_after = css::query_selector(&doc.dom, NodeId::ROOT, ".new-todo").unwrap();
        assert_eq!(doc.dom.attr_value(input_after), Some(""));

        let items = css::query_selector_all(&doc.dom, NodeId::ROOT, ".todo-list li");
        assert_eq!(items.len(), 1);
        assert_eq!(crate::helpers::collect_text_content(&doc.dom, items[0]), "Buy milk");
        let count_el = css::query_selector(&doc.dom, NodeId::ROOT, ".todo-count").unwrap();
        assert_eq!(crate::helpers::collect_text_content(&doc.dom, count_el), "1 item left");
    }

    #[test]
    fn mdbook_toc_and_theme_snippet_end_to_end() {
        let mut doc = parse_html(
            r#"<!doctype html><html class="light"><body>
            <nav id="sidebar" class="sidebar">
                <mdbook-sidebar-scrollbox class="sidebar-scrollbox"></mdbook-sidebar-scrollbox>
            </nav>
            <button id="sidebar-toggle"></button>
            </body></html>"#,
        );
        let mut rt = JsRuntime::new("https://doc.rust-lang.org/book/", 1280.0, 900.0);
        rt.exec_script(
            &mut doc.dom,
            r#"
            class MdbookScrollbox extends HTMLElement {
                connectedCallback() {
                    this.setAttribute("data-upgraded", "1");
                }
            }
            customElements.define("mdbook-sidebar-scrollbox", MdbookScrollbox);

            const html = document.documentElement;
            const theme = localStorage.getItem("mdbook-theme") || "light";
            html.classList.add(theme);

            document.addEventListener("DOMContentLoaded", () => {
                const scrollbox = document.querySelector("mdbook-sidebar-scrollbox");
                scrollbox.innerHTML = '<ol class="chapter"><li class="chapter-item expanded"><a href="ch01-00-getting-started.html">Getting Started</a></li></ol>';
                const toggle = document.getElementById("sidebar-toggle");
                toggle.addEventListener("click", () => {
                    document.body.classList.toggle("sidebar-hidden");
                });
            });
            "#,
        )
        .expect("mdBook script should run");

        let dcl = rt.dispatch_dom_content_loaded(&mut doc.dom);
        assert!(dcl.dom_dirty);
        doc.dom.validate_invariants().unwrap();

        let chapter_link = css::query_selector(&doc.dom, NodeId::ROOT, ".chapter a").unwrap();
        assert_eq!(
            crate::helpers::collect_text_content(&doc.dom, chapter_link),
            "Getting Started"
        );

        let toggle = css::query_selector(&doc.dom, NodeId::ROOT, "#sidebar-toggle").unwrap();
        let click_res = rt.dispatch_click(&mut doc.dom, toggle);
        assert!(click_res.dom_dirty);
        let body = css::query_selector(&doc.dom, NodeId::ROOT, "body").unwrap();
        assert_eq!(doc.dom.attr_class(body), Some("sidebar-hidden"));
        let scrollbox = css::query_selector(&doc.dom, NodeId::ROOT, "mdbook-sidebar-scrollbox").unwrap();
        assert_eq!(doc.dom.attr(scrollbox, "data-upgraded"), Some("1"));
    }

    #[test]
    fn wave2_cookies_timers_selection_and_window_globals() {
        let mut doc = parse_html(
            "<!doctype html><html><body><div id=\"parent\"><input id=\"inp\" value=\"hello\"></div></body></html>",
        );
        let mut rt = JsRuntime::new("https://example.org/test", 1280.0, 720.0);
        rt.exec_script(
            &mut doc.dom,
            r#"
            document.cookie = "theme=dark; path=/";
            document.cookie = "session=abc; max-age=3600";
            document.cookie = "temp=1";
            document.cookie = "temp=0; max-age=0";

            const inp = document.getElementById("inp");
            inp.setSelectionRange(5, 5);
            const selLen = inp.selectionEnd;

            document.write("<!-- noop -->");
            const hasLink = typeof HTMLLinkElement === "function";
            const sameDoc = top.document === parent.document && self.document === document;

            let fired = "";
            const t1 = setTimeout(() => { fired += "t1,"; }, 0);
            const t2 = setTimeout(() => { fired += "t2,"; }, 0);
            clearTimeout(t1);
            const i1 = setInterval(() => { fired += "i1,"; }, 10);
            clearInterval(i1);

            const div = document.getElementById("parent");
            let bubbled = "";
            div.addEventListener("click", () => { bubbled += "parent"; });
            inp.addEventListener("click", () => { bubbled += "inp->"; });

            div.setAttribute("data-out", `${document.cookie}|${selLen}|${hasLink}|${sameDoc}`);
            window.__testVal = 42;
            function syncClick() { div.setAttribute("data-click", `${fired}|${bubbled}`); }
            "#,
        )
        .expect("wave2 script should execute without errors");

        let inp = css::query_selector(&doc.dom, NodeId::ROOT, "#inp").unwrap();
        rt.dispatch_click(&mut doc.dom, inp);
        rt.exec_script(&mut doc.dom, "syncClick(); if (window.__testVal !== 42) throw 'bad window prop';").unwrap();

        let div = css::query_selector(&doc.dom, NodeId::ROOT, "#parent").unwrap();
        assert_eq!(
            doc.dom.attr(div, "data-out"),
            Some("theme=dark; session=abc|5|true|true")
        );
        assert_eq!(doc.dom.attr(div, "data-click"), Some("t2,|inp->parent"));
    }

    #[test]
    fn wave3_in_operator_style_read_write_and_stop_propagation() {
        let mut doc = parse_html(
            "<!doctype html><html><body><div id=\"outer\"><button id=\"btn\">Go</button></div></body></html>",
        );
        let mut rt = JsRuntime::new("https://example.org/", 1280.0, 720.0);
        rt.exec_script(
            &mut doc.dom,
            r#"
            const hasQS = "querySelector" in document;
            const hasLS = "localStorage" in window;
            console.warn("wave3-warn");
            console.error("wave3-err");

            const outer = document.getElementById("outer");
            const btn = document.getElementById("btn");
            btn.style.color = "red";
            const clr = btn.style.color;

            const span = document.createElement("span");
            outer.appendChild(span);
            const hasChildBefore = outer.children.length;
            outer.removeChild(span);
            const hasChildAfter = outer.children.length;

            let log = "";
            outer.addEventListener("click", (e) => { log += "outer:" + (e.currentTarget === outer); });
            btn.addEventListener("click", (e) => {
                log += "btn:" + (e.target === btn);
                e.stopPropagation();
            });

            outer.setAttribute("data-w3", `${hasQS}|${hasLS}|${clr}|${hasChildBefore}|${hasChildAfter}`);
            function syncLog() { outer.setAttribute("data-log", log); }
            "#,
        )
        .expect("wave3 script should execute cleanly");

        let btn = css::query_selector(&doc.dom, NodeId::ROOT, "#btn").unwrap();
        rt.dispatch_click(&mut doc.dom, btn);
        rt.exec_script(&mut doc.dom, "syncLog();").unwrap();

        let outer = css::query_selector(&doc.dom, NodeId::ROOT, "#outer").unwrap();
        assert_eq!(doc.dom.attr(outer, "data-w3"), Some("true|true|red|2|1"));
        assert_eq!(doc.dom.attr(outer, "data-log"), Some("btn:true"));
    }
}
