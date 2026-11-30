//! `js-bridge` — Zero-wrapper `pjs::HostEnv` bridge over `core_arena::DomArena`
//! and public JS runtime API for `pbrowser`.

pub mod canvas2d;
pub mod dom_extras;
pub mod fetch;
pub mod handles;
pub mod helpers;
pub mod host;
pub mod observers;

use core_arena::{DomArena, NodeId};
use pjs::{DefaultHostEnv, HostContext, HostEnv, HostHandle, JsError, NativeFnId, Value, Vm};

use crate::handles::{
    CUSTOM_ELEMENTS_HANDLE, DOCUMENT_HANDLE, HISTORY_HANDLE, HandleKind, LOCAL_STORAGE_HANDLE,
    LOCATION_HANDLE, NAVIGATOR_HANDLE, WINDOW_HANDLE,
};
use crate::helpers::{eval_match_media, LocationState};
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
            "dispatchEvent",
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
            "__pbrowser_xhr_send",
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
            "class EventTarget {\n\
                 constructor() {\n\
                     this._listeners = {};\n\
                 }\n\
                 addEventListener(type, fn, opts) {\n\
                     if (typeof fn !== 'function') return;\n\
                     let t = String(type);\n\
                     if (!this._listeners) this._listeners = {};\n\
                     if (!this._listeners[t]) this._listeners[t] = [];\n\
                     let list = this._listeners[t];\n\
                     for (let i = 0; i < list.length; i++) {\n\
                         if (list[i].fn === fn) return;\n\
                     }\n\
                     let once = !!(opts && typeof opts === 'object' && opts.once);\n\
                     list.push({ fn: fn, once: once });\n\
                 }\n\
                 removeEventListener(type, fn) {\n\
                     if (!this._listeners) return;\n\
                     let t = String(type);\n\
                     let list = this._listeners[t];\n\
                     if (!list) return;\n\
                     this._listeners[t] = list.filter(e => e.fn !== fn);\n\
                 }\n\
                 dispatchEvent(ev) {\n\
                     if (!ev || typeof ev !== 'object') return true;\n\
                     let t = String(ev.type || '');\n\
                     ev.target = this;\n\
                     ev.currentTarget = this;\n\
                     let list = (this._listeners && this._listeners[t]) ? this._listeners[t].slice() : [];\n\
                     for (let i = 0; i < list.length; i++) {\n\
                         let entry = list[i];\n\
                         if (entry.once) this.removeEventListener(t, entry.fn);\n\
                         entry.fn.call(this, ev);\n\
                         if (ev._immediatePropagationStopped) break;\n\
                     }\n\
                     if (!ev._immediatePropagationStopped) {\n\
                         let onHandler = this['on' + t];\n\
                         if (typeof onHandler === 'function') onHandler.call(this, ev);\n\
                     }\n\
                     return !ev.defaultPrevented;\n\
                 }\n\
             }\n\
             class Node extends EventTarget {\n\
                 contains(other) {\n\
                     if (!other) return false;\n\
                     return this === other;\n\
                 }\n\
             }\n\
             class Element extends Node {\n\
                 constructor() {\n\
                     super();\n\
                     this._attrs = {};\n\
                     this.children = [];\n\
                     this.childNodes = [];\n\
                     this.clientWidth = 0;\n\
                     this.clientHeight = 0;\n\
                     this.offsetWidth = 0;\n\
                     this.offsetHeight = 0;\n\
                     this.offsetTop = 0;\n\
                     this.offsetLeft = 0;\n\
                     this.scrollWidth = 0;\n\
                     this.scrollHeight = 0;\n\
                     this.scrollTop = 0;\n\
                     this.scrollLeft = 0;\n\
                 }\n\
                 getAttribute(name) {\n\
                     if (name === null || name === undefined) return null;\n\
                     let n = String(name).toLowerCase();\n\
                     let val = this._attrs ? this._attrs[n] : undefined;\n\
                     return val !== undefined ? val : null;\n\
                 }\n\
                 hasAttribute(name) {\n\
                     if (name === null || name === undefined) return false;\n\
                     let n = String(name).toLowerCase();\n\
                     return this._attrs ? (n in this._attrs) : false;\n\
                 }\n\
                 setAttribute(name, val) {\n\
                     if (name === null || name === undefined) return;\n\
                     let n = String(name).toLowerCase();\n\
                     if (!this._attrs) this._attrs = {};\n\
                     this._attrs[n] = String(val);\n\
                 }\n\
                 removeAttribute(name) {\n\
                     if (name === null || name === undefined) return;\n\
                     let n = String(name).toLowerCase();\n\
                     if (this._attrs) delete this._attrs[n];\n\
                 }\n\
                 toggleAttribute(name, force) {\n\
                     if (name === null || name === undefined) return false;\n\
                     let n = String(name).toLowerCase();\n\
                     let exists = this.hasAttribute(n);\n\
                     let shouldAdd = force !== undefined ? !!force : !exists;\n\
                     if (shouldAdd) {\n\
                         this.setAttribute(n, '');\n\
                         return true;\n\
                     } else {\n\
                         this.removeAttribute(n);\n\
                         return false;\n\
                     }\n\
                 }\n\
                 hasAttributes() {\n\
                     if (!this._attrs) return false;\n\
                     return Object.keys(this._attrs).length > 0;\n\
                 }\n\
                 getAttributeNames() {\n\
                     if (!this._attrs) return [];\n\
                     return Object.keys(this._attrs);\n\
                 }\n\
                 getBoundingClientRect() {\n\
                     return { top: 0, left: 0, right: 0, bottom: 0, width: 0, height: 0, x: 0, y: 0 };\n\
                 }\n\
                 matches() { return false; }\n\
                 closest() { return null; }\n\
                 querySelector() { return null; }\n\
                 querySelectorAll() { return []; }\n\
                 getElementsByTagName() { return []; }\n\
                 getElementsByClassName() { return []; }\n\
             }\n\
             class HTMLElement extends Element {\n\
                 constructor() {\n\
                     super();\n\
                     this.style = {};\n\
                     this.dataset = {};\n\
                 }\n\
                 focus() {}\n\
                 blur() {}\n\
                 click() {}\n\
                 getContext(type) {\n\
                     if (type === '2d') return new CanvasRenderingContext2D(this.width || 300, this.height || 150);\n\
                     return null;\n\
                 }\n\
             }\n\
             class HTMLLinkElement extends HTMLElement {\n\
                 constructor() {\n\
                     super();\n\
                     this.rel = '';\n\
                     this.href = '';\n\
                 }\n\
             }\n\
             class HTMLScriptElement extends HTMLElement {\n\
                 constructor() {\n\
                     super();\n\
                     this.src = '';\n\
                     this.type = '';\n\
                 }\n\
             }\n\
             class HTMLInputElement extends HTMLElement {\n\
                 constructor() {\n\
                     super();\n\
                     this.value = '';\n\
                     this.checked = false;\n\
                     this.disabled = false;\n\
                     this.selectionStart = 0;\n\
                     this.selectionEnd = 0;\n\
                 }\n\
                 setSelectionRange(start, end) {\n\
                     this.selectionStart = start;\n\
                     this.selectionEnd = end;\n\
                 }\n\
                 select() {}\n\
             }\n\
             class HTMLDivElement extends HTMLElement {}\n\
             class HTMLSpanElement extends HTMLElement {}\n\
             class HTMLStyleElement extends HTMLElement {}\n\
             class HTMLAnchorElement extends HTMLElement {\n\
                 constructor() {\n\
                     super();\n\
                     this.href = '';\n\
                     this.target = '';\n\
                 }\n\
             }\n\
             class HTMLImageElement extends HTMLElement {\n\
                 constructor(w, h) {\n\
                     super();\n\
                     this.src = '';\n\
                     this.alt = '';\n\
                     if (w !== undefined) this.width = w;\n\
                     if (h !== undefined) this.height = h;\n\
                 }\n\
             }\n\
             class HTMLButtonElement extends HTMLElement {\n\
                 constructor() {\n\
                     super();\n\
                     this.disabled = false;\n\
                 }\n\
             }\n\
             class HTMLFormElement extends HTMLElement {\n\
                 constructor() {\n\
                     super();\n\
                     this.action = '';\n\
                     this.method = 'get';\n\
                 }\n\
                 submit() {}\n\
                 reset() {}\n\
             }\n\
             class HTMLBodyElement extends HTMLElement {}\n\
             class HTMLHeadElement extends HTMLElement {}\n\
             class HTMLHtmlElement extends HTMLElement {}\n\
             class HTMLParagraphElement extends HTMLElement {}\n\
             class HTMLHeadingElement extends HTMLElement {}\n\
             class HTMLUListElement extends HTMLElement {}\n\
             class HTMLOListElement extends HTMLElement {}\n\
             class HTMLLIElement extends HTMLElement {}\n\
             class HTMLTableElement extends HTMLElement {}\n\
             class HTMLTableRowElement extends HTMLElement {}\n\
             class HTMLTableCellElement extends HTMLElement {}\n\
             class HTMLSelectElement extends HTMLElement {}\n\
             class HTMLOptionElement extends HTMLElement {}\n\
             class HTMLTextAreaElement extends HTMLElement {}\n\
             class HTMLIFrameElement extends HTMLElement {}\n\
             class HTMLMetaElement extends HTMLElement {}\n\
             class SVGElement extends Element {}\n\
             class DocumentFragment extends Node {}\n\
             class NodeList {}\n\
             class HTMLCollection {}\n\
             class Image extends HTMLImageElement {\n\
                 constructor(w, h) {\n\
                     super(w, h);\n\
                 }\n\
             }\n\
             class Event {\n\
                 constructor(type, opts) {\n\
                     this.type = String(type);\n\
                     this.bubbles = !!(opts && opts.bubbles);\n\
                     this.cancelable = !!(opts && opts.cancelable);\n\
                     this.defaultPrevented = false;\n\
                     this.target = null;\n\
                     this.currentTarget = null;\n\
                     this._propagationStopped = false;\n\
                     this._immediatePropagationStopped = false;\n\
                 }\n\
                 preventDefault() {\n\
                     if (this.cancelable) this.defaultPrevented = true;\n\
                 }\n\
                 stopPropagation() {\n\
                     this._propagationStopped = true;\n\
                 }\n\
                 stopImmediatePropagation() {\n\
                     this._propagationStopped = true;\n\
                     this._immediatePropagationStopped = true;\n\
                 }\n\
             }\n\
             class CustomEvent extends Event {\n\
                 constructor(type, opts) {\n\
                     super(type, opts);\n\
                     this.detail = (opts && opts.detail !== undefined) ? opts.detail : null;\n\
                 }\n\
             }\n\
             class Date { constructor() {} static now() { return 1700000000000; } getTime() { return 1700000000000; } }\n\
             class MediaQueryList extends EventTarget {\n\
                 constructor(media, matches) {\n\
                     super();\n\
                     this.media = media || '';\n\
                     this.matches = !!matches;\n\
                     this.onchange = null;\n\
                 }\n\
                 addListener(fn) { this.addEventListener('change', fn); }\n\
                 removeListener(fn) { this.removeEventListener('change', fn); }\n\
             }\n\
             class XMLHttpRequest extends EventTarget {\n\
                 constructor() {\n\
                     super();\n\
                     this.UNSENT = 0;\n\
                     this.OPENED = 1;\n\
                     this.HEADERS_RECEIVED = 2;\n\
                     this.LOADING = 3;\n\
                     this.DONE = 4;\n\
                     this.readyState = 0;\n\
                     this.status = 0;\n\
                     this.statusText = '';\n\
                     this.responseURL = '';\n\
                     this.responseText = '';\n\
                     this.response = '';\n\
                     this.responseType = '';\n\
                     this.onreadystatechange = null;\n\
                     this.onload = null;\n\
                     this.onerror = null;\n\
                     this.onloadend = null;\n\
                     this.onabort = null;\n\
                     this._method = 'GET';\n\
                     this._url = '';\n\
                     this._headers = {};\n\
                     this._responseHeaders = {};\n\
                 }\n\
                 open(method, url) {\n\
                     this._method = String(method || 'GET').toUpperCase();\n\
                     this._url = String(url || '');\n\
                     this._headers = {};\n\
                     this._responseHeaders = {};\n\
                     this.status = 0;\n\
                     this.statusText = '';\n\
                     this.responseURL = '';\n\
                     this.responseText = '';\n\
                     this.response = '';\n\
                     this.readyState = 1;\n\
                     this.dispatchEvent(new Event('readystatechange'));\n\
                 }\n\
                 setRequestHeader(k, v) {\n\
                     let key = String(k).toLowerCase();\n\
                     let val = String(v);\n\
                     this._headers[key] = (key in this._headers) ? (this._headers[key] + ', ' + val) : val;\n\
                 }\n\
                 getResponseHeader(name) {\n\
                     if (name === null || name === undefined) return null;\n\
                     let key = String(name).toLowerCase();\n\
                     return (this._responseHeaders && (key in this._responseHeaders)) ? this._responseHeaders[key] : null;\n\
                 }\n\
                 getAllResponseHeaders() {\n\
                     if (!this._responseHeaders) return '';\n\
                     let keys = Object.keys(this._responseHeaders).sort();\n\
                     let out = '';\n\
                     for (let i = 0; i < keys.length; i++) {\n\
                         let k = keys[i];\n\
                         out += k + ': ' + this._responseHeaders[k] + '\\r\\n';\n\
                     }\n\
                     return out;\n\
                 }\n\
                 send(body) {\n\
                     let flatHeaders = [];\n\
                     let keys = Object.keys(this._headers || {});\n\
                     for (let i = 0; i < keys.length; i++) {\n\
                         flatHeaders.push(keys[i]);\n\
                         flatHeaders.push(this._headers[keys[i]]);\n\
                     }\n\
                     let payload = (body === undefined || body === null) ? null : String(body);\n\
                     let res = __pbrowser_xhr_send(this._method, this._url, flatHeaders, payload);\n\
                     if (res && res.ok) {\n\
                         this.status = res.status;\n\
                         this.statusText = res.statusText || '';\n\
                         this.responseURL = res.responseURL || this._url;\n\
                         this._responseHeaders = res.headers || {};\n\
                         this.readyState = 2;\n\
                         this.dispatchEvent(new Event('readystatechange'));\n\
                         this.responseText = res.responseText || '';\n\
                         if (this.responseType === 'json') {\n\
                             try {\n\
                                 this.response = JSON.parse(this.responseText);\n\
                             } catch (e) {\n\
                                 this.response = null;\n\
                             }\n\
                         } else {\n\
                             this.response = this.responseText;\n\
                         }\n\
                         this.readyState = 3;\n\
                         this.dispatchEvent(new Event('readystatechange'));\n\
                         this.readyState = 4;\n\
                         this.dispatchEvent(new Event('readystatechange'));\n\
                         this.dispatchEvent(new Event('load'));\n\
                         this.dispatchEvent(new Event('loadend'));\n\
                     } else {\n\
                         this.status = 0;\n\
                         this.statusText = '';\n\
                         this.responseText = '';\n\
                         this.response = '';\n\
                         this.readyState = 4;\n\
                         this.dispatchEvent(new Event('readystatechange'));\n\
                         this.dispatchEvent(new Event('error'));\n\
                         this.dispatchEvent(new Event('loadend'));\n\
                     }\n\
                 }\n\
                 abort() {\n\
                     this.readyState = 0;\n\
                     this.dispatchEvent(new Event('abort'));\n\
                 }\n\
             }\n\
             XMLHttpRequest.UNSENT = 0;\n\
             XMLHttpRequest.OPENED = 1;\n\
             XMLHttpRequest.HEADERS_RECEIVED = 2;\n\
             XMLHttpRequest.LOADING = 3;\n\
             XMLHttpRequest.DONE = 4;\n\
             class Headers {\n\
                 constructor(init) {\n\
                     this._map = {};\n\
                     if (init && typeof init === 'object') {\n\
                         for (let k in init) { this.set(k, init[k]); }\n\
                     }\n\
                 }\n\
                 get(name) { let k = String(name).toLowerCase(); return (k in this._map) ? this._map[k] : null; }\n\
                 set(name, value) { this._map[String(name).toLowerCase()] = String(value); }\n\
                 append(name, value) {\n\
                     let k = String(name).toLowerCase();\n\
                     this._map[k] = (k in this._map) ? (this._map[k] + ', ' + String(value)) : String(value);\n\
                 }\n\
                 has(name) { return String(name).toLowerCase() in this._map; }\n\
                 delete(name) { delete this._map[String(name).toLowerCase()]; }\n\
             }\n\
             class Request {\n\
                 constructor(url, init) {\n\
                     this.url = String(url);\n\
                     this.method = (init && init.method) ? String(init.method).toUpperCase() : 'GET';\n\
                     this.headers = new Headers(init && init.headers);\n\
                     this.body = (init && init.body !== undefined) ? init.body : null;\n\
                 }\n\
             }\n\
             class Response {\n\
                 constructor(body, init) {\n\
                     this._body = (body !== undefined && body !== null) ? String(body) : '';\n\
                     this.status = (init && init.status !== undefined) ? init.status : 200;\n\
                     this.statusText = (init && init.statusText !== undefined) ? String(init.statusText) : 'OK';\n\
                     this.ok = this.status >= 200 && this.status <= 299;\n\
                     this.headers = new Headers(init && init.headers);\n\
                     this.bodyUsed = false;\n\
                 }\n\
                 text() {\n\
                     if (this.bodyUsed) return Promise.reject(new TypeError('Body already used'));\n\
                     this.bodyUsed = true;\n\
                     return Promise.resolve(this._body);\n\
                 }\n\
                 json() {\n\
                     return this.text().then(t => JSON.parse(t));\n\
                 }\n\
             }\n\
             function fetch(input, init) {\n\
                 let url = (input instanceof Request) ? input.url : String(input);\n\
                 return Promise.resolve(new Response('', { status: 200, statusText: 'OK', headers: { 'x-url': url } }));\n\
             }\n\
             class CanvasRenderingContext2D {\n\
                 constructor(w, h) {\n\
                     this.width = w || 300;\n\
                     this.height = h || 150;\n\
                     this.fillStyle = '#000000';\n\
                     this.strokeStyle = '#000000';\n\
                 }\n\
                 fillRect() {}\n\
                 clearRect() {}\n\
                 strokeRect() {}\n\
                 beginPath() {}\n\
                 moveTo() {}\n\
                 lineTo() {}\n\
                 stroke() {}\n\
                 fill() {}\n\
                 arc() {}\n\
             }\n\
             class MutationObserver {\n\
                 constructor(cb) { this._cb = cb; }\n\
                 observe() {}\n\
                 disconnect() {}\n\
                 takeRecords() { return []; }\n\
             }\n\
             class ResizeObserver {\n\
                 constructor(cb) { this._cb = cb; }\n\
                 observe() {}\n\
                 unobserve() {}\n\
                 disconnect() {}\n\
             }\n\
             class IntersectionObserver {\n\
                 constructor(cb, opts) { this._cb = cb; this._opts = opts || {}; }\n\
                 observe() {}\n\
                 unobserve() {}\n\
                 disconnect() {}\n\
                 takeRecords() { return []; }\n\
             }\n\
             class Range {\n\
                 constructor() {\n\
                     this.startContainer = null;\n\
                     this.startOffset = 0;\n\
                     this.endContainer = null;\n\
                     this.endOffset = 0;\n\
                     this.collapsed = true;\n\
                     this.commonAncestorContainer = null;\n\
                 }\n\
                 setStart(n, o) {\n\
                     this.startContainer = n;\n\
                     this.startOffset = o || 0;\n\
                     this.commonAncestorContainer = n;\n\
                     this.collapsed = (this.startContainer === this.endContainer && this.startOffset === this.endOffset);\n\
                 }\n\
                 setEnd(n, o) {\n\
                     this.endContainer = n;\n\
                     this.endOffset = o || 0;\n\
                     if (!this.commonAncestorContainer) this.commonAncestorContainer = n;\n\
                     this.collapsed = (this.startContainer === this.endContainer && this.startOffset === this.endOffset);\n\
                 }\n\
                 setStartBefore(n) { this.setStart(n ? n.parentNode : null, 0); }\n\
                 setStartAfter(n) { this.setStart(n ? n.parentNode : null, 0); }\n\
                 setEndBefore(n) { this.setEnd(n ? n.parentNode : null, 0); }\n\
                 setEndAfter(n) { this.setEnd(n ? n.parentNode : null, 0); }\n\
                 collapse(toStart) {\n\
                     if (toStart) {\n\
                         this.endContainer = this.startContainer;\n\
                         this.endOffset = this.startOffset;\n\
                     } else {\n\
                         this.startContainer = this.endContainer;\n\
                         this.startOffset = this.endOffset;\n\
                     }\n\
                     this.collapsed = true;\n\
                 }\n\
                 selectNode(n) {\n\
                     this.startContainer = n;\n\
                     this.startOffset = 0;\n\
                     this.endContainer = n;\n\
                     this.endOffset = 1;\n\
                     this.commonAncestorContainer = n;\n\
                     this.collapsed = false;\n\
                 }\n\
                 selectNodeContents(n) {\n\
                     this.startContainer = n;\n\
                     this.startOffset = 0;\n\
                     this.endContainer = n;\n\
                     this.endOffset = (n && n.childNodes) ? n.childNodes.length : 0;\n\
                     this.commonAncestorContainer = n;\n\
                     this.collapsed = (this.startOffset === this.endOffset);\n\
                 }\n\
                 cloneRange() {\n\
                     let r = new Range();\n\
                     r.startContainer = this.startContainer;\n\
                     r.startOffset = this.startOffset;\n\
                     r.endContainer = this.endContainer;\n\
                     r.endOffset = this.endOffset;\n\
                     r.collapsed = this.collapsed;\n\
                     r.commonAncestorContainer = this.commonAncestorContainer;\n\
                     return r;\n\
                 }\n\
                 createContextualFragment(html) {\n\
                     let frag = document.createDocumentFragment();\n\
                     frag.innerHTML = (html === null || html === undefined) ? '' : String(html);\n\
                     return frag;\n\
                 }\n\
                 getBoundingClientRect() {\n\
                     if (this.startContainer && typeof this.startContainer.getBoundingClientRect === 'function') {\n\
                         return this.startContainer.getBoundingClientRect();\n\
                     }\n\
                     return { top: 0, left: 0, right: 0, bottom: 0, width: 0, height: 0, x: 0, y: 0 };\n\
                 }\n\
                 getClientRects() {\n\
                     return [this.getBoundingClientRect()];\n\
                 }\n\
                 deleteContents() {}\n\
                 extractContents() { return document.createDocumentFragment(); }\n\
                 insertNode() {}\n\
                 toString() { return ''; }\n\
             }\n\
             class Selection {\n\
                 constructor() { this._ranges = []; this.rangeCount = 0; this.isCollapsed = true; this.anchorNode = null; this.anchorOffset = 0; this.focusNode = null; this.focusOffset = 0; }\n\
                 _sync() { this.rangeCount = this._ranges.length; this.isCollapsed = this._ranges.length === 0 || this._ranges[0].collapsed; }\n\
                 getRangeAt(i) { return this._ranges[i] || null; }\n\
                 addRange(r) { this._ranges.push(r); this._sync(); }\n\
                 removeRange(r) { this._ranges = this._ranges.filter(x => x !== r); this._sync(); }\n\
                 removeAllRanges() { this._ranges = []; this._sync(); }\n\
                 collapse(n, o) { this._ranges = []; this.anchorNode = n; this.anchorOffset = o || 0; this.focusNode = n; this.focusOffset = o || 0; this._sync(); }\n\
                 selectAllChildren(n) { let r = new Range(); r.selectNodeContents(n); this._ranges = [r]; this._sync(); }\n\
                 toString() { return ''; }\n\
             }\n\
             function getSelection() { return new Selection(); }\n\
             function __parseUrl(raw) {\n\
                 let s = String(raw).trim();\n\
                 let hash = '';\n\
                 let hashIdx = s.indexOf('#');\n\
                 if (hashIdx >= 0) {\n\
                     hash = s.slice(hashIdx);\n\
                     s = s.slice(0, hashIdx);\n\
                 }\n\
                 let search = '';\n\
                 let qIdx = s.indexOf('?');\n\
                 if (qIdx >= 0) {\n\
                     search = s.slice(qIdx);\n\
                     s = s.slice(0, qIdx);\n\
                 }\n\
                 let colonIdx = s.indexOf(':');\n\
                 if (colonIdx <= 0) {\n\
                     throw new TypeError('Invalid URL: missing scheme');\n\
                 }\n\
                 let protocol = s.slice(0, colonIdx + 1).toLowerCase();\n\
                 let rest = s.slice(colonIdx + 1);\n\
                 let host = '';\n\
                 let hostname = '';\n\
                 let port = '';\n\
                 let pathname = '/';\n\
                 let origin = 'null';\n\
                 if (rest.startsWith('//')) {\n\
                     rest = rest.slice(2);\n\
                     let slashIdx = rest.indexOf('/');\n\
                     let hostPart = slashIdx >= 0 ? rest.slice(0, slashIdx) : rest;\n\
                     pathname = slashIdx >= 0 ? rest.slice(slashIdx) : '/';\n\
                     let atIdx = hostPart.indexOf('@');\n\
                     if (atIdx >= 0) {\n\
                         hostPart = hostPart.slice(atIdx + 1);\n\
                     }\n\
                     let cIdx = hostPart.indexOf(':');\n\
                     if (cIdx >= 0) {\n\
                         hostname = hostPart.slice(0, cIdx).toLowerCase();\n\
                         port = hostPart.slice(cIdx + 1);\n\
                         host = hostname + (port ? (':' + port) : '');\n\
                     } else {\n\
                         hostname = hostPart.toLowerCase();\n\
                         port = '';\n\
                         host = hostname;\n\
                     }\n\
                     origin = protocol + '//' + host;\n\
                 } else {\n\
                     pathname = rest;\n\
                     origin = 'null';\n\
                 }\n\
                 if (!pathname.startsWith('/') && (protocol === 'http:' || protocol === 'https:' || protocol === 'file:')) {\n\
                     pathname = '/' + pathname;\n\
                 }\n\
                 let originPart = origin !== 'null' ? origin : protocol;\n\
                 let href = originPart + pathname + search + hash;\n\
                 return {\n\
                     href: href,\n\
                     protocol: protocol,\n\
                     host: host,\n\
                     hostname: hostname,\n\
                     port: port,\n\
                     pathname: pathname,\n\
                     search: search,\n\
                     hash: hash,\n\
                     origin: origin\n\
                 };\n\
             }\n\
             function __resolveUrl(rel, base) {\n\
                 let r = String(rel).trim();\n\
                 let schemeColon = r.indexOf(':');\n\
                 let slashIdx = r.indexOf('/');\n\
                 if (schemeColon > 0 && (slashIdx < 0 || schemeColon < slashIdx)) {\n\
                     return r;\n\
                 }\n\
                 if (base === undefined || base === null) {\n\
                     throw new TypeError('Invalid URL: relative URL without base');\n\
                 }\n\
                 let b = (typeof base === 'object' && base && base.href) ? base : __parseUrl(base);\n\
                 if (r.startsWith('//')) {\n\
                     return b.protocol + r;\n\
                 }\n\
                 if (r.startsWith('/')) {\n\
                     return b.origin + r;\n\
                 }\n\
                 if (r.startsWith('?')) {\n\
                     return b.origin + b.pathname + r;\n\
                 }\n\
                 if (r.startsWith('#')) {\n\
                     return b.origin + b.pathname + b.search + r;\n\
                 }\n\
                 let bp = b.pathname;\n\
                 let dir = '/';\n\
                 if (bp.indexOf('/') >= 0) {\n\
                     let slashParts = bp.split('/');\n\
                     slashParts.pop();\n\
                     dir = slashParts.join('/') + '/';\n\
                 }\n\
                 let combined = dir + r;\n\
                 let parts = combined.split('/');\n\
                 let stack = [];\n\
                 for (let i = 0; i < parts.length; i++) {\n\
                     let p = parts[i];\n\
                     if (p === '.' || (p === '' && i > 0 && i < parts.length - 1)) {\n\
                         continue;\n\
                     }\n\
                     if (p === '..') {\n\
                         if (stack.length > 1) {\n\
                             stack.pop();\n\
                         }\n\
                     } else {\n\
                         stack.push(p);\n\
                     }\n\
                 }\n\
                 let norm = stack.join('/');\n\
                 if (!norm.startsWith('/')) {\n\
                     norm = '/' + norm;\n\
                 }\n\
                 return b.origin + norm;\n\
             }\n\
             class URLSearchParams {\n\
                 constructor(init, urlRef) {\n\
                     this._entries = [];\n\
                     this._url = urlRef || null;\n\
                     if (typeof init === 'string') {\n\
                         let s = init.startsWith('?') ? init.slice(1) : init;\n\
                         if (s.length > 0) {\n\
                             let pairs = s.split('&');\n\
                             for (let i = 0; i < pairs.length; i++) {\n\
                                 let p = pairs[i];\n\
                                 if (p.length === 0) continue;\n\
                                 let eq = p.indexOf('=');\n\
                                 let k = '';\n\
                                 let v = '';\n\
                                 if (eq >= 0) {\n\
                                     k = decodeURIComponent(p.slice(0, eq).split('+').join(' '));\n\
                                     v = decodeURIComponent(p.slice(eq + 1).split('+').join(' '));\n\
                                 } else {\n\
                                     k = decodeURIComponent(p.split('+').join(' '));\n\
                                     v = '';\n\
                                 }\n\
                                 this._entries.push([k, v]);\n\
                             }\n\
                         }\n\
                     } else if (init && typeof init === 'object') {\n\
                         if (init._entries) {\n\
                             let src = init._entries;\n\
                             for (let i = 0; i < src.length; i++) {\n\
                                 this._entries.push([src[i][0], src[i][1]]);\n\
                             }\n\
                         } else if (Array.isArray(init)) {\n\
                             for (let i = 0; i < init.length; i++) {\n\
                                 let pair = init[i];\n\
                                 this._entries.push([String(pair[0]), String(pair[1])]);\n\
                             }\n\
                         } else {\n\
                             let keys = Object.keys(init);\n\
                             for (let i = 0; i < keys.length; i++) {\n\
                                 let k = keys[i];\n\
                                 this._entries.push([k, String(init[k])]);\n\
                             }\n\
                         }\n\
                     }\n\
                 }\n\
                 get(name) {\n\
                     let key = String(name);\n\
                     for (let i = 0; i < this._entries.length; i++) {\n\
                         if (this._entries[i][0] === key) {\n\
                             return this._entries[i][1];\n\
                         }\n\
                     }\n\
                     return null;\n\
                 }\n\
                 getAll(name) {\n\
                     let key = String(name);\n\
                     let res = [];\n\
                     for (let i = 0; i < this._entries.length; i++) {\n\
                         if (this._entries[i][0] === key) {\n\
                             res.push(this._entries[i][1]);\n\
                         }\n\
                     }\n\
                     return res;\n\
                 }\n\
                 has(name) {\n\
                     let key = String(name);\n\
                     for (let i = 0; i < this._entries.length; i++) {\n\
                         if (this._entries[i][0] === key) {\n\
                             return true;\n\
                         }\n\
                     }\n\
                     return false;\n\
                 }\n\
                 set(name, value) {\n\
                     let key = String(name);\n\
                     let val = String(value);\n\
                     let found = false;\n\
                     let next = [];\n\
                     for (let i = 0; i < this._entries.length; i++) {\n\
                         if (this._entries[i][0] === key) {\n\
                             if (!found) {\n\
                                 next.push([key, val]);\n\
                                 found = true;\n\
                             }\n\
                         } else {\n\
                             next.push(this._entries[i]);\n\
                         }\n\
                     }\n\
                     if (!found) {\n\
                         next.push([key, val]);\n\
                     }\n\
                     this._entries = next;\n\
                     this._sync();\n\
                 }\n\
                 append(name, value) {\n\
                     this._entries.push([String(name), String(value)]);\n\
                     this._sync();\n\
                 }\n\
                 delete(name) {\n\
                     let key = String(name);\n\
                     let next = [];\n\
                     for (let i = 0; i < this._entries.length; i++) {\n\
                         if (this._entries[i][0] !== key) {\n\
                             next.push(this._entries[i]);\n\
                         }\n\
                     }\n\
                     this._entries = next;\n\
                     this._sync();\n\
                 }\n\
                 toString() {\n\
                     let parts = [];\n\
                     for (let i = 0; i < this._entries.length; i++) {\n\
                         let k = encodeURIComponent(this._entries[i][0]);\n\
                         let v = encodeURIComponent(this._entries[i][1]);\n\
                         parts.push(k + '=' + v);\n\
                     }\n\
                     return parts.join('&');\n\
                 }\n\
                 _sync() {\n\
                     if (this._url) {\n\
                         let qs = this.toString();\n\
                         this._url.search = qs.length > 0 ? ('?' + qs) : '';\n\
                         this._url._updateHref();\n\
                     }\n\
                 }\n\
             }\n\
             class URL {\n\
                 constructor(url, base) {\n\
                     if (url === undefined || url === null) {\n\
                         throw new TypeError(\"Failed to construct 'URL': Invalid URL\");\n\
                     }\n\
                     let full = String(url);\n\
                     if (base !== undefined && base !== null) {\n\
                         full = __resolveUrl(full, base);\n\
                     }\n\
                     let parsed = __parseUrl(full);\n\
                     this.href = parsed.href;\n\
                     this.origin = parsed.origin;\n\
                     this.protocol = parsed.protocol;\n\
                     this.host = parsed.host;\n\
                     this.hostname = parsed.hostname;\n\
                     this.port = parsed.port;\n\
                     this.pathname = parsed.pathname;\n\
                     this.search = parsed.search;\n\
                     this.hash = parsed.hash;\n\
                     this.searchParams = new URLSearchParams(this.search, this);\n\
                 }\n\
                 _updateHref() {\n\
                     let originPart = this.origin !== 'null' ? this.origin : this.protocol;\n\
                     this.href = originPart + this.pathname + this.search + this.hash;\n\
                 }\n\
                 toString() {\n\
                     return this.href;\n\
                 }\n\
                 toJSON() {\n\
                     return this.href;\n\
                 }\n\
                 static createObjectURL() {\n\
                     return 'blob:pbrowser/' + Math.random().toString(36).slice(2);\n\
                 }\n\
                 static revokeObjectURL() {}\n\
             }\n\
             function __getConnected(Ctor) { return (Ctor && Ctor.prototype) ? Ctor.prototype.connectedCallback : undefined; }",
            &mut init_host,
        );

        let mut state = HostState::new(url, viewport_w, viewport_h);
        if let Ok(proto_val) = vm.eval("Range.prototype", &mut init_host) {
            state.range_proto = proto_val.as_object();
        }
        let window_exposed_globals = [
            "EventTarget", "Node", "Element", "HTMLElement", "HTMLLinkElement",
            "HTMLScriptElement", "HTMLInputElement", "HTMLDivElement", "HTMLSpanElement",
            "HTMLStyleElement", "HTMLAnchorElement", "HTMLImageElement", "HTMLButtonElement",
            "HTMLFormElement", "HTMLBodyElement", "HTMLHeadElement", "HTMLHtmlElement",
            "HTMLParagraphElement", "HTMLHeadingElement", "HTMLUListElement", "HTMLOListElement",
            "HTMLLIElement", "HTMLTableElement", "HTMLTableRowElement", "HTMLTableCellElement",
            "HTMLSelectElement", "HTMLOptionElement", "HTMLTextAreaElement", "HTMLIFrameElement",
            "HTMLMetaElement", "SVGElement", "DocumentFragment", "NodeList", "HTMLCollection",
            "Image", "Event", "CustomEvent", "Date", "MediaQueryList", "XMLHttpRequest",
            "Headers", "Request", "Response", "fetch", "CanvasRenderingContext2D",
            "MutationObserver", "ResizeObserver", "IntersectionObserver", "Range",
            "Selection", "getSelection", "URL", "URLSearchParams", "console",
        ];
        for &name in &window_exposed_globals {
            if let Some(val) = vm.get_global(name) {
                state.window_props.insert(name.to_string(), val);
            }
        }

        Self {
            vm,
            state,
            native_window_methods,
        }
    }

    /// Updates viewport dimensions exposed via `window.innerWidth` / `innerHeight` / `matchMedia`.
    pub fn set_viewport(&mut self, width: f32, height: f32) {
        self.state.viewport_w = width;
        self.state.viewport_h = height;
        for mq in &mut self.state.media_queries {
            mq.matches = eval_match_media(&mq.media, width, height);
        }
        self.vm.set_global("innerWidth", Value::from_number(width as f64));
        self.vm.set_global("innerHeight", Value::from_number(height as f64));
    }

    /// Evaluates a script against `dom`, draining any queued upgrades, dispatches, and micro-timers.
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
        self.drain_dispatches(dom);
        self.drain_timers(dom);
        self.drain_dispatches(dom);
        res
    }

    /// Sets the currently executing `<script>` element exposed as `document.currentScript`.
    pub fn set_current_script(&mut self, node: Option<NodeId>) {
        self.state.current_script = node.map(|nid| self.state.nodes.intern(nid));
    }

    /// Attaches a shared `net::NetClient` (with its session `CookieJar`) for `XMLHttpRequest.send()`.
    pub fn set_net_client(&mut self, client: net::NetClient) {
        self.state.net_client = Some(client);
    }

    /// Updates cached layout geometry (`[x, y, w, h]` per `NodeId`) for element geometry getters
    /// (`clientWidth`, `clientHeight`, `offsetWidth`, `offsetHeight`, `scrollWidth`, `scrollHeight`,
    /// `getBoundingClientRect()`).
    pub fn set_layout_geometry(
        &mut self,
        node_rects: &[[f32; 4]],
        content_width: f32,
        content_height: f32,
    ) {
        self.state.layout_rects = node_rects.to_vec();
        self.state.content_width = content_width;
        self.state.content_height = content_height;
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

    /// Seeds `document.cookie` with session cookies from `NetClient`.
    pub fn seed_cookies(&mut self, cookies: &[(String, String)]) {
        self.state.cookies = cookies.to_vec();
    }

    /// Drains any raw `document.cookie = "..."` writes made by JS since the last sync.
    pub fn drain_written_cookies(&mut self) -> Vec<String> {
        std::mem::take(&mut self.state.written_cookies)
    }

    /// Takes any pending URL navigation triggered by `location.href = ...`,
    /// `location.assign(...)`, or `location.replace(...)`.
    pub fn take_pending_navigation(&mut self) -> Option<String> {
        self.state.pending_navigation.take()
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

    fn drain_dispatches(&mut self, dom: &mut DomArena) {
        let mut depth = 0;
        while !self.state.pending_dispatches.is_empty() && depth < 16 {
            depth += 1;
            let dispatches = std::mem::take(&mut self.state.pending_dispatches);
            for disp in dispatches {
                let mut path = vec![disp.target];
                if disp.bubbles {
                    if let Some(HandleKind::Node(sid)) = HandleKind::from_handle(disp.target)
                        && let Some(nid) = self.state.nodes.resolve(sid)
                    {
                        let mut cur = NodeId(dom.parent[nid.index()]);
                        while cur.is_some() {
                            path.push(self.state.nodes.handle_for(cur));
                            cur = NodeId(dom.parent[cur.index()]);
                        }
                        path.push(DOCUMENT_HANDLE);
                        path.push(WINDOW_HANDLE);
                    } else if disp.target == DOCUMENT_HANDLE {
                        path.push(WINDOW_HANDLE);
                    }
                }
                let eid = self.state.events.len() as u32;
                self.state.events.push(EventData {
                    event_type: disp.event_type.clone(),
                    target: disp.target,
                    current_target: disp.target,
                    key: String::new(),
                    key_code: 0,
                    default_prevented: false,
                    propagation_stopped: false,
                });
                self.run_listeners_for_path(dom, eid, disp.event_val, &disp.event_type, &path);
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

            let mut callbacks: Vec<(Value, bool)> = self
                .state
                .listeners
                .iter()
                .filter(|e| e.target == cur_target && e.event_type == event_type)
                .map(|e| (e.callback, e.once))
                .collect();
            if let Some(&on_cb) = self.state.on_handlers.get(&(cur_target, event_type.to_string()))
                && on_cb.is_callable()
            {
                callbacks.push((on_cb, false));
            }

            let this_val = Value::from_host(cur_target);
            for (cb, once) in callbacks {
                if once {
                    self.state.listeners.retain(|e| {
                        !(e.target == cur_target && e.event_type == event_type && e.callback == cb)
                    });
                }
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
        this: Value,
        args: &[Value],
        ctx: &mut HostContext<'_>,
    ) -> Result<Value, JsError> {
        if let Some(&(_, name)) = self.native_window_methods.iter().find(|&&(nid, _)| nid == id) {
            if name == "__pbrowser_xhr_send" {
                return self.inner.handle_xhr_send(args, ctx);
            }
            if let Some(val) = eval_standard_global_fn(name, args, ctx) {
                return Ok(val);
            }
            let atom = ctx.intern(name);
            return self.inner.call_method(WINDOW_HANDLE, atom, args, ctx);
        }
        if (id.0 as usize) < ctx.heap.native_fns.len() {
            let entry = ctx.heap.native_fns[id.0 as usize];
            let name_atom = entry.name;
            let target = this.as_host().unwrap_or(HostHandle(entry.tag));
            return self.inner.call_method(target, name_atom, args, ctx);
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

    #[test]
    fn wave6_match_media_and_media_query_list() {
        let mut doc = parse_html(
            "<!doctype html><html><body><div id=\"out\"></div></body></html>",
        );
        let mut rt = JsRuntime::new("https://docs.rs/crate/tokio", 1280.0, 720.0);
        rt.exec_script(
            &mut doc.dom,
            r#"
            const out = document.getElementById("out");

            // 1. matchMedia basics and properties
            const mqlDark = window.matchMedia("(prefers-color-scheme: dark)");
            const mqlLight = window.matchMedia("(prefers-color-scheme: light)");
            const mqlWide = window.matchMedia("(min-width: 1000px)");
            const mqlNarrow = window.matchMedia("(max-width: 800px)");

            const matchesDark = mqlDark.matches;
            const matchesLight = mqlLight.matches;
            const matchesWide = mqlWide.matches;
            const matchesNarrow = mqlNarrow.matches;
            const mediaStr = mqlDark.media;

            // 2. addListener & removeListener (docs.rs & mdbook pattern)
            let listenerCount = 0;
            const listener = (e) => { listenerCount++; };
            const hasAddListener = typeof mqlDark.addListener === "function";
            const hasIn = "addListener" in mqlDark;
            const hasAddEv = typeof mqlDark.addEventListener === "function";

            mqlDark.addListener(listener);
            mqlDark.removeListener(listener);

            mqlLight.addEventListener("change", listener);
            mqlLight.removeEventListener("change", listener);

            out.setAttribute(
                "data-mql",
                `${matchesDark}|${matchesLight}|${matchesWide}|${matchesNarrow}|${hasAddListener}|${hasIn}|${hasAddEv}|${mediaStr}`
            );
            "#,
        )
        .expect("wave6 matchMedia script should execute without error");

        let out = css::query_selector(&doc.dom, NodeId::ROOT, "#out").unwrap();
        assert_eq!(
            doc.dom.attr(out, "data-mql"),
            Some("false|true|true|false|true|true|true|(prefers-color-scheme: dark)")
        );

        // Resize viewport and verify mql updates dynamically
        rt.set_viewport(600.0, 400.0);
        rt.exec_script(
            &mut doc.dom,
            r#"
            const mqlWide2 = window.matchMedia("(min-width: 1000px)");
            const mqlNarrow2 = window.matchMedia("(max-width: 800px)");
            out.setAttribute("data-resized", `${mqlWide2.matches}|${mqlNarrow2.matches}`);
            "#,
        )
        .unwrap();
        assert_eq!(doc.dom.attr(out, "data-resized"), Some("false|true"));
    }

    #[test]
    fn wave6_url_and_url_search_params() {
        let mut doc = parse_html(
            "<!doctype html><html><body><div id=\"out\"></div></body></html>",
        );
        let mut rt = JsRuntime::new("https://example.com/base/index.html", 1280.0, 720.0);
        rt.exec_script(
            &mut doc.dom,
            r##"
            const out = document.getElementById("out");

            // 1. URLSearchParams parsing & modification
            const sp = new URLSearchParams("?q=rust+lang&page=1&tag=async&tag=tokio");
            const q = sp.get("q");
            const page = sp.get("page");
            const hasTag = sp.has("tag");
            const hasNone = sp.has("missing");
            const tags = sp.getAll("tag").join(",");

            sp.set("page", "2");
            sp.append("sort", "desc");
            sp.delete("q");
            const spStr = sp.toString();

            // 2. Full URL constructor & getters
            const u = new URL("https://user:pass@example.org:8080/path/sub?search=1#frag");
            const href = u.href;
            const origin = u.origin;
            const protocol = u.protocol;
            const host = u.host;
            const hostname = u.hostname;
            const port = u.port;
            const pathname = u.pathname;
            const search = u.search;
            const hash = u.hash;
            const uParam = u.searchParams.get("search");

            // Syncing searchParams -> URL href
            u.searchParams.set("search", "2");
            u.searchParams.append("newk", "val");
            const uHrefAfter = u.href;
            const uSearchAfter = u.search;

            // 3. Relative URL resolution
            const rel1 = new URL("../styles/main.css", "https://example.org/pages/sub/index.html").href;
            const rel2 = new URL("//cdn.example.org/bundle.js", "https://example.org/pages/").href;
            const rel3 = new URL("/root.js", "https://example.org/pages/sub/").href;
            const rel4 = new URL("?q=updated", "https://example.org/search?q=old").href;
            const rel5 = new URL("#section2", "https://example.org/doc#section1").href;

            let invalidCaught = false;
            try {
                new URL("/no-base-relative");
            } catch (e) {
                invalidCaught = true;
            }

            out.setAttribute(
                "data-url",
                `${q}|${page}|${hasTag}|${hasNone}|${tags}|${spStr}|${origin}|${host}|${hostname}|${port}|${pathname}|${search}|${hash}|${uParam}`
            );
            out.setAttribute("data-sync", `${uSearchAfter}|${uHrefAfter}`);
            out.setAttribute("data-rels", `${rel1}|${rel2}|${rel3}|${rel4}|${rel5}|${invalidCaught}`);
            "##,
        )
        .expect("wave6 URL script should execute cleanly");

        let out = css::query_selector(&doc.dom, NodeId::ROOT, "#out").unwrap();
        assert_eq!(
            doc.dom.attr(out, "data-url"),
            Some("rust lang|1|true|false|async,tokio|page=2&tag=async&tag=tokio&sort=desc|https://example.org:8080|example.org:8080|example.org|8080|/path/sub|?search=1|#frag|1")
        );
        assert_eq!(
            doc.dom.attr(out, "data-sync"),
            Some("?search=2&newk=val|https://example.org:8080/path/sub?search=2&newk=val#frag")
        );
        assert_eq!(
            doc.dom.attr(out, "data-rels"),
            Some("https://example.org/pages/styles/main.css|https://cdn.example.org/bundle.js|https://example.org/root.js|https://example.org/search?q=updated|https://example.org/doc#section2|true")
        );
    }

    #[test]
    fn wave6_element_subclasses_and_attribute_null_safety() {
        let mut doc = parse_html(
            "<!doctype html><html><body><div id=\"root\"><input id=\"txt\" value=\"hello\"><a id=\"link\" href=\"https://python.org\">Python</a><script id=\"sc\" type=\"text/javascript\"></script></div></body></html>",
        );
        let mut rt = JsRuntime::new("https://python.org/", 1280.0, 720.0);
        rt.exec_script(
            &mut doc.dom,
            r#"
            const root = document.getElementById("root");
            const link = document.getElementById("link");
            const sc = document.getElementById("sc");
            const txt = document.getElementById("txt");

            // 1. getAttribute & hasAttribute null-safety on DOM element
            const nullAttr = link.getAttribute(null);
            const missingAttr = link.getAttribute("data-nonexistent");
            const hasNull = link.hasAttribute(null);
            const hasMissing = link.hasAttribute("data-nonexistent");
            const hasHref = link.hasAttribute("href");
            const getHref = link.getAttribute("href");

            // toggleAttribute, hasAttributes, getAttributeNames
            const toggledOn = link.toggleAttribute("hidden");
            const hasHidden = link.hasAttribute("hidden");
            const toggledOff = link.toggleAttribute("hidden");
            const hasHiddenAfter = link.hasAttribute("hidden");
            const hasAttrs = link.hasAttributes();
            const attrNames = link.getAttributeNames().join(",");

            // 2. Ladybird idl-handling-of-null-attribute
            const initialType = sc.type;
            sc.type = null;
            const afterNullType = sc.type;

            // 3. Node.contains & document relationships
            const containsChild = root.contains(link);
            const containsSelf = root.contains(root);
            const containsNull = root.contains(null);
            const docContains = document.contains(link);
            const docContainsNull = document.contains(null);
            const sameDoc = link.ownerDocument === document;
            const docOwner = document.ownerDocument;
            const htmlParent = document.documentElement.parentNode === document;

            // 4. cloneNode
            const clone = link.cloneNode(true);
            const cloneHref = clone.getAttribute("href");

            // 5. Element subclasses instantiated directly in JS
            const jsLink = new HTMLLinkElement();
            const jsLinkGetNull = jsLink.getAttribute(null);
            const jsLinkHasNull = jsLink.hasAttribute(null);
            jsLink.setAttribute("rel", "stylesheet");
            const jsLinkRel = jsLink.getAttribute("rel");
            const jsLinkHasRel = jsLink.hasAttribute("rel");
            jsLink.removeAttribute("rel");
            const jsLinkRemoved = jsLink.hasAttribute("rel");

            const img = new Image(100, 200);
            const imgWidth = img.width;
            const imgHeight = img.height;

            const div = new HTMLDivElement();
            div.setAttribute("title", "popup");
            const divTitle = div.getAttribute("title");

            // 6. getComputedStyle null-safety
            const compStyle = window.getComputedStyle(root);
            const compStyleNull = window.getComputedStyle(null);

            root.setAttribute(
                "data-nulls",
                `${nullAttr}|${missingAttr}|${hasNull}|${hasMissing}|${hasHref}|${getHref}`
            );
            root.setAttribute(
                "data-toggle",
                `${toggledOn}|${hasHidden}|${toggledOff}|${hasHiddenAfter}|${hasAttrs}|${attrNames}`
            );
            root.setAttribute("data-idl", `${initialType}|${afterNullType}`);
            root.setAttribute(
                "data-contains",
                `${containsChild}|${containsSelf}|${containsNull}|${docContains}|${docContainsNull}|${sameDoc}|${docOwner}|${htmlParent}|${cloneHref}`
            );
            root.setAttribute(
                "data-subclasses",
                `${jsLinkGetNull}|${jsLinkHasNull}|${jsLinkRel}|${jsLinkHasRel}|${jsLinkRemoved}|${imgWidth}|${imgHeight}|${divTitle}`
            );
            root.setAttribute(
                "data-cs",
                `${typeof compStyle === "object"}|${typeof compStyleNull === "object"}`
            );
            "#,
        )
        .expect("wave6 element subclasses script should execute without errors");

        let root = css::query_selector(&doc.dom, NodeId::ROOT, "#root").unwrap();
        assert_eq!(
            doc.dom.attr(root, "data-nulls"),
            Some("null|null|false|false|true|https://python.org")
        );
        assert_eq!(
            doc.dom.attr(root, "data-toggle"),
            Some("true|true|false|false|true|id,href")
        );
        assert_eq!(doc.dom.attr(root, "data-idl"), Some("text/javascript|null"));
        assert_eq!(
            doc.dom.attr(root, "data-contains"),
            Some("true|true|false|true|false|true|null|true|https://python.org")
        );
        assert_eq!(
            doc.dom.attr(root, "data-subclasses"),
            Some("null|false|stylesheet|true|false|100|200|popup")
        );
        assert_eq!(doc.dom.attr(root, "data-cs"), Some("true|true"));
    }

    #[test]
    fn wave8_webapis_end_to_end() {
        let mut doc = html::parse_html("<!doctype html><html><body><div id='out'></div></body></html>");
        let mut runtime = JsRuntime::new("https://example.com", 1024.0, 768.0);
        runtime
            .exec_script(
                &mut doc.dom,
                r#"
                let h = new Headers({ 'Content-Type': 'application/json' });
                h.append('X-Test', 'a');
                h.append('x-test', 'b');
                let req = new Request('https://example.com/data', { method: 'post' });
                let resp = new Response('{"v":7}', { status: 201 });
                let ctx = new CanvasRenderingContext2D(200, 100);
                ctx.fillStyle = '#ff0000';
                ctx.fillRect(0, 0, 10, 10);
                ctx.beginPath();
                ctx.moveTo(0, 0);
                ctx.lineTo(10, 10);
                ctx.stroke();
                let mo = new MutationObserver(() => {});
                mo.disconnect();
                let ro = new ResizeObserver(() => {});
                ro.disconnect();
                let io = new IntersectionObserver(() => {});
                io.disconnect();
                let sel = getSelection();
                let rng = new Range();
                sel.addRange(rng);
                let out = document.getElementById('out');
                out.setAttribute('data-res', `${h.get('content-type')}|${h.get('X-TEST')}|${req.method}|${resp.ok}|${ctx.width}|${sel.rangeCount}|${typeof fetch}`);
                "#,
            )
            .expect("wave8 webapis script should execute without errors");

        let out = css::query_selector(&doc.dom, NodeId::ROOT, "#out").unwrap();
        assert_eq!(
            doc.dom.attr(out, "data-res"),
            Some("application/json|a, b|POST|true|200|1|function")
        );
    }

    #[test]
    fn event_target_compliance_all_handles() {
        let mut doc = parse_html(
            "<!doctype html><html><body><div id='box'><button id='btn'>Go</button></div></body></html>",
        );
        let mut rt = JsRuntime::new("https://example.com/", 1280.0, 720.0);
        rt.exec_script(
            &mut doc.dom,
            r#"
            const log = [];
            const box = document.getElementById("box");
            const btn = document.getElementById("btn");
            const html = document.documentElement;
            const body = document.body;
            const mql = window.matchMedia("(min-width: 800px)");
            const xhr = new XMLHttpRequest();

            // Verify typeof === "function" and `in` operator on every handle
            const targets = [window, document, html, body, box, mql, xhr];
            const allHaveMethods = targets.every(t =>
                typeof t.addEventListener === "function" &&
                typeof t.removeEventListener === "function" &&
                typeof t.dispatchEvent === "function" &&
                ("addEventListener" in t) &&
                ("removeEventListener" in t) &&
                ("dispatchEvent" in t)
            );

            // Global window.console & window.XMLHttpRequest exposed
            const hasConsole = typeof window.console === "object" && window.console !== null;
            const hasWindowXhr = typeof window.XMLHttpRequest === "function";

            // Event dispatch & removeEventListener on window, document, documentElement, body, element
            const removedFn = () => { log.push("SHOULD_NOT_FIRE"); };
            window.addEventListener("ping", () => { log.push("win"); });
            window.addEventListener("ping", removedFn);
            window.removeEventListener("ping", removedFn);

            document.addEventListener("ping", () => { log.push("doc"); });
            html.addEventListener("ping", () => { log.push("html"); });
            body.addEventListener("ping", () => { log.push("body"); });
            box.addEventListener("ping", () => { log.push("box"); });
            btn.addEventListener("ping", (e) => { log.push("btn:" + e.detail); }, { once: true });

            // Bubbling CustomEvent from btn -> box -> body -> html -> document -> window
            btn.dispatchEvent(new CustomEvent("ping", { bubbles: true, detail: "ok" }));

            // MediaQueryList host handle dispatchEvent
            mql.addEventListener("change", () => { log.push("mql"); });
            mql.dispatchEvent(new Event("change"));

            // XMLHttpRequest (JS EventTarget) synchronous dispatchEvent & removeEventListener
            const xhrRemoved = () => { log.push("XHR_REMOVED"); };
            xhr.addEventListener("custom", (e) => { log.push("xhr:" + e.detail); });
            xhr.addEventListener("custom", xhrRemoved);
            xhr.removeEventListener("custom", xhrRemoved);
            xhr.dispatchEvent(new CustomEvent("custom", { detail: 7 }));

            // Bare global dispatchEvent on window
            window.addEventListener("global-ev", () => { log.push("glob"); });
            dispatchEvent(new Event("global-ev"));

            box.setAttribute("data-meta", `${allHaveMethods}|${hasConsole}|${hasWindowXhr}`);
            function saveLog() { box.setAttribute("data-log", log.join(",")); }
            "#,
        )
        .expect("event target script should execute without errors");

        // Second dispatch on btn verifies `{ once: true }` removed the btn listener
        rt.exec_script(
            &mut doc.dom,
            r#"
            const btn2 = document.getElementById("btn");
            btn2.dispatchEvent(new CustomEvent("ping", { bubbles: false, detail: "second" }));
            "#,
        )
        .unwrap();
        rt.exec_script(&mut doc.dom, "saveLog();").unwrap();

        let box_el = css::query_selector(&doc.dom, NodeId::ROOT, "#box").unwrap();
        assert_eq!(doc.dom.attr(box_el, "data-meta"), Some("true|true|true"));
        assert_eq!(
            doc.dom.attr(box_el, "data-log"),
            Some("xhr:7,btn:ok,box,body,html,doc,win,mql,glob")
        );
    }

    #[test]
    fn element_geometry_and_layout_getters() {
        let mut doc = parse_html(
            r#"<!doctype html><html><body>
                <div id="styled" style="width: 240px; height: 120px;"></div>
                <canvas id="cv" width="300" height="150"></canvas>
                <div id="plain">Hello</div>
            </body></html>"#,
        );
        let mut rt = JsRuntime::new("https://example.com/", 1280.0, 720.0);

        // 1. Before layout runs: fallback geometry (viewport for html/body, inline style/attrs, 0 for plain)
        rt.exec_script(
            &mut doc.dom,
            r#"
            const html = document.documentElement;
            const styled = document.getElementById("styled");
            const cv = document.getElementById("cv");
            const plain = document.getElementById("plain");
            const jsDiv = new HTMLDivElement();

            const hr = html.getBoundingClientRect();
            const sr = styled.getBoundingClientRect();
            const pr = plain.getBoundingClientRect();

            plain.scrollTop = 150;
            plain.scrollLeft = 40;
            const st1 = plain.scrollTop;
            const sl1 = plain.scrollLeft;
            plain.scrollTop = -25;
            const st2 = plain.scrollTop;

            plain.setAttribute(
                "data-pre",
                `${html.clientWidth}|${html.clientHeight}|${hr.right}|${hr.bottom}|${styled.offsetWidth}|${styled.offsetHeight}|${sr.width}|${cv.clientWidth}|${cv.clientHeight}|${plain.clientWidth}|${pr.height}|${typeof jsDiv.clientWidth}|${jsDiv.clientHeight}|${st1}|${sl1}|${st2}`
            );
            "#,
        )
        .expect("pre-layout geometry script should succeed");

        let plain = css::query_selector(&doc.dom, NodeId::ROOT, "#plain").unwrap();
        assert_eq!(
            doc.dom.attr(plain, "data-pre"),
            Some("1280|720|1280|720|240|120|240|300|150|0|0|number|0|150|40|0")
        );

        // 2. After layout geometry is supplied: real laid-out rects & content height
        let mut rects = vec![[0.0_f32; 4]; doc.dom.len()];
        rects[plain.index()] = [24.0, 180.0, 500.0, 64.0];
        rt.set_layout_geometry(&rects, 1280.0, 2400.0);

        rt.exec_script(
            &mut doc.dom,
            r#"
            const plain = document.getElementById("plain");
            const r = plain.getBoundingClientRect();
            const html = document.documentElement;
            plain.setAttribute(
                "data-post",
                `${plain.offsetLeft}|${plain.offsetTop}|${plain.offsetWidth}|${plain.offsetHeight}|${plain.clientWidth}|${plain.clientHeight}|${plain.scrollWidth}|${plain.scrollHeight}|${r.x}|${r.y}|${r.left}|${r.top}|${r.right}|${r.bottom}|${r.width}|${r.height}|${html.scrollHeight}`
            );
            "#,
        )
        .expect("post-layout geometry script should succeed");

        assert_eq!(
            doc.dom.attr(plain, "data-post"),
            Some("24|180|500|64|500|64|500|64|24|180|24|180|524|244|500|64|2400")
        );
    }

    #[test]
    fn collections_and_nodelists_return_real_arrays() {
        let mut doc = parse_html(
            r#"<!doctype html><html><body>
                <ul id="list">
                    text-before
                    <li class="item active" id="a">A</li>
                    <li class="item" id="b">B</li>
                    <li class="item active" id="c">C</li>
                </ul>
            </body></html>"#,
        );
        let mut rt = JsRuntime::new("https://example.com/", 1280.0, 720.0);
        rt.exec_script(
            &mut doc.dom,
            r##"
            const list = document.getElementById("list");
            const qsa = document.querySelectorAll("#list li");
            const byTag = document.getElementsByTagName("li");
            const byCls = document.getElementsByClassName("item active");
            const byClsEmpty = document.getElementsByClassName("   ");
            const elByCls = list.getElementsByClassName("item");
            const kids = list.children;
            const nodes = list.childNodes;
            const docKids = document.children;

            const allArrays = [qsa, byTag, byCls, byClsEmpty, elByCls, kids, nodes, docKids]
                .every(c => Array.isArray(c));

            const hasB = qsa.some(el => el.id === "b");
            const allLi = byTag.every(el => el.tagName === "LI");
            const mapped = byCls.map(el => el.id).join(",");
            const filtered = kids.filter(el => el.id !== "b").map(el => el.id).join(",");
            const sliced = elByCls.slice(1, 3).map(el => el.id).join(",");
            let eachOut = "";
            kids.forEach((el, idx) => { eachOut += idx + ":" + el.id + ";"; });
            const firstId = qsa[0].id;
            const hasTextNode = nodes.some(n => n.nodeType === 3);

            list.setAttribute(
                "data-col",
                `${allArrays}|${hasB}|${allLi}|${mapped}|${filtered}|${sliced}|${eachOut}|${firstId}|${hasTextNode}|${byClsEmpty.length}|${docKids.length}`
            );
            "##,
        )
        .expect("collections script should execute without errors");

        let list = css::query_selector(&doc.dom, NodeId::ROOT, "#list").unwrap();
        assert_eq!(
            doc.dom.attr(list, "data-col"),
            Some("true|true|true|a,c|a,c|b,c|0:a;1:b;2:c;|a|true|0|1")
        );
    }

    #[test]
    fn xmlhttprequest_send_with_net_client_and_cookies() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();

        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let mut content_len: usize = 0;
                let mut header_end: Option<usize> = None;
                loop {
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if header_end.is_none()
                        && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let hdr_str = String::from_utf8_lossy(&raw[..pos]);
                        for line in hdr_str.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && raw.len() >= end + content_len
                    {
                        break;
                    }
                }
                let req = String::from_utf8_lossy(&raw).into_owned();
                let first_line = req.lines().next().unwrap_or("");
                if first_line.starts_with("GET /hello") {
                    let body = r#"{"msg":"hi"}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nX-Custom: ok-val\r\nSet-Cookie: sid=xyz123; Path=/\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else if first_line.starts_with("POST /echo") {
                    let has_cookie = req
                        .lines()
                        .any(|l| l.to_ascii_lowercase().starts_with("cookie:") && l.contains("sid=xyz123"));
                    let has_hdr = req
                        .lines()
                        .any(|l| l.to_ascii_lowercase().starts_with("x-req:") && l.contains("42"));
                    let body_part = req.split("\r\n\r\n").nth(1).unwrap_or("");
                    let reply = format!("cookie={has_cookie}|hdr={has_hdr}|body={body_part}");
                    let resp = format!(
                        "HTTP/1.1 201 Created\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        reply.len(),
                        reply
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            }
        });

        let mut doc = parse_html("<!doctype html><html><body><div id='out'></div></body></html>");
        let base_url = format!("http://{addr}/page");
        let client = net::NetClient::new();
        let mut rt = JsRuntime::new(&base_url, 1280.0, 720.0);
        rt.set_net_client(client.clone());

        rt.exec_script(
            &mut doc.dom,
            r#"
            const out = document.getElementById("out");

            // 1. Same-origin GET with response headers, JSON responseType, Set-Cookie, and listeners
            const states = [];
            let loadCount = 0;
            const xhr1 = new XMLHttpRequest();
            xhr1.responseType = "json";
            xhr1.addEventListener("readystatechange", () => { states.push(xhr1.readyState); });
            xhr1.addEventListener("load", () => { loadCount++; });
            xhr1.onload = () => { loadCount++; };
            xhr1.open("GET", "/hello");
            xhr1.send();

            const hdrCustom = xhr1.getResponseHeader("X-Custom");
            const allHdrs = xhr1.getAllResponseHeaders();
            const hasAllCustom = allHdrs.indexOf("x-custom: ok-val") >= 0;
            const cookieAfterGet = document.cookie;

            // 2. Same-origin POST reusing shared CookieJar + custom request header + body
            const xhr2 = new XMLHttpRequest();
            xhr2.open("POST", "/echo");
            xhr2.setRequestHeader("X-Req", "42");
            xhr2.send("hello-post");

            // 3. data: URL XHR
            const xhrData = new XMLHttpRequest();
            xhrData.open("GET", "data:text/plain,hello-data");
            xhrData.send();

            // 4. Network error fires error listener & sets status 0
            let errFired = false;
            const xhrErr = new XMLHttpRequest();
            xhrErr.addEventListener("error", () => { errFired = true; });
            xhrErr.open("GET", "http://127.0.0.1:1/unreachable");
            xhrErr.send();

            out.setAttribute(
                "data-get",
                `${xhr1.readyState}|${xhr1.status}|${xhr1.statusText}|${xhr1.response.msg}|${hdrCustom}|${hasAllCustom}|${states.join(",")}|${loadCount}|${cookieAfterGet}`
            );
            out.setAttribute(
                "data-post",
                `${xhr2.status}|${xhr2.statusText}|${xhr2.responseText}`
            );
            out.setAttribute(
                "data-extra",
                `${xhrData.status}|${xhrData.responseText}|${errFired}|${xhrErr.status}|${xhrErr.readyState}`
            );
            "#,
        )
        .expect("XHR script should execute without errors");

        server.join().expect("server thread finished");

        let out = css::query_selector(&doc.dom, NodeId::ROOT, "#out").unwrap();
        assert_eq!(
            doc.dom.attr(out, "data-get"),
            Some("4|200|OK|hi|ok-val|true|1,2,3,4|2|sid=xyz123")
        );
        assert_eq!(
            doc.dom.attr(out, "data-post"),
            Some("201|Created|cookie=true|hdr=true|body=hello-post")
        );
        assert_eq!(
            doc.dom.attr(out, "data-extra"),
            Some("200|hello-data|true|0|4")
        );
    }

    #[test]
    fn multi_script_global_state_and_es_dom_conformance() {
        let mut doc = parse_html(
            r#"<!doctype html><html><body>
                <ul id="items">
                    <li class="row">Alpha</li>
                    <li class="row">Beta</li>
                    <li class="row">Gamma</li>
                </ul>
                <div id="out"></div>
            </body></html>"#,
        );
        let mut rt = JsRuntime::new("https://example.com/", 1280.0, 720.0);

        // Script 1: declare global var, function, and implicit global
        rt.exec_script(
            &mut doc.dom,
            r#"
            var sharedCount = 10;
            function sharedScale(n) { return n * 2; }
            implicitVal = "persisted";
            "#,
        )
        .expect("script 1 should succeed");

        // Script 2: verify globals persist, var hoisting doesn't clobber, and ES5/ES6 stdlib works with DOM NodeLists
        rt.exec_script(
            &mut doc.dom,
            r#"
            var sharedCount; // hoisted redecl must not reset existing global
            const beforeLocal = hoistedLocal;
            var hoistedLocal = "ok";

            const rows = document.querySelectorAll(".row");
            const hasBeta = Array.prototype.some.call(rows, function(el) {
                return el.textContent.substring(0, 4) === "Beta";
            });
            const labels = Array.prototype.map.call(rows, function(el) {
                return el.textContent.substring(0, 2);
            }).join(",");

            function fmt(prefix) { return prefix + ":" + this.tag; }
            const boundFmt = fmt.bind({ tag: "DOM" });
            const fmtOut = fmt.call({ tag: "C" }, "1") + "/" + fmt.apply({ tag: "A" }, ["2"]) + "/" + boundFmt("3");

            const meta = Object.create({ base: 5 });
            Object.defineProperty(meta, "own", { value: 7, enumerable: true });

            const out = document.getElementById("out");
            out.setAttribute(
                "data-res",
                `${sharedCount}|${sharedScale(4)}|${implicitVal}|${beforeLocal}|${hoistedLocal}|${hasBeta}|${labels}|${fmtOut}|${meta.base + meta.own}`
            );
            "#,
        )
        .expect("script 2 should succeed");

        let out = css::query_selector(&doc.dom, NodeId::ROOT, "#out").unwrap();
        assert_eq!(
            doc.dom.attr(out, "data-res"),
            Some("10|8|persisted|undefined|ok|true|Al,Be,Ga|1:C/2:A/3:DOM|12")
        );
    }

    #[test]
    fn wave2_default_view_current_script_and_expando_props() {
        let mut doc = parse_html(
            r#"<!doctype html><html><head>
                <script id="sc1" data-domain="python.org" src="https://analytics.python.org/js/script.js"></script>
            </head><body><div id="out"></div></body></html>"#,
        );
        let mut rt = JsRuntime::new("https://www.python.org/", 1280.0, 900.0);
        let sc1 = css::query_selector(&doc.dom, NodeId::ROOT, "#sc1").unwrap();

        rt.set_current_script(Some(sc1));
        rt.exec_script(
            &mut doc.dom,
            r#"
            const out = document.getElementById("out");
            const dvSame = document.defaultView === window;
            const cs = document.defaultView.getComputedStyle(out);
            const cur = document.currentScript;
            const domain = cur ? cur.getAttribute("data-domain") : "none";
            const src = cur ? cur.src : "none";
            const scriptsLen = document.scripts.length;
            const compat = document.compatMode;
            const cmt = document.createComment("note");
            const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");

            // Expando properties on Element and Document (jQuery / library pattern)
            out._expando = { count: 3 };
            out["jQuery182"] = 42;
            document._docFlag = "ready";

            out.setAttribute(
                "data-w2",
                `${dvSame}|${typeof cs === "object"}|${domain}|${src}|${scriptsLen}|${compat}|${cmt.nodeType}|${svg.tagName}|${out._expando.count}|${out["jQuery182"]}|${document._docFlag}`
            );
            "#,
        )
        .expect("wave2 defaultView/currentScript/expando script should succeed");
        rt.set_current_script(None);

        rt.exec_script(
            &mut doc.dom,
            r#"
            const out = document.getElementById("out");
            out.setAttribute("data-after", String(document.currentScript));
            "#,
        )
        .unwrap();

        let out = css::query_selector(&doc.dom, NodeId::ROOT, "#out").unwrap();
        assert_eq!(
            doc.dom.attr(out, "data-w2"),
            Some("true|true|python.org|https://analytics.python.org/js/script.js|1|CSS1Compat|3|SVG|3|42|ready")
        );
        assert_eq!(doc.dom.attr(out, "data-after"), Some("null"));
    }

    #[test]
    fn wave3_document_create_range() {
        let mut doc = parse_html(
            r#"<!doctype html><html><body><div id="box" style="width: 120px; height: 40px;"><span>A</span><span>B</span></div></body></html>"#,
        );
        let mut rt = JsRuntime::new("https://www.python.org/", 1280.0, 900.0);
        rt.exec_script(
            &mut doc.dom,
            r#"
            const box = document.getElementById("box");
            const r = document.createRange();
            const hasFn = typeof document.createRange === "function";
            const isRange = r instanceof Range;
            r.selectNodeContents(box);
            const endAfterContents = r.endOffset;
            const collapsedAfterContents = r.collapsed;
            r.selectNode(box);
            const rect = r.getBoundingClientRect();
            const rects = r.getClientRects();
            const cloned = r.cloneRange();
            const clonedSame = cloned.startContainer === box && cloned.endOffset === 1;
            r.collapse(true);
            const collapsedAfterCollapse = r.collapsed;
            const frag = r.createContextualFragment("<p id='frag-p'>Hi</p>");
            const fragChildTag = frag.firstElementChild ? frag.firstElementChild.tagName : "none";

            box.setAttribute(
                "data-range",
                `${hasFn}|${isRange}|${endAfterContents}|${collapsedAfterContents}|${rect.width}|${rect.height}|${rects.length}|${clonedSame}|${collapsedAfterCollapse}|${fragChildTag}`
            );
            "#,
        )
        .expect("wave3 createRange script should succeed");

        let box_el = css::query_selector(&doc.dom, NodeId::ROOT, "#box").unwrap();
        assert_eq!(
            doc.dom.attr(box_el, "data-range"),
            Some("true|true|2|false|120|40|1|true|true|P")
        );
    }
}
